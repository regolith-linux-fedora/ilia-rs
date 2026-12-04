//! The local socket a resident launcher answers on, and the messages a
//! calling `ilia` process and the resident exchange over it.
//!
//! A call sends one request: its command line, its environment, its umask,
//! the identity of its executable (see `program_identity`)
//! and four descriptors (stdin, stdout, stderr and its working directory).
//! The resident accepts or declines it with one byte. A caller that still
//! wants the accepted request commits to it with another byte; only then is
//! anything shown, so a caller that gave up on a stalled resident never sees
//! its request appear later. When the request is done the resident sends its
//! exit status, and the caller exits with it.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::mem::{size_of, size_of_val, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{SocketAddr, UnixStream};

/// The variables that tell one desktop session from another. A resident
/// only answers calls that agree with it on all of them; every other set of
/// values has its own socket and so its own resident.
pub const SESSION_KEYS: [&str; 5] = [
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "I3SOCK",
    "SWAYSOCK",
];

/// Variables a running process cannot follow: GLib reads the XDG locations,
/// the locale and the settings backend once, GTK its scale, theme, modules
/// and desktop identity when it starts, and GIO connects to the session and
/// system buses once. A call that differs in one of them, an unset variable
/// and an empty one counting as different, is declined and the resident
/// retires.
pub const LAUNCHER_KEYS: [&str; 17] = [
    "XDG_DATA_DIRS",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "HOME",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_MESSAGES",
    "GSETTINGS_BACKEND",
    "GSETTINGS_SCHEMA_DIR",
    "GDK_SCALE",
    "GDK_DPI_SCALE",
    "GTK_THEME",
    "GTK_MODULES",
    "XDG_CURRENT_DESKTOP",
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
];

/// The resident takes the request.
pub const ACCEPTED: u8 = b'A';
/// The resident does not take the request; the caller starts on its own.
pub const DECLINED: u8 = b'D';
/// The caller still wants the accepted request.
pub const COMMIT: u8 = b'C';
/// The request is done; the exit status follows as a little-endian i32.
pub const FINISHED: u8 = b'S';
/// Sent to the window slot by a process that only looks at who holds it
/// (see `slot`): the holder keeps its window.
pub const SLOT_PROBE: u8 = b'P';

const MAGIC: &[u8; 5] = b"ilia1";
const MAX_REQUEST: usize = 16 << 20;
/// stdin, stdout, stderr and the working directory.
pub const REQUEST_FDS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Show the dialog for the command line.
    Show,
    /// Close the shown dialog, if any: the caller shows one itself.
    Dismiss,
}

impl Kind {
    fn code(self) -> u8 {
        match self {
            Self::Show => b'S',
            Self::Dismiss => b'X',
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            b'S' => Some(Self::Show),
            b'X' => Some(Self::Dismiss),
            _ => None,
        }
    }
}

/// One call, as the resident receives it.
pub struct Request {
    pub kind: Kind,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub umask: u32,
    /// The caller's `program_identity`.
    pub program: Vec<u8>,
    /// stdin, stdout, stderr and the working directory, in that order.
    pub fds: Vec<OwnedFd>,
}

/// The abstract socket name of the resident for this user and session.
pub fn address(uid: u32, env: &[(OsString, OsString)]) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name(uid, env))
}

/// The abstract socket name of the window slot for this user and session
/// (see `slot`), and the session's hash.
pub fn window_slot(uid: u32, env: &[(OsString, OsString)]) -> io::Result<(SocketAddr, u64)> {
    let hash = session_hash(env);
    let name = format!("org.regolith-linux.ilia/{uid}/{hash:016x}/window");
    Ok((SocketAddr::from_abstract_name(name)?, hash))
}

/// The abstract socket name a call binds while it waits on a resident whose
/// shown window belongs to a stopped process: the caller of that window
/// has been replaced and exits (see `client`).
pub fn takeover(uid: u32, env: &[(OsString, OsString)]) -> io::Result<SocketAddr> {
    let hash = session_hash(env);
    let name = format!("org.regolith-linux.ilia/{uid}/{hash:016x}/takeover");
    SocketAddr::from_abstract_name(name)
}

/// The process holding the session's window slot, when it is one of this
/// user's and stopped. Only looks: the holder keeps its window.
pub fn stopped_window_holder(uid: u32, env: &[(OsString, OsString)]) -> Option<i32> {
    let (address, _) = window_slot(uid, env).ok()?;
    let stream = UnixStream::connect_addr(&address).ok()?;
    let holder = peer_credentials(&stream);
    let _ = send_byte(&stream, SLOT_PROBE);
    match holder {
        Some((pid, owner)) if owner == uid && process_stopped(pid) => Some(pid),
        _ => None,
    }
}

/// Whether process `pid` holds the listening socket of this user's resident
/// for the session `env`: it is that resident.
pub fn is_resident(pid: i32, uid: u32, env: &[(OsString, OsString)]) -> bool {
    let mut wanted = b"@".to_vec();
    wanted.extend_from_slice(&name(uid, env));
    let Ok(table) = std::fs::read("/proc/net/unix") else {
        return false;
    };
    // Num RefCount Protocol Flags Type St Inode Path
    let inodes: Vec<&[u8]> = table
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let fields: Vec<&[u8]> = line
                .split(|byte| *byte == b' ')
                .filter(|field| !field.is_empty())
                .collect();
            (fields.len() >= 8 && fields[7..].join(&b' ') == wanted).then(|| fields[6])
        })
        .collect();
    if inodes.is_empty() {
        return false;
    }
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.flatten().any(|fd| {
        std::fs::read_link(fd.path()).is_ok_and(|target| {
            let target = target.as_os_str().as_bytes();
            target
                .strip_prefix(b"socket:[")
                .and_then(|rest| rest.strip_suffix(b"]"))
                .is_some_and(|inode| inodes.contains(&inode))
        })
    })
}

/// Whether one of this user's calls has bound the session's `takeover`
/// name: it waits on a resident whose shown window is held by a stopped
/// process.
pub fn takeover_pending(uid: u32, env: &[(OsString, OsString)]) -> bool {
    takeover(uid, env)
        .ok()
        .and_then(|address| UnixStream::connect_addr(&address).ok())
        .is_some_and(|stream| peer_uid(&stream) == Some(uid))
}

fn name(uid: u32, env: &[(OsString, OsString)]) -> Vec<u8> {
    let hash = session_hash(env);
    format!("org.regolith-linux.ilia/{uid}/{hash:016x}").into_bytes()
}

/// The hash of the session variables of `env`; names the session's sockets
/// and its standalone windows' name on the session bus.
pub fn session_hash(env: &[(OsString, OsString)]) -> u64 {
    // FNV-1a: stable across builds, so a newer caller finds an older
    // resident. Absent and empty values hash differently.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for key in SESSION_KEYS {
        feed(key.as_bytes());
        match lookup(env, key) {
            Some(value) => {
                feed(b"=");
                feed(value.as_bytes());
            }
            None => feed(b"!"),
        }
        feed(b"\0");
    }
    hash
}

pub fn lookup<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_os_str())
}

/// Whether a call's environment agrees with the resident's own on every
/// session and launcher variable, presence included.
pub fn environment_matches(own: &[(OsString, OsString)], call: &[(OsString, OsString)]) -> bool {
    SESSION_KEYS
        .iter()
        .chain(LAUNCHER_KEYS.iter())
        .all(|key| lookup(own, key) == lookup(call, key))
}

pub fn encode(
    kind: Kind,
    args: &[OsString],
    env: &[(OsString, OsString)],
    umask: u32,
    program: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(MAGIC);
    body.push(kind.code());
    body.extend_from_slice(&umask.to_le_bytes());
    put_bytes(&mut body, program);
    put_count(&mut body, args.len());
    for arg in args {
        put_bytes(&mut body, arg.as_bytes());
    }
    put_count(&mut body, env.len());
    for (key, value) in env {
        let mut entry = key.as_bytes().to_vec();
        entry.push(b'=');
        entry.extend_from_slice(value.as_bytes());
        put_bytes(&mut body, &entry);
    }
    let mut message = Vec::with_capacity(body.len() + 4);
    put_count(&mut message, body.len());
    message.extend_from_slice(&body);
    message
}

fn put_count(buffer: &mut Vec<u8>, count: usize) {
    buffer.extend_from_slice(&(count as u32).to_le_bytes());
}

fn put_bytes(buffer: &mut Vec<u8>, bytes: &[u8]) {
    put_count(buffer, bytes.len());
    buffer.extend_from_slice(bytes);
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("bad request: {what}"))
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl Reader<'_> {
    fn take(&mut self, length: usize) -> io::Result<&[u8]> {
        if self.bytes.len() < length {
            return Err(invalid("truncated"));
        }
        let (head, tail) = self.bytes.split_at(length);
        self.bytes = tail;
        Ok(head)
    }

    fn count(&mut self) -> io::Result<usize> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
    }

    fn item(&mut self) -> io::Result<Vec<u8>> {
        let length = self.count()?;
        Ok(self.take(length)?.to_vec())
    }
}

/// Decodes a request body (the bytes after the length prefix).
pub fn decode(body: &[u8], fds: Vec<OwnedFd>) -> io::Result<Request> {
    let mut reader = Reader { bytes: body };
    if reader.take(MAGIC.len())? != MAGIC {
        return Err(invalid("magic"));
    }
    let kind = Kind::from_code(reader.take(1)?[0]).ok_or_else(|| invalid("kind"))?;
    let umask = reader.count()? as u32;
    let program = reader.item()?;
    let argc = reader.count()?;
    let mut args = Vec::new();
    for _ in 0..argc {
        args.push(OsString::from_vec(reader.item()?));
    }
    let envc = reader.count()?;
    let mut env = Vec::new();
    for _ in 0..envc {
        let entry = reader.item()?;
        let split = entry.iter().position(|byte| *byte == b'=');
        // An entry without "=", or with an empty or NUL-carrying name, is
        // not a variable a process can be given.
        if let Some(split) = split.filter(|split| *split > 0) {
            if !entry.contains(&0) {
                let value = OsString::from_vec(entry[split + 1..].to_vec());
                env.push((OsString::from_vec(entry[..split].to_vec()), value));
            }
        }
    }
    if !reader.bytes.is_empty() {
        return Err(invalid("trailing bytes"));
    }
    if fds.len() != REQUEST_FDS {
        return Err(invalid("descriptors"));
    }
    Ok(Request {
        kind,
        args,
        env,
        umask,
        program,
        fds,
    })
}

/// The file name of the dialog library a meson build installs.
pub const GUI_LIBRARY_NAME: &str = "ilia-gui.so";

/// The dialog library a meson build of the launcher loads: the one beside
/// the executable, as in the build tree, or else the one where meson
/// installs it (`ILIA_GUI_LIBRARY` at build time). `None` for a plain cargo
/// build, whose binary contains the dialog code.
pub fn gui_library() -> Option<std::path::PathBuf> {
    let installed = option_env!("ILIA_GUI_LIBRARY")?;
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(GUI_LIBRARY_NAME)));
    beside
        .filter(|path| path.is_file())
        .or_else(|| Some(std::path::PathBuf::from(installed)))
}

/// Tells this build of the launcher apart from any other: the device,
/// inode, size and modification time of its executable and of the dialog
/// library it loads. A launcher upgraded or rebuilt since the resident
/// started has another identity, even at the same paths; the resident keeps
/// the identity of the files it started from.
pub fn program_identity() -> Vec<u8> {
    use std::os::unix::fs::MetadataExt;
    let stamp = |path: &std::path::Path| match std::fs::metadata(path) {
        Ok(meta) => format!(
            "{}:{}:{}:{}.{}",
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec()
        ),
        Err(_) => "-".to_owned(),
    };
    let mut identity = stamp(std::path::Path::new("/proc/self/exe"));
    if let Some(library) = gui_library() {
        identity.push(' ');
        identity.push_str(&stamp(&library));
    }
    identity.into_bytes()
}

/// Sends `data`, passing `fds` along with its first bytes.
pub fn send_with_fds(stream: &UnixStream, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let fd_bytes = size_of_val(fds) as libc::c_uint;
    // SAFETY: CMSG_SPACE only computes a size.
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(fd_bytes) } as usize];
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    // SAFETY: an all-zero msghdr is a valid empty header.
    let mut header: libc::msghdr = unsafe { zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = control.len() as _;
    // SAFETY: the control buffer has room for one header carrying `fds`.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&header);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            fd_bytes as usize,
        );
    }
    let sent = loop {
        // SAFETY: header points at live buffers for the duration of the call.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            break sent as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut rest = &data[sent..];
    let mut writer = stream;
    while !rest.is_empty() {
        let written = writer.write(rest)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        rest = &rest[written..];
    }
    Ok(())
}

/// Reads one request: the length prefix, the body, and the descriptors
/// passed with it.
pub fn receive(stream: &UnixStream) -> io::Result<Request> {
    let mut first = vec![0u8; 64 * 1024];
    let mut fds = Vec::new();
    let mut received = receive_with_fds(stream, &mut first, &mut fds)?;
    while received < 4 {
        let more = (&*stream).read(&mut first[received..])?;
        if more == 0 {
            return Err(invalid("truncated"));
        }
        received += more;
    }
    let length = u32::from_le_bytes([first[0], first[1], first[2], first[3]]) as usize;
    if length > MAX_REQUEST {
        return Err(invalid("too long"));
    }
    let mut body = first[4..received.min(4 + length)].to_vec();
    if received > 4 + length {
        return Err(invalid("trailing bytes"));
    }
    let start = body.len();
    body.resize(length, 0);
    (&*stream).read_exact(&mut body[start..])?;
    decode(&body, fds)
}

fn receive_with_fds(
    stream: &UnixStream,
    buffer: &mut [u8],
    fds: &mut Vec<OwnedFd>,
) -> io::Result<usize> {
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE((REQUEST_FDS * size_of::<RawFd>()) as libc::c_uint) };
    let mut control = vec![0u8; space as usize];
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: an all-zero msghdr is a valid empty header.
    let mut header: libc::msghdr = unsafe { zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = control.len() as _;
    let received = loop {
        // SAFETY: header points at live buffers for the duration of the call.
        let received =
            unsafe { libc::recvmsg(stream.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC) };
        if received >= 0 {
            break received as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    // SAFETY: the kernel filled in the control buffer that header describes;
    // every SCM_RIGHTS descriptor is new and owned by this process.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                let count =
                    ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / size_of::<RawFd>();
                for index in 0..count {
                    let fd = std::ptr::read_unaligned(data.cast::<RawFd>().add(index));
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
    if header.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(invalid("descriptors"));
    }
    if received == 0 {
        return Err(invalid("empty"));
    }
    Ok(received)
}

/// The user id of the process at the other end of `stream`.
pub fn peer_uid(stream: &UnixStream) -> Option<u32> {
    peer_credentials(stream).map(|(_, uid)| uid)
}

/// The process id and user id at the other end of `stream`: for a
/// connection to a listening socket, those of the process that listens.
pub fn peer_credentials(stream: &UnixStream) -> Option<(i32, u32)> {
    // SAFETY: getsockopt writes at most `length` bytes into `credentials`.
    unsafe {
        let mut credentials: libc::ucred = zeroed();
        let mut length = size_of::<libc::ucred>() as libc::socklen_t;
        let status = libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        );
        (status == 0).then_some((credentials.pid, credentials.uid))
    }
}

/// Whether process `pid` is stopped, by a signal or a tracer.
pub fn process_stopped(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let state = stat.rsplit_once(')')?.1.trim_start().chars().next()?;
            Some(matches!(state, 'T' | 't'))
        })
        .unwrap_or(false)
}

pub fn current_uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

pub fn send_byte(stream: &UnixStream, byte: u8) -> io::Result<()> {
    let mut writer = stream;
    writer.write_all(&[byte])
}

pub fn finished_message(status: i32) -> [u8; 5] {
    let bytes = status.to_le_bytes();
    [FINISHED, bytes[0], bytes[1], bytes[2], bytes[3]]
}

#[cfg(test)]
mod tests {
    use super::{decode, encode, environment_matches, name, Kind, LAUNCHER_KEYS, SESSION_KEYS};
    use std::ffi::OsString;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStringExt;

    fn env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect()
    }

    fn null_fds() -> Vec<OwnedFd> {
        (0..4)
            .map(|_| std::fs::File::open("/dev/null").unwrap().into())
            .collect()
    }

    #[test]
    fn requests_round_trip_with_arbitrary_bytes() {
        let args = vec![
            OsString::from("ilia"),
            OsString::from("-p"),
            OsString::from_vec(b"lab\xe9l".to_vec()),
        ];
        let variables = vec![
            (
                OsString::from("CALLER_VALUE"),
                OsString::from("one=two\nthree é"),
            ),
            (OsString::from("EMPTY"), OsString::new()),
        ];
        let message = encode(Kind::Show, &args, &variables, 0o027, b"1:2:3:4.5");
        let length = u32::from_le_bytes(message[..4].try_into().unwrap()) as usize;
        assert_eq!(length, message.len() - 4);
        let request = decode(&message[4..], null_fds()).unwrap();
        assert_eq!(request.kind, Kind::Show);
        assert_eq!(request.args, args);
        assert_eq!(request.env, variables);
        assert_eq!(request.umask, 0o027);
        assert_eq!(request.program, b"1:2:3:4.5");
    }

    #[test]
    fn malformed_requests_are_rejected() {
        let message = encode(Kind::Dismiss, &[], &[], 0, &[]);
        assert!(decode(&message[4..], null_fds()).is_ok());
        assert!(decode(&message[4..message.len() - 1], null_fds()).is_err());
        assert!(decode(&message[5..], null_fds()).is_err());
        let mut fds = null_fds();
        fds.pop();
        assert!(decode(&message[4..], fds).is_err());
    }

    #[test]
    fn every_session_key_selects_its_own_socket() {
        let base = env(&[
            ("DISPLAY", ":1"),
            ("I3SOCK", "/run/i3.sock"),
            ("PATH", "/bin"),
        ]);
        let base_name = name(1000, &base);
        assert_eq!(name(1000, &base), base_name);
        assert_ne!(name(1001, &base), base_name);
        // Other variables do not change the session.
        assert_eq!(
            name(1000, &env(&[("DISPLAY", ":1"), ("I3SOCK", "/run/i3.sock")])),
            base_name
        );
        for key in SESSION_KEYS {
            let mut changed = base.clone();
            changed.retain(|(name, _)| name != key);
            changed.push((OsString::from(key), OsString::from("other")));
            assert_ne!(name(1000, &changed), base_name, "{key}");
            // Set but empty differs from unset.
            let mut empty = base.clone();
            empty.retain(|(name, _)| name != key);
            empty.push((OsString::from(key), OsString::new()));
            let mut unset = base.clone();
            unset.retain(|(name, _)| name != key);
            assert_ne!(name(1000, &empty), name(1000, &unset), "{key}");
        }
    }

    #[test]
    fn a_process_is_the_resident_only_while_it_holds_the_session_socket() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};
        let env = env(&[("DISPLAY", &format!(":test-{}", std::process::id()))]);
        let uid = super::current_uid();
        let me = std::process::id() as i32;
        assert!(!super::is_resident(me, uid, &env));
        let address = SocketAddr::from_abstract_name(name(uid, &env)).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        assert!(super::is_resident(me, uid, &env));
        assert!(!super::is_resident(me, uid + 1, &env));
        drop(listener);
        assert!(!super::is_resident(me, uid, &env));
    }

    #[test]
    fn launcher_keys_must_agree() {
        let own = env(&[("DISPLAY", ":1"), ("LANG", "C.UTF-8"), ("PATH", "/bin")]);
        let mut call = own.clone();
        call.push((OsString::from("CALLER_MARKER"), OsString::from("x")));
        call.retain(|(name, _)| name != "PATH");
        assert!(environment_matches(&own, &call));
        for key in LAUNCHER_KEYS.iter().chain(SESSION_KEYS.iter()) {
            let mut changed = own.clone();
            changed.retain(|(name, _)| name != key);
            changed.push((OsString::from(key), OsString::from("different")));
            assert!(!environment_matches(&own, &changed), "{key}");
        }
        let mut unset = own.clone();
        unset.retain(|(name, _)| name != "LANG");
        assert!(!environment_matches(&own, &unset));
    }

    #[test]
    fn unset_and_empty_differ_for_every_compared_key() {
        let without = env(&[("PATH", "/bin")]);
        for key in LAUNCHER_KEYS.iter().chain(SESSION_KEYS.iter()) {
            let mut empty = without.clone();
            empty.push((OsString::from(key), OsString::new()));
            assert!(!environment_matches(&without, &empty), "{key}");
            assert!(!environment_matches(&empty, &without), "{key}");
            assert!(environment_matches(&empty, &empty.clone()), "{key}");
        }
    }
}
