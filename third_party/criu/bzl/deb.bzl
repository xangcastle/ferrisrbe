"""Files of a Debian package, without dpkg."""

def _deb_package_impl(rctx):
    rctx.download_and_extract(
        url = rctx.attr.urls,
        sha256 = rctx.attr.sha256,
        type = "deb",
        output = "deb",
    )
    rctx.extract("deb/data.tar.xz")
    rctx.delete("deb")
    rctx.file("BUILD.bazel", rctx.attr.build_file_content)

deb_package = repository_rule(
    implementation = _deb_package_impl,
    doc = "The `data.tar.xz` of a `.deb`, extracted at the repository root.",
    attrs = {
        "build_file_content": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
        "urls": attr.string_list(mandatory = True),
    },
)
