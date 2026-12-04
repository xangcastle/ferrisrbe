"""Release build of the FerrisRBE images: opt with thin LTO for a target platform, whatever the invocation's flags."""

_RUST_LTO = "@rules_rust//rust/settings:lto"
_RUST_EXTRA_FLAGS = "@rules_rust//rust/settings:extra_rustc_flags"
_COPT = "//command_line_option:copt"
_LINKOPT = "//command_line_option:linkopt"

def _release_transition_impl(settings, attr):
    return {
        "//command_line_option:compilation_mode": "opt",
        "//command_line_option:platforms": str(attr.target_platform),
        _RUST_LTO: "thin",
        _RUST_EXTRA_FLAGS: settings[_RUST_EXTRA_FLAGS] + ["-C", "opt-level=3", "-C", "codegen-units=1", "-C", "embed-bitcode=yes"],
        _COPT: settings[_COPT] + ["-O3"],
        _LINKOPT: settings[_LINKOPT] + ["-Wl,-O2"],
    }

_release_transition = transition(
    implementation = _release_transition_impl,
    inputs = [_RUST_EXTRA_FLAGS, _COPT, _LINKOPT],
    outputs = [
        "//command_line_option:compilation_mode",
        "//command_line_option:platforms",
        _RUST_LTO,
        _RUST_EXTRA_FLAGS,
        _COPT,
        _LINKOPT,
    ],
)

def _release_filegroup_impl(ctx):
    files = depset(transitive = [src[DefaultInfo].files for src in ctx.attr.srcs])
    return [DefaultInfo(files = files, runfiles = ctx.runfiles(transitive_files = files))]

release_filegroup = rule(
    implementation = _release_filegroup_impl,
    doc = "Forwards `srcs` built for `target_platform` in release mode (opt, thin LTO, one codegen unit).",
    attrs = {
        "srcs": attr.label_list(
            allow_files = True,
            cfg = _release_transition,
        ),
        "target_platform": attr.label(mandatory = True),
    },
)
