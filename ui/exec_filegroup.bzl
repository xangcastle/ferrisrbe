"""A filegroup whose sources build for the execution platform."""

def _exec_filegroup_impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.srcs))]

exec_filegroup = rule(
    implementation = _exec_filegroup_impl,
    doc = "Forwards `srcs` built in the exec configuration, so tools they run (esbuild) match the machine that runs them.",
    attrs = {
        "srcs": attr.label_list(
            allow_files = True,
            cfg = "exec",
        ),
    },
)
