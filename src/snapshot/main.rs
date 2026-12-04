//! `snapshot`: warm Bazel servers for CI. `checkpoint` and `resume` dump a
//! running server with CRIU and bring it back over the same files; `image`
//! keeps a volume holding them in the FerrisRBE CAS as a block image;
//! `volume` drives the dm-thin volumes producers keep them on; `produce`
//! and `job-warm` are the producers and the job pods' warm-up built on those.

mod bazel_server;
mod cpu;
mod host_files;
mod image;
#[cfg(target_os = "linux")]
mod job_warm;
mod prepare;
#[cfg(target_os = "linux")]
mod produce;
#[cfg(target_os = "linux")]
mod volume;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures::{stream, StreamExt, TryStreamExt};
use rbe_core::grpc_credentials::{with_tls, AuthChannel, BearerAuth};
use rbe_core::types::DigestInfo;
use rbe_proto::build::bazel::remote::execution::v2::{
    action_cache_client::ActionCacheClient, ActionResult, Digest, GetActionResultRequest,
    OutputFile, UpdateActionResultRequest,
};
use rbe_storage::cas::backends::grpc::GrpcCasBackend;
use rbe_storage::cas::CasBackend;
use serde::{Deserialize, Serialize};
use tonic::transport::Channel;

const USAGE: &str = "ferris-runner: warm Bazel servers for CI runners

USAGE:
  ferris-runner checkpoint [--scratch <DIR>] [--leave-running] <OUTPUT_USER_ROOT>
      dump every Bazel server running under it
  ferris-runner resume [--scratch <DIR>] [--images <DIR>] [--only <OUTPUT_BASE>] [--background] <OUTPUT_USER_ROOT>
      bring back the servers it dumped, then reserve-pids
  ferris-runner unpack <OUTPUT_USER_ROOT> <IMAGES_DIR>
      decompress its dumps once, for every pod that resumes with --images
  ferris-runner reserve-pids   run before Bazel starts a server that is dumped later
  ferris-runner get           Bazel credential helper: FERRIS_CI_TOKEN as a bearer token
  ferris-runner prepare
      check the CI job out as its user, add its build metadata (FERRIS_JOB_METADATA=off skips them),
      a credential helper for FerrisRBE's hosts (FERRIS_JOB_RBE_HOSTS or FERRIS_ENDPOINT's; FERRIS_JOB_CREDENTIALS=off skips it) and
      --nowatchfs when due to FERRIS_JOB_BAZELRC (~/.bazelrc); prints the `cd` for eval \"$(ferris-runner prepare)\"
  ferris-runner prepare --print
      the CI job this environment describes (forge, profile, commit, ref, clone URL)
  ferris-runner prepare checkout
      that job's commit in its workspace, as the job's user, the token from a credential helper
  ferris-runner prepare ignored-changes <GENERATION> <COMMIT>
      the files of .bazelignore'd local modules changed between them, which the watcher misses
  ferris-runner image push --name <NAME> [--alias <NAME>] [--meta key=value]... [--scratch <DIR>] <DEVICE|IMAGE>
      store an ext4 volume (or a sparse image file of one) as a block image
  ferris-runner image pull --name <NAME> [--jobs <N>] [--base <IMAGE>] <IMAGE>
      rebuild it as a sparse file and print its metadata as JSON; the chunks
      it shares with an earlier pull at --base are copied from there
  ferris-runner produce
      central producer: keep warm the profile FerrisRBE leases it on a thin
      volume and push a block image of every new commit (env: POD_NAME,
      FERRIS_API_URL, FERRIS_ORIGINS, FERRIS_POOL_SIZE, ...)
  ferris-runner produce --once
      one stateless round of a pooled producer: lease a profile, start from
      warm/<profile>/latest on a loop device, replay it at HEAD, push the
      image file and exit (env: as produce)
  ferris-runner job-warm <TYPE>
      before a job in an ephemeral pod: mount the central image that serves
      JOB_NAME (CI_JOB_NAME until the next release) as the pod's cache and resume the server of TYPE from it
      (cache: only the files)
  ferris-runner prefetch <JOB>...
      take onto the node the central image of each CI job, dumps decompressed,
      for its pods' job-warm; drops the node's own generation (env as job-warm)
  ferris-runner volume setup --dir <DIR> --pool <NAME> --volume <NAME> --size <SIZE> [--owner <UID:GID>] <MOUNTPOINT>
      a dm-thin pool on loop files under DIR, its volume formatted and mounted
  ferris-runner volume freeze --dir <DIR> --pool <NAME> --volume <NAME> [--as <NAME>]
      snapshot the volume; print the snapshot's thin id and, activated as NAME, its device
  ferris-runner volume drop --dir <DIR> --pool <NAME> [--device <NAME>] <THIN_ID>
      deactivate a snapshot's device and delete the snapshot
  ferris-runner volume trim <MOUNTPOINT>
      hand the blocks no file uses back to the pool
  ferris-runner volume destroy --dir <DIR> --pool <NAME> [--device <NAME>]... [<MOUNTPOINT>]
      unmount, remove the devices and the pool, delete its files

  --scratch: CRIU works on the images in DIR (best in memory) and the output
  base keeps them compressed. --images: restore from the images `unpack` left
  in DIR, which may be read-only. --only: resume that output base's server
  alone. --leave-running: the servers keep running after the dump.
  --background: return once the dumped output bases are locked and resume in
  a child.

ENV:
  FERRIS_ENDPOINT   gRPC endpoint of FerrisRBE (required by the commands that reach it)
  FERRIS_TOKEN      bearer token; FERRIS_TOKEN_ENV names another variable to read it from
  FERRIS_INSTANCE   REAPI instance name (default empty)
  FERRIS_API_URL    HTTP API of the server (e.g. https://rbe.example.com): image pull
                    then reads the chunks straight from S3
  Each FERRIS_* variable is read under its former RBE_* name too, with a
  warning, for one more release.";

const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Chunk {
    hash: String,
    size: i64,
}

impl Chunk {
    fn digest(&self) -> Result<DigestInfo> {
        DigestInfo::new(&self.hash, self.size).context("invalid chunk digest in the manifest")
    }
}

/// Waits between the attempts of a call to FerrisRBE that failed with what
/// looks transient: about a minute in all, longer than a rolling update of
/// rbe-cache takes to hand a connection to the other replica.
const RETRY_DELAYS: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

/// Whether an error from FerrisRBE is worth another attempt: a connection
/// that dropped or a server that was briefly away, not a missing blob or
/// manifest, which a cold round expects.
fn is_transient(error: &str) -> bool {
    [
        "Unavailable",
        "tcp connect",
        "transport error",
        "connection reset",
        "broken pipe",
        "DeadlineExceeded",
    ]
    .iter()
    .any(|marker| error.contains(marker))
}

/// Runs `call` again after each of [`RETRY_DELAYS`] while it fails with a
/// transient error; `what` names it in the log.
async fn retrying<T, F, Fut>(what: &str, mut call: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(e) => {
                let text = format!("{e:#}");
                let Some(delay) = delays.next().filter(|_| is_transient(&text)) else {
                    return Err(e);
                };
                eprintln!("{what} failed, again in {} s: {text}", delay.as_secs());
                tokio::time::sleep(*delay).await;
            }
        }
    }
}

/// The gRPC endpoint in `FERRIS_ENDPOINT`; there is no default server to fall
/// back to.
fn endpoint(configured: Option<String>) -> Result<String> {
    configured.context(
        "FERRIS_ENDPOINT is not set: it names the gRPC endpoint of FerrisRBE, e.g. https://rbe-grpc.example.com",
    )
}

struct Remote {
    cas: Arc<GrpcCasBackend>,
    action_cache: ActionCacheClient<AuthChannel>,
    instance: String,
    token: Option<String>,
    api_url: Option<String>,
}

impl Remote {
    async fn connect() -> Result<Self> {
        let endpoint = endpoint(rbe_core::env::non_empty("FERRIS_ENDPOINT"))?;
        let token_env =
            rbe_core::env::var("FERRIS_TOKEN_ENV").unwrap_or_else(|_| "FERRIS_TOKEN".to_string());
        let token = rbe_core::env::non_empty(&token_env);
        let auth = BearerAuth::new(token.as_deref()).map_err(anyhow::Error::msg)?;
        let cas = GrpcCasBackend::new(&endpoint, auth.clone())
            .await
            .with_context(|| format!("connecting to {endpoint}"))?;
        let url = if endpoint.contains("://") {
            endpoint.clone()
        } else {
            format!("http://{endpoint}")
        };
        let channel = with_tls(Channel::from_shared(url)?)?.connect().await?;
        Ok(Self {
            cas: Arc::new(cas),
            action_cache: ActionCacheClient::with_interceptor(channel, auth),
            instance: rbe_core::env::var("FERRIS_INSTANCE").unwrap_or_default(),
            token,
            api_url: rbe_core::env::non_empty("FERRIS_API_URL")
                .map(|url| url.trim_end_matches('/').to_string()),
        })
    }

    /// Stores `manifest` and records it under `key` in the Action Cache.
    async fn record(&self, key: Digest, manifest: Bytes) -> Result<()> {
        let stored = self.put(manifest).await?;
        let request = UpdateActionResultRequest {
            instance_name: self.instance.clone(),
            action_digest: Some(key),
            action_result: Some(ActionResult {
                output_files: vec![OutputFile {
                    path: rbe_core::warm_protocol::IMAGE_MANIFEST_PATH.to_string(),
                    digest: Some(Digest {
                        hash: stored.hash,
                        size_bytes: stored.size,
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        retrying("recording the manifest", || {
            let (mut client, request) = (self.action_cache.clone(), request.clone());
            async move {
                client
                    .update_action_result(request)
                    .await
                    .map(|_| ())
                    .map_err(|status| anyhow::anyhow!("{status:?}"))
                    .context("recording the manifest in the Action Cache")
            }
        })
        .await
    }

    /// The manifest recorded under `key`; `what` names it in errors.
    async fn lookup(&self, key: Digest, what: &str) -> Result<Bytes> {
        let request = GetActionResultRequest {
            instance_name: self.instance.clone(),
            action_digest: Some(key),
            ..Default::default()
        };
        let result = retrying(&format!("looking up the {what}"), || {
            let (mut client, request) = (self.action_cache.clone(), request.clone());
            async move {
                client
                    .get_action_result(request)
                    .await
                    .map(|response| response.into_inner())
                    .map_err(|status| anyhow::anyhow!("{status:?}"))
                    .with_context(|| format!("no {what}"))
            }
        })
        .await?;
        let digest = result
            .output_files
            .into_iter()
            .find(|file| file.path == rbe_core::warm_protocol::IMAGE_MANIFEST_PATH)
            .and_then(|file| file.digest)
            .with_context(|| format!("{what} has no manifest"))?;
        self.get(&Chunk {
            hash: digest.hash,
            size: digest.size_bytes,
        })
        .await
    }

    async fn put(&self, data: Bytes) -> Result<Chunk> {
        let digest = DigestInfo::from_bytes(&data);
        retrying("uploading a blob", || {
            let data = data.clone();
            async move {
                self.cas
                    .write_stream(&digest, stream::once(async move { Ok(data) }).boxed())
                    .await
                    .with_context(|| format!("uploading blob {}", digest.hash_to_string()))
            }
        })
        .await?;
        Ok(Chunk {
            hash: digest.hash_to_string(),
            size: digest.size,
        })
    }

    async fn get(&self, chunk: &Chunk) -> Result<Bytes> {
        let digest = chunk.digest()?;
        let data = retrying("reading a blob", || async {
            let parts = self
                .cas
                .read_stream(&digest, 0, None)
                .await
                .with_context(|| format!("reading blob {}", chunk.hash))?
                .with_context(|| format!("blob {} is not in the CAS", chunk.hash))?;
            let parts: Vec<Bytes> = parts.try_collect().await?;
            anyhow::Ok(Bytes::from(parts.concat()))
        })
        .await?;
        if DigestInfo::from_bytes(&data) != digest {
            bail!("blob {} came back with other contents", chunk.hash);
        }
        Ok(data)
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

/// Positional arguments: what is neither a flag nor a flag's value.
fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg.starts_with("--") {
            rest.next();
        } else {
            out.push(arg.clone());
        }
    }
    out
}

fn metadata(args: &[String]) -> Result<BTreeMap<String, String>> {
    args.windows(2)
        .filter(|pair| pair[0] == "--meta")
        .map(|pair| {
            pair[1]
                .split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .with_context(|| format!("--meta {} is not key=value", pair[1]))
        })
        .collect()
}

async fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("image") => image::run(&args[1..]).await,
        Some("reserve-pids") => bazel_server::reserve_pids(),
        Some("get") => credential_helper_get(),
        Some("prepare") => prepare::run(&args[1..]),
        None | Some("help" | "--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command {other}\n\n{USAGE}"),
    }
}

/// `ferris-runner get`: Bazel's credential helper protocol, so the binary itself
/// can be a replay's `--credential_helper`. The request on stdin is drained;
/// every FerrisRBE host gets `FERRIS_CI_TOKEN` as a bearer token, or the
/// content of the file `FERRIS_CI_TOKEN_FILE` names, or nothing.
fn credential_helper_get() -> Result<()> {
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink())?;
    println!(
        "{}",
        credentials(
            ci_token(rbe_core::env::non_empty, |path| std::fs::read_to_string(
                path
            )
            .ok())
            .as_deref()
        )
    );
    Ok(())
}

/// `FERRIS_CI_TOKEN`, else the trimmed content of `FERRIS_CI_TOKEN_FILE`.
fn ci_token(
    var: impl Fn(&str) -> Option<String>,
    read: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    var("FERRIS_CI_TOKEN").or_else(|| {
        read(&var(produce::TOKEN_FILE_VAR)?)
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
    })
}

fn credentials(token: Option<&str>) -> serde_json::Value {
    match token {
        Some(token) => {
            serde_json::json!({"headers": {"Authorization": [format!("Bearer {token}")]}})
        }
        None => serde_json::json!({}),
    }
}

fn run_with_runtime() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run())
}

#[derive(Debug, PartialEq)]
enum Action {
    Checkpoint,
    Resume,
    Unpack,
}

/// `checkpoint`, `resume` and `unpack` with their options and directories.
#[derive(Debug, PartialEq)]
struct InPlace {
    action: Action,
    scratch: Option<PathBuf>,
    images: Option<PathBuf>,
    only: Option<PathBuf>,
    leave_running: bool,
    background: bool,
    root: PathBuf,
}

fn parse_in_place(args: &[String]) -> Option<Result<InPlace>> {
    let action = match args.first().map(String::as_str) {
        Some("checkpoint") => Action::Checkpoint,
        Some("resume") => Action::Resume,
        Some("unpack") => Action::Unpack,
        _ => return None,
    };
    let resume = action == Action::Resume;
    let mut parsed = InPlace {
        action,
        scratch: None,
        images: None,
        only: None,
        leave_running: false,
        background: false,
        root: PathBuf::new(),
    };
    let mut dirs = Vec::new();
    let mut rest = args[1..].iter();
    while let Some(arg) = rest.next() {
        let target = match arg.as_str() {
            "--scratch" if parsed.action != Action::Unpack => &mut parsed.scratch,
            "--images" if resume => &mut parsed.images,
            "--only" if resume => &mut parsed.only,
            "--leave-running" if parsed.action == Action::Checkpoint => {
                parsed.leave_running = true;
                continue;
            }
            "--background" if resume => {
                parsed.background = true;
                continue;
            }
            flag if flag.starts_with("--") => {
                return Some(Err(anyhow::anyhow!("unknown flag {flag}\n\n{USAGE}")))
            }
            dir => {
                dirs.push(PathBuf::from(dir));
                continue;
            }
        };
        match rest.next() {
            Some(dir) => *target = Some(PathBuf::from(dir)),
            None => return Some(Err(anyhow::anyhow!("{arg} takes a directory"))),
        }
    }
    match (&parsed.action, dirs.as_slice()) {
        (Action::Unpack, [root, images]) => {
            parsed.root = root.clone();
            parsed.images = Some(images.clone());
        }
        (Action::Checkpoint | Action::Resume, [root]) => parsed.root = root.clone(),
        _ => {
            return Some(Err(anyhow::anyhow!(
                "wrong directories for {}\n\n{USAGE}",
                args[0]
            )))
        }
    }
    Some(Ok(parsed))
}

/// `checkpoint`, `resume` and `unpack` need no runtime: CRIU only restores a
/// server while its PIDs and thread IDs are free, so no other threads run.
fn in_place() -> Option<Result<()>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_in_place(&args)? {
        Ok(parsed) => parsed,
        Err(e) => return Some(Err(e)),
    };
    let scratch = parsed.scratch.as_deref();
    let images = parsed.images.as_deref();
    Some(match parsed.action {
        Action::Checkpoint => {
            bazel_server::checkpoint_all(&parsed.root, scratch, parsed.leave_running).map(drop)
        }
        Action::Resume => bazel_server::resume_all(
            &parsed.root,
            scratch,
            images,
            parsed.only.as_deref(),
            parsed.background,
        ),
        Action::Unpack => images.map_or_else(
            || Err(anyhow::anyhow!("unpack takes an images directory")),
            |images| bazel_server::unpack_all(&parsed.root, images).map(drop),
        ),
    })
}

/// `ferris-runner volume` and `ferris-runner job-warm`, which manage their own
/// runtime: a resume needs every other thread gone.
fn linux_command() -> Option<Result<()>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    if !matches!(
        command,
        Some("volume" | "job-warm" | "prefetch" | "produce")
    ) {
        return None;
    }
    #[cfg(target_os = "linux")]
    return Some(match command {
        Some("produce") => match args.get(1..).unwrap_or_default() {
            [] => produce::run_central(),
            [once] if once == "--once" => produce::run_once(),
            _ => Err(anyhow::anyhow!(
                "ferris-runner produce takes no arguments or --once\n\n{USAGE}"
            )),
        },
        Some("job-warm") => match args.get(1..).unwrap_or_default() {
            [job_type] => job_warm::run(job_type),
            _ => Err(anyhow::anyhow!(
                "ferris-runner job-warm takes a job type\n\n{USAGE}"
            )),
        },
        Some("prefetch") => match args.get(1..).unwrap_or_default() {
            [] => Err(anyhow::anyhow!(
                "ferris-runner prefetch takes CI job names\n\n{USAGE}"
            )),
            jobs => job_warm::prefetch(jobs),
        },
        _ => volume_main(&args[1..]),
    });
    #[cfg(not(target_os = "linux"))]
    Some(Err(anyhow::anyhow!(
        "ferris-runner {} needs Linux",
        args[0]
    )))
}

#[cfg(target_os = "linux")]
fn volume_main(args: &[String]) -> Result<()> {
    let rest = args.get(1..).unwrap_or_default();
    let required =
        |name: &str| flag(rest, name).with_context(|| format!("{name} is required\n\n{USAGE}"));
    let dir = || required("--dir").map(PathBuf::from);
    let one_path = || match positional(rest).as_slice() {
        [path] => Ok(PathBuf::from(path)),
        _ => bail!("ferris-runner volume {} takes one path\n\n{USAGE}", args[0]),
    };
    match args.first().map(String::as_str) {
        Some("setup") => {
            let size = volume::parse_size(&required("--size")?)?;
            let owner = flag(rest, "--owner")
                .map(|owner| {
                    let (uid, gid) = owner.split_once(':').context("--owner takes UID:GID")?;
                    anyhow::Ok((uid.parse()?, gid.parse()?))
                })
                .transpose()?;
            let pool = volume::Pool::open(&dir()?, &required("--pool")?, Some(size))?;
            let device = pool.volume(&required("--volume")?)?;
            volume::mount_volume(&device, &one_path()?, owner)
        }
        Some("freeze") => {
            let pool = volume::Pool::open(&dir()?, &required("--pool")?, None)?;
            let thin = pool.freeze(&required("--volume")?)?;
            match flag(rest, "--as") {
                Some(name) => println!("{thin} {}", pool.activate(&name, thin)?.display()),
                None => println!("{thin}"),
            }
            Ok(())
        }
        Some("drop") => {
            let pool = volume::Pool::open(&dir()?, &required("--pool")?, None)?;
            let thin: u32 = one_path()?
                .to_str()
                .and_then(|id| id.parse().ok())
                .context("drop takes a thin id")?;
            if let Some(device) = flag(rest, "--device") {
                if !volume::deactivate(&device)? {
                    bail!(
                        "{device} is still open by {} users",
                        volume::open_count(&device)?.unwrap_or_default()
                    );
                }
            }
            pool.delete(thin)
        }
        Some("trim") => volume::trim(&one_path()?),
        Some("destroy") => {
            if let [mountpoint] = positional(rest).as_slice() {
                let mountpoint = Path::new(mountpoint);
                if volume::mounted_dev(mountpoint)?.is_some() {
                    volume::unmount(mountpoint)?;
                }
            }
            let devices: Vec<&str> = rest
                .windows(2)
                .filter(|pair| pair[0] == "--device")
                .map(|pair| pair[1].as_str())
                .collect();
            volume::Pool::destroy(&dir()?, &required("--pool")?, &devices)
        }
        _ => bail!("ferris-runner volume takes setup, freeze, drop, trim or destroy\n\n{USAGE}"),
    }
}

fn main() {
    if let Err(e) = linux_command()
        .or_else(in_place)
        .unwrap_or_else(run_with_runtime)
    {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_reads_the_token_from_the_environment_or_else_from_its_file() {
        let var = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        let read = |path: &str| (path == "/run/token").then(|| "secret\n".to_string());
        assert_eq!(
            ci_token(var(&[("FERRIS_CI_TOKEN", "env")]), read).as_deref(),
            Some("env")
        );
        assert_eq!(
            ci_token(var(&[("FERRIS_CI_TOKEN_FILE", "/run/token")]), read).as_deref(),
            Some("secret")
        );
        assert_eq!(
            ci_token(var(&[("FERRIS_CI_TOKEN_FILE", "/missing")]), read),
            None
        );
        assert_eq!(ci_token(var(&[]), read), None);
    }

    #[test]
    fn the_own_credential_helper_answers_with_the_token_or_nothing() {
        assert_eq!(
            credentials(Some("t\"k")).to_string(),
            r#"{"headers":{"Authorization":["Bearer t\"k"]}}"#
        );
        assert_eq!(credentials(None).to_string(), "{}");
    }

    #[test]
    fn without_rbe_endpoint_no_server_is_assumed() {
        let error = endpoint(None).unwrap_err().to_string();
        assert!(error.contains("FERRIS_ENDPOINT"), "{error}");
        assert_eq!(
            endpoint(Some("http://rbe:9094".into())).unwrap(),
            "http://rbe:9094"
        );
    }

    #[test]
    fn in_place_commands_take_their_flags_and_directories() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_in_place(&args(&[
                "resume",
                "--scratch",
                "/s",
                "--images",
                "/i",
                "--background",
                "/r"
            ]))
            .unwrap()
            .unwrap(),
            InPlace {
                action: Action::Resume,
                scratch: Some(PathBuf::from("/s")),
                images: Some(PathBuf::from("/i")),
                only: None,
                leave_running: false,
                background: true,
                root: PathBuf::from("/r"),
            }
        );
        assert_eq!(
            parse_in_place(&args(&["checkpoint", "/r"]))
                .unwrap()
                .unwrap(),
            InPlace {
                action: Action::Checkpoint,
                scratch: None,
                images: None,
                only: None,
                leave_running: false,
                background: false,
                root: PathBuf::from("/r"),
            }
        );
        assert_eq!(
            parse_in_place(&args(&["unpack", "/r", "/i"]))
                .unwrap()
                .unwrap(),
            InPlace {
                action: Action::Unpack,
                scratch: None,
                images: Some(PathBuf::from("/i")),
                only: None,
                leave_running: false,
                background: false,
                root: PathBuf::from("/r"),
            }
        );
        assert!(parse_in_place(&args(&["checkpoint", "--background", "/r"]))
            .unwrap()
            .is_err());
        assert!(
            parse_in_place(&args(&["checkpoint", "--images", "/i", "/r"]))
                .unwrap()
                .is_err()
        );
        assert!(parse_in_place(&args(&["unpack", "/r"])).unwrap().is_err());
        let producer = parse_in_place(&args(&["checkpoint", "--leave-running", "/r"]))
            .unwrap()
            .unwrap();
        assert!(producer.leave_running);
        let pod = parse_in_place(&args(&["resume", "--only", "/r/ob", "/r"]))
            .unwrap()
            .unwrap();
        assert_eq!(pod.only, Some(PathBuf::from("/r/ob")));
        assert!(parse_in_place(&args(&["resume", "--leave-running", "/r"]))
            .unwrap()
            .is_err());
        assert!(parse_in_place(&args(&["resume", "/a", "/b"]))
            .unwrap()
            .is_err());
        assert!(parse_in_place(&args(&["save", "/a"])).is_none());
    }

    #[test]
    fn only_dropped_connections_are_retried() {
        assert!(is_transient(
            "uploading blob ab: Storage error: gRPC ByteStream write failed: status: Unavailable, message: \"tcp connect error\""
        ));
        assert!(is_transient("transport error"));
        assert!(!is_transient(
            "no image named warm/p/latest: status: NotFound, message: \"Action result not found in cache\""
        ));
        assert!(!is_transient("blob ab is not in the CAS"));
    }

    #[test]
    fn flags_and_positional_arguments_are_told_apart() {
        let args: Vec<String> = ["--name", "n", "/a", "--meta", "k=v", "/b"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(flag(&args, "--name").as_deref(), Some("n"));
        assert_eq!(positional(&args), vec!["/a", "/b"]);
        assert_eq!(
            metadata(&args).unwrap().get("k").map(String::as_str),
            Some("v")
        );
    }
}
