use std::fs;
use std::io::Result;
use std::path::{Path, PathBuf};

/// The protos to compile, under `proto/`.
const PROTOS: [&str; 27] = [
    "src/main/protobuf/failure_details.proto",
    "src/main/protobuf/command_line.proto",
    "src/main/protobuf/option_filters.proto",
    "src/main/protobuf/invocation_policy.proto",
    "src/main/protobuf/strategy_policy.proto",
    "src/main/protobuf/action_cache.proto",
    "src/main/java/com/google/devtools/build/lib/packages/metrics/package_load_metrics.proto",
    "worker.proto",
    "build/bazel/remote/execution/v2/remote_execution.proto",
    "build/bazel/remote/asset/v1/remote_asset.proto",
    "build/bazel/semver/semver.proto",
    "google/protobuf/timestamp.proto",
    "build/bazel/build_event_stream/build_event_stream.proto",
    "google/devtools/build/v1/build_events.proto",
    "google/devtools/build/v1/build_status.proto",
    "google/devtools/build/v1/publish_build_event.proto",
    "google/protobuf/wrappers.proto",
    "google/protobuf/duration.proto",
    "google/protobuf/any.proto",
    "google/api/annotations.proto",
    "google/api/http.proto",
    "google/api/client.proto",
    "google/api/field_behavior.proto",
    "tools/protos/spawn.proto",
    "google/longrunning/operations.proto",
    "google/rpc/status.proto",
    "google/bytestream/bytestream.proto",
];

/// Post-processes the generated file to fix semver references and add clippy allow
fn fix_semver_references(out_dir: &Path) -> Result<()> {
    let remote_execution_file = out_dir.join("build.bazel.remote.execution.v2.rs");
    let content = fs::read_to_string(&remote_execution_file)?.replace(
        "super::super::super::semver::SemVer",
        "crate::build::bazel::semver::SemVer",
    );
    fs::write(
        &remote_execution_file,
        format!("#[allow(clippy::doc_lazy_continuation)]\n{content}"),
    )
}

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

fn main() -> Result<()> {
    println!("cargo:rerun-if-changed=proto");

    let include = env_path("CARGO_MANIFEST_DIR").join("proto");
    let protos = PROTOS.map(|proto| include.join(proto));

    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .disable_comments(".")
        .type_attribute(
            ".ferris.rbe.worker.WorkerMessage.payload",
            "#[allow(clippy::large_enum_variant)]",
        )
        .compile_protos(&protos, &[include])?;

    fix_semver_references(&env_path("OUT_DIR"))
}
