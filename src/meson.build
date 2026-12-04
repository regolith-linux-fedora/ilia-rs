# The calculator page works out its answers with libqalculate, in a helper
# process the launcher starts for every expression (see
# rust/src/calculator/evaluation.rs). The launcher looks for the helper
# beside itself, so it also runs from the build tree, and otherwise where
# meson installs it.
add_languages('cpp', native: false)
calculator_helper_dir = get_option('libexecdir')
calculator_helper = executable('ilia-calculator',
    'calculator-helper.cc',
    dependencies: dependency('libqalculate', version: '>= 5.0'),
    install: true,
    install_dir: calculator_helper_dir)

# The launcher is the Rust crate under rust/, built by cargo with the
# locked dependency graph (see rust/meson-build.sh): the `ilia` binary, and
# the dialog code as a private shared object it loads when a call needs it
# (see rust/src/main.rs). The binary looks for that object beside itself,
# so it also runs from the build tree, and otherwise where meson installs
# it.
cargo = find_program('cargo')
cargo_build = find_program('../rust/meson-build.sh')
gui_library_dir = join_paths(get_option('libdir'), 'ilia')

ilia_bin = custom_target('ilia',
    output: ['ilia', 'ilia-gui.so'],
    command: [
        cargo_build,
        cargo,
        join_paths(meson.project_source_root(), 'rust'),
        join_paths(meson.current_build_dir(), 'cargo-target'),
        '@OUTPUT0@',
        join_paths(get_option('prefix'), calculator_helper_dir, 'ilia-calculator'),
        '@OUTPUT1@',
        join_paths(get_option('prefix'), gui_library_dir, 'ilia-gui.so'),
    ],
    build_by_default: true,
    build_always_stale: true,
    console: true,
    install: true,
    install_dir: [get_option('bindir'), gui_library_dir])
