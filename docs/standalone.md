# FerrisRBE on its own

FerrisRBE is a Bazel module, `ferrisrbe`, that builds with this directory as
the workspace. Cosmos, the monorepo it grew in, keeps it in `bazel/rbe` and
names it `@ferrisrbe`, a dependency wired with `local_path_override`; here it
is the main repository.

```bash
bazel build --config=linux-arm64 //...
bazel test --config=linux-arm64 //...
bazel build --config=linux-arm64 --config=lint //...   # clippy -D warnings and rustfmt
```

The images, the server and the CLI target Linux on arm64 (`linux-arm64`
registers the hermetic LLVM toolchain the C dependencies and CRIU build with).
CRIU is the module `criu`, in `third_party/criu` (`../criu` inside Cosmos),
the same 4.2.1 the product ships.

## What only applies here

`MODULE.bazel` carries what a dependency's module cannot impose on the one that
uses it, and Bazel ignores when FerrisRBE is not the root:

- `local_path_override` of `criu` to `third_party/criu` (`../criu` inside
  Cosmos);
- `git_override` of `rules_vite`, with
  `third_party/patches/rules_vite-0001-vite-build-in-a-dependency-module.patch`
  (its `vite_build` takes the sources of a module that is not the root), and of
  `rules_py`;
- `single_version_override` of `rules_rust` with the coverage patch
  ([coverage.md](coverage.md));
- the Rust toolchain, registered as a dev dependency.

Cosmos applies the same overrides in its own `MODULE.bazel`, so both build the
same thing. The module asks for rules_js 3.6.1 or later: before 3.5.1 its
package store pointed its symlinks two characters off when the `node_modules`
tree lives in an external repository, which is where it lives when Cosmos
depends on this module.

## Remote cache and execution

`--config=remote` runs the actions on Linux workers whose platform has
`OSFamily=linux` (`//platforms:linux_arm64_remote`) and keeps outputs remote.
The endpoint is the site's, in `user.bazelrc` (ignored by git):

```
build --remote_executor=grpcs://<host>
build --remote_cache=grpcs://<host>
common --credential_helper=<host>=<helper>
```

## CI

Cosmos's `rbe:standalone` job runs those three commands whenever the module or
CRIU changes, against the cluster's FerrisRBE.
