# Test coverage

How much of `rbe_lib` (`src`, crate `rbe_server`) the tests run,
measured before splitting it into crates ([crates.md](crates.md)). Every
step of that plan that moves code measures again and compares per file: no
moved file may lose covered lines.

## Measuring

With this module as the workspace ([standalone.md](standalone.md)), where its
crates are the main repository's and so instrumented:

```bash
TESTS=$(bazel query "kind(rust_test, //crates/...)")
bazel coverage --instrumentation_filter='^//' $TESTS //:e2e_test
T=$(bazel info bazel-testlogs)
bazel run //tools/coverage:summary -- \
  --unit $(for t in $TESTS; do t=${t#//}; echo "$T/${t/:/\/}/coverage.dat"; done) \
  --e2e "$T/e2e_test/coverage.dat"
```

- `e2e_test` starts `server`, `worker` and `snapshot` as subprocesses. They
  inherit `LLVM_PROFILE_FILE` and write their own profiles, and the test's
  `RUST_COVERAGE_OBJECTS` hands their binaries to `llvm-cov`. rules_rust
  0.70.0 only gives `llvm-cov` the test binary, so
  `third_party/patches/rules_rust-0001-coverage-extra-objects.patch` (the
  same patch Cosmos applies) adds those
  objects.
- The test ends `server` and `worker` with SIGKILL (`kill_on_drop`,
  `restart_server`), and LLVM writes a profile only at a clean exit, so their
  profiles were lost and the e2e share of `server` depended on luck (12.7 %
  on 2026-11-24, 0 % on a rerun). `tests/e2e.rs` starts them with LLVM's
  continuous mode (`%c` in `LLVM_PROFILE_FILE`): the counters live in a
  mapped file that survives the kill. Two runs differ by 3 of 6,780 covered
  lines, branches that depend on timing.
- rules_rust compiles `rbe_lib` from copies under `bazel-out/<config>/bin/`.
  Bazel's lcov merger keeps only instrumented source files and dropped those
  records, so every module but `tls_roots` reported nothing. The same patch
  rewrites those `SF:` paths to the source tree.
- `summary` leaves out the lines of `#[cfg(test)] mod` blocks, which are the
  tests themselves. With them, the unit share read 81 % instead of 69 %.
- Lines are the ones `llvm-cov` instruments, not every line of the file:
  21,427 of the 71 k in `src/`, without test modules.

## Limits of this measurement

- It was measured on macOS (Apple silicon). That leaves out:
  - the 40 `#[cfg(target_os = "linux")]` items, which are not compiled;
  - the privileged tests (bwrap, tmpfs), which skip without
    `RBE_PRIVILEGED_TESTS`;
  - the one `#[ignore]` e2e benchmark.

  Comparisons between steps use the same machine and command.
- `rbe:conformance`, `rbe:snapshot-e2e` and the scripts under `local/` run real
  Bazel builds and CRIU against a local FerrisRBE. They are not measured here:
  what they cover on top of these numbers comes in step 2.
- Bazel's lcov merger drops about 14 `DA:` lines per e2e run whose counts
  `llvm-cov` reports wrapped below zero (`18446744073709…`), from profiles
  cut short mid-update; it logs each one as an invalid number.
- The `snapshot`, `ci` and `cli` binaries are outside `rbe_lib`. The plan
  changes their dependencies, not their code, and they are not in these tables.

## By module (2026-11-26, `main` at 8bf1034d)

Unit is `rbe_lib_test`, E2E is `e2e_test` and Both is their union.

| Module | Lines | Unit % | E2E % | Both % |
| --- | ---: | ---: | ---: | ---: |
| `total` | 21427 | 69.4 | 31.7 | 75.1 |
| `server` | 6599 | 49.9 | 33.1 | 63.5 |
| `bes` | 6001 | 75.7 | 12.6 | 77.3 |
| `worker` | 1983 | 73.3 | 56.7 | 74.7 |
| `proxy` | 1820 | 78.5 | 10.2 | 80.7 |
| `execution` | 1192 | 86.3 | 64.8 | 87.2 |
| `cas` | 1132 | 77.9 | 41.4 | 85.2 |
| `cache` | 1072 | 89.4 | 39.4 | 89.9 |
| `metrics.rs` | 937 | 81.1 | 72.6 | 85.6 |
| `mcp` | 535 | 70.1 | 10.8 | 74.6 |
| `types.rs` | 73 | 90.4 | 76.7 | 94.5 |
| `grpc_credentials.rs` | 36 | 88.9 | 100.0 | 100.0 |
| `tls_roots` | 32 | 100.0 | 100.0 | 100.0 |
| `readiness.rs` | 15 | 100.0 | 60.0 | 100.0 |

## By file

| File | Lines | Unit % | E2E % | Both % |
| --- | ---: | ---: | ---: | ---: |
| `bes/storage.rs` | 3071 | 78.2 | 16.7 | 79.8 |
| `server/mod.rs` | 941 | 0.0 | 49.2 | 49.2 |
| `metrics.rs` | 937 | 81.1 | 72.6 | 85.6 |
| `server/execution_service.rs` | 638 | 71.6 | 72.9 | 83.4 |
| `bes/api.rs` | 595 | 67.2 | 12.1 | 68.1 |
| `worker/k8s.rs` | 500 | 66.0 | 36.8 | 66.0 |
| `execution/engine.rs` | 470 | 89.8 | 65.1 | 90.0 |
| `server/sandbox.rs` | 466 | 83.0 | 1.1 | 84.1 |
| `worker/materializer.rs` | 457 | 63.9 | 61.3 | 65.2 |
| `worker/output_uploader.rs` | 441 | 84.8 | 76.2 | 89.1 |
| `bes/journal.rs` | 441 | 81.0 | 0.0 | 81.0 |
| `proxy/pull.rs` | 437 | 77.8 | 6.4 | 78.5 |
| `proxy/artifact.rs` | 437 | 84.0 | 0.0 | 84.0 |
| `server/auth.rs` | 426 | 65.5 | 54.0 | 78.4 |
| `server/worker_service.rs` | 413 | 73.8 | 82.3 | 87.4 |
| `mcp/mod.rs` | 404 | 66.1 | 12.6 | 70.3 |
| `server/prefetch.rs` | 398 | 43.5 | 1.3 | 44.7 |
| `server/spot.rs` | 396 | 41.9 | 1.5 | 43.4 |
| `execution/scheduler.rs` | 396 | 95.5 | 72.7 | 95.5 |
| `server/leader.rs` | 366 | 36.1 | 1.1 | 37.2 |
| `server/nodes.rs` | 356 | 27.5 | 0.0 | 27.5 |
| `cas/backends/disk.rs` | 338 | 84.6 | 69.8 | 87.3 |
| `bes/lease.rs` | 334 | 91.9 | 5.7 | 91.9 |
| `server/snapshot.rs` | 317 | 35.0 | 1.6 | 36.6 |
| `bes/service.rs` | 303 | 8.6 | 6.9 | 15.5 |
| `bes/warm.rs` | 298 | 99.3 | 0.0 | 99.3 |
| `cas/backends/grpc.rs` | 282 | 57.8 | 78.4 | 84.0 |
| `server/byte_stream.rs` | 267 | 31.5 | 71.5 | 74.5 |
| `cas/backends/tiered.rs` | 262 | 86.6 | 0.0 | 86.6 |
| `proxy/store.rs` | 234 | 92.7 | 10.7 | 92.7 |
| `cache/disk_action_cache.rs` | 234 | 78.6 | 56.0 | 81.2 |
| `bes/profile.rs` | 232 | 78.4 | 0.0 | 78.4 |
| `cas/backends/object.rs` | 227 | 82.4 | 0.0 | 82.4 |
| `server/image_gc.rs` | 224 | 87.9 | 0.0 | 87.9 |
| `server/remote_asset_service.rs` | 221 | 79.6 | 5.0 | 81.0 |
| `bes/archive.rs` | 219 | 87.2 | 0.0 | 87.2 |
| `server/cas_service.rs` | 217 | 55.8 | 56.2 | 80.6 |
| `cache/tiered_action_cache.rs` | 208 | 92.3 | 0.0 | 92.3 |
| `worker/process.rs` | 182 | 68.1 | 54.9 | 68.1 |
| `proxy/index.rs` | 180 | 87.2 | 26.1 | 87.2 |
| `execution/state_machine.rs` | 178 | 84.3 | 58.4 | 86.5 |
| `server/tenant.rs` | 177 | 91.5 | 43.5 | 98.9 |
| `server/autoscale.rs` | 176 | 33.5 | 3.4 | 36.9 |
| `cache/lru.rs` | 166 | 94.0 | 57.8 | 94.0 |
| `proxy/fetcher.rs` | 157 | 87.3 | 10.2 | 87.3 |
| `worker/beneath.rs` | 155 | 94.8 | 80.0 | 94.8 |
| `bes/live.rs` | 152 | 23.0 | 18.4 | 36.8 |
| `cache/sharded_layout.rs` | 148 | 93.9 | 85.1 | 93.9 |
| `server/aws.rs` | 144 | 29.9 | 0.0 | 29.9 |
| `cache/action_cache.rs` | 142 | 85.2 | 40.1 | 85.2 |
| `proxy/routes.rs` | 135 | 25.2 | 17.8 | 25.2 |
| `mcp/prometheus.rs` | 131 | 82.4 | 5.3 | 87.8 |
| `proxy/config.rs` | 121 | 62.8 | 35.5 | 93.4 |
| `cache/action_cache_log.rs` | 114 | 96.5 | 10.5 | 96.5 |
| `server/action_cache_service.rs` | 112 | 84.8 | 68.8 | 96.4 |
| `execution/output_handler.rs` | 104 | 40.4 | 46.2 | 46.2 |
| `bes/config.rs` | 91 | 100.0 | 60.4 | 100.0 |
| `worker/blob_batcher.rs` | 90 | 82.2 | 83.3 | 84.4 |
| `server/compression.rs` | 84 | 92.9 | 92.9 | 94.0 |
| `bes/redact.rs` | 83 | 100.0 | 0.0 | 100.0 |
| `types.rs` | 73 | 90.4 | 76.7 | 94.5 |
| `bes/console.rs` | 72 | 95.8 | 0.0 | 95.8 |
| `server/capabilities_service.rs` | 65 | 0.0 | 23.1 | 23.1 |
| `server/role.rs` | 62 | 90.3 | 66.1 | 95.2 |
| `worker/cgroup.rs` | 60 | 60.0 | 6.7 | 60.0 |
| `server/critical_actions.rs` | 60 | 91.7 | 45.0 | 100.0 |
| `cache/object_action_cache.rs` | 60 | 93.3 | 0.0 | 93.3 |
| `server/kube.rs` | 57 | 70.2 | 0.0 | 70.2 |
| `bes/ui.rs` | 57 | 98.2 | 5.3 | 98.2 |
| `worker/action_user.rs` | 53 | 66.0 | 0.0 | 66.0 |
| `proxy/singleflight.rs` | 53 | 90.6 | 5.7 | 90.6 |
| `bes/models.rs` | 53 | 90.6 | 84.9 | 90.6 |
| `worker/exec_path.rs` | 45 | 93.3 | 46.7 | 93.3 |
| `execution/results.rs` | 44 | 84.1 | 59.1 | 84.1 |
| `grpc_credentials.rs` | 36 | 88.9 | 100.0 | 100.0 |
| `proxy/classifier.rs` | 34 | 100.0 | 0.0 | 100.0 |
| `tls_roots/lib.rs` | 32 | 100.0 | 100.0 | 100.0 |
| `proxy/error.rs` | 32 | 56.2 | 0.0 | 56.2 |
| `cas/mod.rs` | 17 | 76.5 | 35.3 | 76.5 |
| `readiness.rs` | 15 | 100.0 | 60.0 | 100.0 |
| `server/audit.rs` | 12 | 100.0 | 100.0 | 100.0 |
| `cas/error.rs` | 6 | 100.0 | 100.0 | 100.0 |
| `server/request_metadata.rs` | 4 | 100.0 | 75.0 | 100.0 |

## Gaps by crate boundary (step 2, 2026-11-26)

Same run as the tables above. For each proposed crate,
every `pub` or `pub(crate)` function of the files it will take, counted as
covered when either suite runs at least one of its instrumented lines.

| Crate | Takes | Functions | Covered | Not covered | Not instrumented |
| --- | --- | ---: | ---: | ---: | ---: |
| `rbe_core` | `types`, `readiness`, `grpc_credentials`, `tls_roots`, `server/{tenant,role}` | 50 | 49 | 1 | 0 |
| `rbe_sandbox` | `server/{sandbox,kube}` | 17 | 15 | 2 | 0 |
| `rbe_metrics` | `metrics.rs` | 53 | 34 | 19 | 0 |
| `rbe_storage` | `cas`, `cache` | 111 | 103 | 8 | 0 |
| `rbe_proxy` | `proxy` | 70 | 65 | 5 | 0 |
| `rbe_worker` | `worker` | 83 | 64 | 14 | 5 |
| `rbe_execution` | `execution` | 61 | 58 | 3 | 0 |
| `rbe_bes` | `bes` | 145 | 127 | 18 | 0 |
| `rbe_mcp` | `mcp` | 7 | 7 | 0 | 0 |

The edges the plan has to cut are covered: `tenant`, `request_tenant`,
`request_membership`, `role` and `Principal`; `sandbox` and `kube` but for the
two functions below; the `worker::k8s` data types and `WorkerRegistry`/`WorkerView`
as used by `bes` and `mcp`; `sharded_layout`, `lru` and `object_action_cache`;
`output_handler::{inline_output_threshold, max_capture_size}`; and the
`bes::lease`/`bes::warm` items `snapshot` uses.

### What is not covered

Each function falls in one class:

- **A**: called across a boundary the plan cuts, with logic (5 or more
  instrumented lines), and reachable from a unit or e2e test without a
  cluster or AWS.
- **B**: a trivial accessor or builder setter (4 lines or fewer), or a
  function called only inside its own crate.
- **C**: needs a real Kubernetes, AWS or privileged host. What exercises it,
  not measured here, is named.
- **D**: no caller in the repository.
- **E**: compiled only on Linux, or the non-Linux stub of such code.

| Crate | Function | Lines | Called from | Class | Exercised by (not measured) |
| --- | --- | ---: | --- | --- | --- |
| `rbe_core` | `server/role.rs` `Role::closed_status` | 3 | `bes/service`, `server/{execution,worker}_service` | B | |
| `rbe_sandbox` | `server/sandbox.rs` `reap` | 20 | `server/mod` | A | `local/kind/runs.sh` |
| `rbe_sandbox` | `server/kube.rs` `Kube::in_cluster` | 17 | `server/{mod,autoscale,leader,nodes}` | C | `local/kind/*`, production |
| `rbe_metrics` | `record_proxy_request`, `record_proxy_coalesced` | 8, 5 | `proxy/{routes,pull}` | A | |
| `rbe_metrics` | `record_execution_abandoned`, `record_execution_unserved` | 5, 5 | `execution/engine` | A | |
| `rbe_metrics` | `record_cas_find_missing`, `record_cas_backfill`, `record_cas_refresh`, `record_action_cache_backfill` | 8, 10, 8, 5 | `cas/backends/tiered`, `server/mod` | A | |
| `rbe_metrics` | `record_cas_refresh_done`, `record_autoscale_target` | 4, 3 | `server/{mod,autoscale}` | B | |
| `rbe_metrics` | `record_warm_planner`, `record_warm_producer_launch`, `record_warm_job_image` | 8, 5, 5 | `bes/lease` | A | `rbe:snapshot-e2e`, `local/ephemeral` |
| `rbe_metrics` | `set_spot_instances`, `record_spot_termination`, `record_spot_launch_failure`, `set_spot_price`, `set_ondemand_price`, `clear_spot` | 8, 17, 5, 5, 5, 5 | `server/spot` | C | production only: the setters need no AWS, but their only caller reads the EC2 spot API |
| `rbe_storage` | `cas/backends/object.rs` `ObjectStoreBackend::s3_from_env` | 8 | `server/mod` | C | `local/kind` (SeaweedFS), `local/ephemeral/producer` |
| `rbe_storage` | `ObjectStoreBackend::{store, prefix}`, `DiskBackend::max_size_bytes`, `DiskActionCache::{max_size_bytes, len, is_empty}`, `L1ActionCache::is_empty` | 3 each | `server/mod`, internal | B | |
| `rbe_proxy` | `proxy/artifact.rs` `Ecosystem::parse` | 14 | `bes/api`, `mcp` | A | |
| `rbe_proxy` | `proxy/error.rs` `ProxyError::metric_label` | 11 | `proxy/routes` (same crate) | B | |
| `rbe_proxy` | `proxy/routes.rs` `serve` | 13 | none (re-exported; `server` mounts `router`) | D | |
| `rbe_proxy` | `ProxyIndex::invalidate`, `SingleFlight::len` | 3 each | internal | B | |
| `rbe_worker` | `worker/action_user.rs` `hand_over` | 17 | `bin/worker`, `worker/process` | C | worker pods (needs root and a second uid) |
| `rbe_worker` | `worker/cgroup.rs` `delegate_main`, `Delegation::{setup, action}`, `ActionCgroup::{procs_fd, finish}` | Linux | `bin/worker` | E | worker pods, `rbe:privileged-test` (partly) |
| `rbe_worker` | the same five as non-Linux stubs, `Delegation::actions_memory_max`, `ActionCgroup::name` | 3 each | `bin/worker` | E/B | |
| `rbe_worker` | `worker/k8s.rs` `K8sWorker::{new, run, worker_id}` | 18, 50, 3 | none | D | |
| `rbe_worker` | `WorkerRegistry::{send_assignment_to_worker, list_workers}`, `WorkerStats::queue_depth` | 12, 6, 3 | none | D | |
| `rbe_execution` | `execution/output_handler.rs` `OutputResult::truncated` | 6 | `execution/output_handler` (same crate; `worker/process` has its own `Captured::truncated`) | B | |
| `rbe_execution` | `OutputResult::is_stored`, `ResultsStore::is_empty` | 3 each | `server/execution_service`, internal | B | |
| `rbe_bes` | `bes/profile.rs` `load` | 42 | `bes/api`, `mcp` | A | |
| `rbe_bes` | `BesStorage::get_misses`, `BesStorage::get_test_history_page` | 20, 32 | `bes/api`, `mcp` | A | |
| `rbe_bes` | `BesStorage::{get_profile_blob, get_saved_profile, save_profile, get_placements}` | 20, 10, 10, 14 | `bes/profile` (same crate) | A* | |
| `rbe_bes` | `bes/journal.rs` `Journal::spawn_follower`, `BesService::with_journal` | 15, 5 | `server/mod` | A | `local/kind` (two replicas) |
| `rbe_bes` | `WarmLeases::report_job_images`, `report_planner`, `report_launch` | 14, 5, 5 | `server/{prefetch,snapshot}` | A | `rbe:snapshot-e2e`, `local/ephemeral` |
| `rbe_bes` | `BesStorage::{with_annex_export, with_evicted, take_annex, put_annex, reindex_labels, finalize}` | 3 to 5 | `server/mod`, internal | B | |

A\*: inside `rbe_bes`, but only reachable through `profile::load`, so a test of
`load` covers them.

### Threshold (proposed)

- Step 3 covers class A: 21 functions, about 245 instrumented lines (300
  with the A\* ones `profile::load` reaches), in three
  MRs by boundary: `rbe_metrics` (the 11 A recorders, one test per family
  through the rendered `/metrics`), `rbe_bes` + `rbe_mcp` (`profile::load`
  with what it reaches, `get_misses`, `get_test_history_page`, the journal
  follower and the warm-lease reports), and `rbe_sandbox` + `rbe_proxy`
  (`reap`, `Ecosystem::parse`).
- Classes B, C and E stay uncovered and are tracked by the per-file rule:
  no moved file may lose covered lines.
- Class D is dead code (`K8sWorker`, three `WorkerRegistry`/`WorkerStats`
  functions and `proxy::serve`, about 105 lines). Per the plan it is noted
  here and removed in its own MR, not in a move.
