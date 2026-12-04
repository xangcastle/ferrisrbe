# CRIU (vendored, built with Bazel)

`@criu//:criu` (this directory is the Bazel module `criu`, wired with
`local_path_override`) is the CRIU that FerrisRBE's snapshots dump and restore
Bazel servers with (`bazel/rbe/docs/snapshot.md`), built from a copy of the
fork named in `bzl/vendor.bzl`. The fork is the canonical tree: changes are
made there, sent upstream from there, and brought here with:

```bash
bazel/criu/vendor.sh ~/code/criu            # the commit in bzl/vendor.bzl
bazel/criu/vendor.sh ~/code/criu <commit>   # move to another commit
```

`vendor.sh` copies what builds `criu` (compel, criu, images, include, soccr and
`scripts/protobuf-gen.sh`, without soccr's tests), drops the make build (every Makefile and the
`compel/include/uapi` symlinks it relied on) and rewrites `bzl/vendor.bzl` with
the commit, its version and its date. Files of this tree are not edited here;
the first-party ones are `vendor.sh`, this README, `BUILD.bazel`,
`MODULE.bazel` and `bzl/`.

## The build

`BUILD.bazel` reproduces what `make criu` did, step for step:

| make                                                    | Bazel                                                                   |
| ------------------------------------------------------- | ----------------------------------------------------------------------- |
| `version.h`, `compel/include/version.h`                 | genrules from `bzl/vendor.bzl`                                          |
| `config.h` feature tests                                | `config_h`, the results for glibc 2.35 and Linux 6.1 headers            |
| `gen-syscalls.pl`                                       | `compel_syscalls`, with rules_perl's hermetic perl                      |
| `protoc --c_out` over `images/*.proto`                  | `images_pb_c`, with `protoc-gen-c` built from source (`@protobuf_c`)    |
| `scripts/protobuf-gen.sh`                               | `protobuf_desc_gen_h`                                                   |
| symlinks (`include/common/asm`, `compel/include/asm`)   | `stage` targets that place the files at those paths                     |
| `ld -T compel-pack.lds.S` + `compel-host hgen`          | `compel_blob` (`bzl/criu.bzl`), with the toolchain's `ld.lld`           |
| `-iquote`/`-I` of each object                           | the same flags, through `iquote()`/`isystem()`                          |

`criu` links protobuf-c, libnl, libnet and libuuid statically and needs only
glibc 2.35 or newer at run time. It is built for that glibc and for Linux 6.1
UAPI headers (`:linux_arm64_glibc_2_35`); every target-side library carries
`target_compatible_with` for that glibc, so `//...` on the default platform
skips them. Only aarch64 is wired (`ARCH` in `bzl/criu.bzl`).

`protoc-gen-c` 1.5.2 still calls `FieldDescriptor::label()`, gone from the
protobuf the graph resolves; `bzl/protobuf_c_label.patch` derives it from
`is_repeated()`/`is_required()`.

zdtm is not vendored yet: its runner starts and stops every test with make.
