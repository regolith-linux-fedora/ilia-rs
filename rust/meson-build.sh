#!/bin/sh
# Usage: meson-build.sh <cargo> <crate-dir> <cargo-target-dir> <output> \
#     <calculator-helper> <library-output> <installed-library>
# Cargo discovers rust/.cargo/config.toml (for example a vendored source
# for offline builds) from the working directory, so build from inside the
# crate. <calculator-helper> is where meson installs the calculator page's
# helper; the launcher falls back to it when the helper is not beside it.
# <library-output> receives the dialog code as a shared object, and
# <installed-library> is where meson installs it; the launcher loads the
# one beside itself first, so it also runs from the build tree.
set -eu
cargo=$1
crate_dir=$2
target_dir=$3
output=$4
ILIA_CALCULATOR_HELPER=$5
library_output=$6
ILIA_GUI_LIBRARY=$7
export ILIA_CALCULATOR_HELPER ILIA_GUI_LIBRARY
# Meson passes the outputs relative to the build directory; resolve them
# before leaving that directory.
case "$output" in
    /*) ;;
    *) output="$PWD/$output" ;;
esac
case "$library_output" in
    /*) ;;
    *) library_output="$PWD/$library_output" ;;
esac
cd "$crate_dir"
messages=$(mktemp)
trap 'rm -f "$messages"' EXIT

# The path of a build output, from cargo's JSON messages in $messages: the
# target directory may be redirected (a cargo wrapper, say). $1 matches the
# quoted JSON string that holds it.
artifact() {
    grep '"reason":"compiler-artifact"' "$messages" | grep -o "$1" | tail -n 1 |
        sed 's/^"executable":"//; s/^"//; s/"$//'
}

# Puts a build output in place: only when it changed, so that the files and
# their times stay as they are for a rebuild that changed nothing, and by
# renaming a copy over the old file, which a running launcher may be
# executing or have mapped.
install_output() {
    if ! cmp -s "$1" "$2"; then
        cp "$1" "$2.tmp.$$"
        mv -f "$2.tmp.$$" "$2"
    fi
}

# The dialog code, as a shared object. The binary loads it only for calls
# the resident instance does not answer, so a served call does not pay for
# loading GTK (see src/main.rs).
CARGO_TARGET_DIR="$target_dir" "$cargo" build --release --locked --lib \
    --message-format=json-render-diagnostics > "$messages"
built=$(artifact '"[^"]*/libilia\.so"')
[ -f "$built" ] || { echo "meson-build.sh: no libilia.so from cargo" >&2; exit 1; }
install_output "$built" "$library_output"
CARGO_TARGET_DIR="$target_dir" \
    "$cargo" rustc --release --locked --bin ilia \
    --message-format=json-render-diagnostics -- --cfg ilia_split > "$messages"
binary=$(artifact '"executable":"[^"]*"')
[ -f "$binary" ] || { echo "meson-build.sh: no ilia binary from cargo" >&2; exit 1; }
install_output "$binary" "$output"
