"""Flags and rules of the CRIU build (bazel/criu/BUILD.bazel), which replaces its make build."""

load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

ARCH = "aarch64"

DEFINES = [
    "CONFIG_AARCH64",
    "_FILE_OFFSET_BITS=64",
    "_LARGEFILE64_SOURCE",
    "_GNU_SOURCE",
]

COPTS = [
    "-O2",
    "-Wall",
    "-Wformat-security",
    "-Wdeclaration-after-statement",
    "-Wstrict-prototypes",
    "-Wno-unknown-warning-option",
]

TARGET = ["@llvm//constraints/libc:gnu.2.35"]

NO_FORTIFY = [
    "-U_FORTIFY_SOURCE",
    "-D_FORTIFY_SOURCE=0",
]

def package_dir():
    """The package's directory in the execution root, where its source files are.

    Returns:
      `external/<repository>/<package>` when this module is not the root one,
      else the package's path, "." for the module's own root package.
    """
    parts = [Label("//:MODULE.bazel").workspace_root, native.package_name()]
    return "/".join([part for part in parts if part]) or "."

def _dirs(flag, dirs):
    flags = []
    for d in dirs:
        path = package_dir() if d == "." else "%s/%s" % (package_dir(), d)
        flags += [flag, path, flag, "$(GENDIR)/" + path]
    return flags

def iquote(*dirs):
    """`-iquote` for directories of this package, in the source tree and among its generated files.

    Args:
      *dirs: directories relative to the package, "." for the package itself.

    Returns:
      The compiler flags.
    """
    return _dirs("-iquote", dirs)

def isystem(*dirs):
    """`-I` for directories of this package, in the source tree and among its generated files.

    Args:
      *dirs: directories relative to the package.

    Returns:
      The compiler flags.
    """
    return _dirs("-I", dirs)

def _repository_path(src):
    path = src.short_path
    return path.split("/", 2)[2] if path.startswith("../") else path

def _stage_impl(ctx):
    files = [(src, ctx.label.package) for src in ctx.files.srcs]
    for dep in ctx.attr.hdrs_from:
        files += [(src, "") for src in dep[CcInfo].compilation_context.direct_public_headers]
    outs = []
    for src, base in files:
        strip = "/".join([part for part in [base, ctx.attr.strip.strip("/")] if part]) + "/"
        path = _repository_path(src)
        if not path.startswith(strip):
            fail("%s is not under %s" % (path, strip))
        out = ctx.actions.declare_file(ctx.attr.prefix.rstrip("/") + "/" + path[len(strip):])
        ctx.actions.symlink(output = out, target_file = src)
        outs.append(out)
    return [DefaultInfo(files = depset(outs))]

stage = rule(
    implementation = _stage_impl,
    doc = "Places files at the paths the make build gave them with symlinks (include/common/asm, compel/include/asm, ...), or at the include paths a distribution installs a dependency's headers under.",
    attrs = {
        "hdrs_from": attr.label_list(providers = [CcInfo], doc = "Libraries whose headers are staged too, strip relative to their repository."),
        "prefix": attr.string(mandatory = True, doc = "Destination directory, relative to the package."),
        "srcs": attr.label_list(allow_files = True),
        "strip": attr.string(mandatory = True, doc = "Directory of srcs, relative to the package, that prefix replaces."),
    },
)

def _tool(cc_toolchain, *names):
    for f in cc_toolchain.all_files.to_list():
        if f.basename in names:
            return f
    fail("the C toolchain has none of %s" % (names,))

def _objects(dep):
    objects = []
    archives = []
    for linker_input in dep[CcInfo].linking_context.linker_inputs.to_list():
        if linker_input.owner != dep.label:
            continue
        for library in linker_input.libraries:
            if library.pic_objects:
                objects += library.pic_objects
            elif library.objects:
                objects += library.objects
            elif library.pic_static_library:
                archives.append(library.pic_static_library)
            elif library.static_library:
                archives.append(library.static_library)
    return objects, archives

def _archive(ctx, name, objects, cc_toolchain):
    out = ctx.actions.declare_file("%s.%s.lib.a" % (ctx.label.name, name))
    ctx.actions.run(
        executable = _tool(cc_toolchain, "llvm-ar"),
        arguments = ["rcsD", out.path] + [o.path for o in objects],
        inputs = objects,
        outputs = [out],
        mnemonic = "CompelArchive",
    )
    return out

def _compel_blob_impl(ctx):
    cc_toolchain = find_cc_toolchain(ctx)
    objects, archives = [], []
    for dep in ctx.attr.objects:
        o, a = _objects(dep)
        objects += o
        archives += a
    for dep in ctx.attr.archives:
        o, a = _objects(dep)
        archives += a
        if o:
            archives.append(_archive(ctx, dep.label.name, o, cc_toolchain))
    if not ctx.outputs.out.basename.endswith("-blob.h"):
        fail("out must be <name>-blob.h: compel hgen names the symbols after the blob")
    blob = ctx.actions.declare_file(ctx.outputs.out.basename[:-len("-blob.h")] + ".built-in.o")
    args = ctx.actions.args()
    args.add_all(["-z", "noexecstack", "-T", ctx.file.lds, "-o", blob])
    args.add_all(objects)
    args.add_all(archives)
    ctx.actions.run(
        executable = _tool(cc_toolchain, "ld.lld"),
        arguments = [args],
        inputs = depset([ctx.file.lds] + objects + archives),
        outputs = [blob],
        mnemonic = "CompelLink",
        progress_message = "Linking compel blob %{output}",
    )
    ctx.actions.run(
        executable = ctx.executable._compel,
        arguments = ["hgen", "-f", blob.path, "-o", ctx.outputs.out.path],
        inputs = [blob],
        outputs = [ctx.outputs.out],
        mnemonic = "CompelHgen",
        progress_message = "Generating %{output}",
    )
    return [DefaultInfo(files = depset([ctx.outputs.out]))]

compel_blob = rule(
    implementation = _compel_blob_impl,
    doc = "Links PIE objects into a parasite blob with compel's linker script and turns it into a C header with `compel hgen`.",
    attrs = dict(CC_TOOLCHAIN_ATTRS, **{
        "archives": attr.label_list(providers = [CcInfo], doc = "Linked as archives: only the members the objects need."),
        "lds": attr.label(allow_single_file = True, mandatory = True),
        "objects": attr.label_list(providers = [CcInfo], doc = "Linked whole, in this order."),
        "out": attr.output(mandatory = True),
        "_compel": attr.label(default = Label("//:compel-host"), executable = True, cfg = "exec"),
    }),
    toolchains = use_cc_toolchain(),
    fragments = ["cpp"],
)
