//! `ferris-runner job-warm <type>`: before a job in an ephemeral pod, a warm
//! generation becomes the pod's Bazel cache through an overlay, and the
//! server of the job's type comes back from it.
//!
//! The generation is the block image a producer Job published for the
//! profile that serves this job (`GET /api/warm-images` for `JOB_NAME`).
//! That image is pulled and its server dumps decompressed once per node into
//! `FERRIS_CENTRAL_DIR`, by the leader's prefetch or the node's first job
//! that needs it; every job pod there mounts it and resumes from those files
//! read-only. The type `cache` only mounts the generation, for jobs with no
//! warm server of their own.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rbe_core::warm_protocol::WarmImage;

use crate::{bazel_server, image, volume};

/// The type whose job pods only take the generation's files.
const CACHE_ONLY: &str = "cache";
/// The type `prefetch` takes images as: with their dumps decompressed.
const PREFETCH: &str = "prefetch";
/// Held by the one pull or unpacking a node does at a time; always taken
/// after the profile's own lock.
const PULL_LOCK: &str = ".pull.lock";
/// An image takes 14-24 GB and its dumps a few more; the kubelet starts
/// evicting pods with 10 % of a CI node's 300 GB left.
const DEFAULT_MIN_FREE: u64 = 80 << 30;
/// `xino=off` hands the lower layer's inode numbers to Bazel unchanged, so a
/// restored server does not reload its packages.
const OVERLAY_OPTIONS: &str = "xino=off,index=off";

/// Where things are, from the environment the runner gives the job pod.
#[derive(Clone)]
struct Settings {
    cache: PathBuf,
    scratch: PathBuf,
    metrics: PathBuf,
    central: PathBuf,
    /// Free space a pull leaves room for on the central directory's file
    /// system, by removing other profiles' images no pod has mounted.
    min_free: u64,
    api: Option<String>,
    token: String,
    job: String,
    repo: String,
}

impl Settings {
    fn from_env() -> Self {
        let path = |name: &str, default: &str| {
            PathBuf::from(rbe_core::env::var(name).unwrap_or_else(|_| default.to_string()))
        };
        let text = |name: &str| rbe_core::env::var(name).unwrap_or_default();
        let lookup = rbe_core::env::non_empty;
        Self {
            cache: path("FERRIS_CACHE", "/home/podman/.cache"),
            scratch: path("FERRIS_SCRATCH", "/scratch"),
            metrics: path("FERRIS_METRICS_DIR", "/var/lib/ferris-metrics"),
            central: path("FERRIS_CENTRAL_DIR", "/var/lib/ferris-central"),
            min_free: rbe_core::env::var("FERRIS_CENTRAL_MIN_FREE")
                .ok()
                .and_then(|size| volume::parse_size(&size).ok())
                .unwrap_or(DEFAULT_MIN_FREE),
            api: rbe_core::env::non_empty("FERRIS_API_URL"),
            token: text("FERRIS_CI_TOKEN"),
            job: renamed(lookup, "JOB_NAME", "CI_JOB_NAME"),
            repo: renamed(lookup, "REPO_URL", "CI_PROJECT_URL"),
        }
    }
}

/// `name`, or else `alias`, the GitLab variable it replaces, which is still
/// read for one release and says so on stderr.
fn renamed(var: impl Fn(&str) -> Option<String>, name: &str, alias: &str) -> String {
    var(name)
        .or_else(|| {
            let value = var(alias)?;
            eprintln!("ferris: {alias} is read as {name}; set {name}, {alias} stops being read in the next release");
            Some(value)
        })
        .unwrap_or_default()
}

/// No published image serves a job: not a failure of the node, whose pods of
/// that job start cold.
#[derive(Debug)]
struct NoImage(String);

impl std::fmt::Display for NoImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no warm image serves {} or its repository", self.0)
    }
}

impl std::error::Error for NoImage {}

/// A generation as a job pod uses it.
struct Generation {
    id: String,
    lower: PathBuf,
    images: PathBuf,
    output_user_root: PathBuf,
    only: PathBuf,
    /// Whether to resume the job type's server from it: not for the type
    /// `cache`, nor from an image no profile of the job made.
    resume: bool,
}

/// `ferris-runner prefetch <job>...`: takes onto the node, for each CI job, the
/// image `job-warm` would pull for it with its dumps decompressed, so the
/// job's pods there find both in place. A job no image serves yet is left
/// out rather than failing the node: the leader keeps a node tainted until a
/// prefetch succeeds there, and one missing image held every new node empty
/// for the whole taint grace while jobs queued.
pub fn prefetch(jobs: &[String]) -> Result<()> {
    let settings = Settings::from_env();
    let mut failed = Vec::new();
    for (i, job) in jobs.iter().enumerate() {
        let started = Instant::now();
        let settings = Settings {
            job: job.clone(),
            scratch: settings.scratch.join(format!("prefetch-{i}")),
            ..settings.clone()
        };
        let taken = central_generation(&settings, PREFETCH)
            .and_then(|generation| volume::unmount(&generation.lower).map(|()| generation.id));
        match taken {
            Ok(id) => eprintln!(
                "ferris: {job} has {id} on the node, in {:.1} s",
                started.elapsed().as_secs_f64()
            ),
            Err(e) if e.downcast_ref::<NoImage>().is_some() => {
                eprintln!("ferris: {e}; its pods on this node start cold");
            }
            Err(e) => {
                eprintln!("ferris: prefetching the image of {job} failed: {e:#}");
                failed.push(job.as_str());
            }
        }
    }
    if !failed.is_empty() {
        bail!("no image on the node for {}", failed.join(", "));
    }
    Ok(())
}

pub fn run(job_type: &str) -> Result<()> {
    let settings = Settings::from_env();
    let started = Instant::now();
    let outcome = warm(&settings, job_type);
    if let Err(e) = count_warmup(&settings.metrics, job_type, outcome.is_ok(), started) {
        eprintln!("ferris: could not count the warm-up: {e:#}");
    }
    outcome
}

fn warm(settings: &Settings, job_type: &str) -> Result<()> {
    let generation = central_generation(settings, job_type)?;
    let scratch = &settings.scratch;
    let upper = scratch.join("upper");
    let work = scratch.join("work");
    for dir in [&upper, &work, &scratch.join("criu"), &settings.cache] {
        std::fs::create_dir_all(dir)?;
    }
    let lower_meta = std::fs::metadata(&generation.lower)?;
    std::os::unix::fs::chown(&upper, Some(lower_meta.uid()), Some(lower_meta.gid()))?;
    std::fs::set_permissions(&upper, std::fs::Permissions::from_mode(lower_meta.mode()))?;
    volume::mount(
        Path::new("overlay"),
        &settings.cache,
        "overlay",
        0,
        &format!(
            "lowerdir={},upperdir={},workdir={},{OVERLAY_OPTIONS}",
            generation.lower.display(),
            upper.display(),
            work.display()
        ),
    )?;
    if generation.resume {
        bazel_server::resume_all(
            &generation.output_user_root,
            Some(&scratch.join("criu")),
            Some(&generation.images),
            Some(&generation.only),
            false,
        )?;
    }
    std::fs::write(scratch.join("generation"), format!("{}\n", generation.id))?;
    Ok(())
}

/// The published image of the profile that served most of this job's
/// builds, pulled once per node and mounted read-only here. When no profile
/// serves the job, the repository's newest image gives it the checkout and
/// the external repos without a server.
fn central_generation(settings: &Settings, job_type: &str) -> Result<Generation> {
    let api = settings
        .api
        .as_deref()
        .context("no generation on the node and no FERRIS_API_URL")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let found = match runtime.block_on(find_image(settings, api, false))? {
        Some(found) => found,
        None => runtime
            .block_on(find_image(settings, api, true))?
            .ok_or_else(|| NoImage(settings.job.clone()))?,
    };
    if found.fallback {
        eprintln!(
            "ferris: no profile serves {}; taking the files of {}",
            settings.job, found.published.image
        );
    }
    let resume = job_type != CACHE_ONLY && !found.fallback;
    let profile = found.profile.id.clone();
    let image_name = found.published.image.clone();
    let stem = image_name.replace('/', "_");
    let file = settings.central.join(format!("{stem}.img"));
    let meta_file = file.with_extension("img.json");
    let images = settings.central.join(format!("{stem}.images"));
    let mounted = settings.scratch.join("gen");
    std::fs::create_dir_all(&settings.central)?;
    std::fs::create_dir_all(&mounted)?;
    let lock = lock(&settings.central.join(format!("{profile}.lock")))?;
    if !meta_file.exists() {
        one_pull_at_a_time(&settings.central, || {
            make_room(&settings.central, &profile, settings.min_free)?;
            let base = newest_image(&settings.central, &profile, &file)?;
            let metadata =
                runtime.block_on(image::pull_named(&image_name, &file, api, base.as_deref()))?;
            let partial = meta_file.with_extension("partial");
            std::fs::write(&partial, serde_json::to_vec(&metadata)?)?;
            Ok(std::fs::rename(&partial, &meta_file)?)
        })?;
    }
    drop(runtime);
    collect_images(&settings.central, &profile, &file)?;
    volume::mount_image(&file, &mounted)?;

    let metadata: BTreeMap<String, String> = serde_json::from_slice(&std::fs::read(&meta_file)?)?;
    let field = |key: &str| {
        metadata
            .get(key)
            .cloned()
            .with_context(|| format!("image {image_name} has no {key}"))
    };
    if Path::new(&field("cache")?) != settings.cache {
        bail!("{image_name} was warmed for another cache directory");
    }
    let output_user_root = PathBuf::from(field("output_user_root")?);
    std::fs::write(
        settings.scratch.join("workspace"),
        format!("{}\n", field("workspace")?),
    )?;
    if resume {
        let in_image = output_user_root
            .strip_prefix(&settings.cache)
            .with_context(|| format!("{image_name}'s output user root is outside its cache"))?;
        unpack_once(&settings.central, &mounted.join(in_image), &images)?;
    }
    drop(lock);
    Ok(Generation {
        id: format!("{}-{}", field("profile")?, field("generation")?),
        lower: mounted,
        images,
        only: PathBuf::from(field("output_base")?),
        output_user_root,
        resume,
    })
}

/// Decompresses the server dumps under `output_user_root` into `images`
/// unless an earlier pod of the node already did, so pods share one copy
/// instead of each writing gigabytes into its own scratch. Called under the
/// profile's lock; a directory there is complete, as it is renamed into
/// place only after the last dump.
fn unpack_once(central: &Path, output_user_root: &Path, images: &Path) -> Result<()> {
    if images.is_dir() {
        return Ok(());
    }
    one_pull_at_a_time(central, || {
        let partial = images.with_extension("partial");
        if partial.exists() {
            std::fs::remove_dir_all(&partial)?;
        }
        std::fs::create_dir_all(&partial)?;
        bazel_server::unpack_all(output_user_root, &partial)?;
        std::fs::rename(&partial, images)
            .with_context(|| format!("moving the unpacked dumps to {}", images.display()))
    })
}

/// Runs `work`, which fills the node's disk, while no other pod or prefetch of
/// the node does: five images at once share its throughput, so none is ready
/// before the last, and each would make room for itself with the others'
/// space. A job whose image is already there never comes here.
fn one_pull_at_a_time<T>(central: &Path, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let _pull = lock(&central.join(PULL_LOCK))?;
    work()
}

/// `GET /api/warm-images` for this job; with `fallback`, the repository's
/// newest image when no profile serves it. `None` on `404`.
async fn find_image(settings: &Settings, api: &str, fallback: bool) -> Result<Option<WarmImage>> {
    let client = rbe_tls_roots::http_client_builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let mut query = vec![
        ("job", settings.job.as_str()),
        ("repo", settings.repo.as_str()),
    ];
    if fallback {
        query.push(("fallback", "true"));
    }
    let response = client
        .get(format!("{}/api/warm-images", api.trim_end_matches('/')))
        .bearer_auth(&settings.token)
        .query(&query)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    Ok(Some(serde_json::from_slice(&response.bytes().await?)?))
}

/// The newest other image of `profile` on the node that has its manifest, to
/// pull the next one from.
fn newest_image(central: &Path, profile: &str, other: &Path) -> Result<Option<PathBuf>> {
    let prefix = format!("warm_{profile}_");
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(central)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !name.starts_with(&prefix)
            || !name.ends_with(".img")
            || path == other
            || !image::manifest_path(&path).exists()
        {
            continue;
        }
        let modified = std::fs::metadata(&path)?.modified()?;
        if newest.as_ref().is_none_or(|(at, _)| modified > *at) {
            newest = Some((modified, path));
        }
    }
    Ok(newest.map(|(_, path)| path))
}

/// Removes the older images of `profile` that no job pod has mounted, with
/// their decompressed dumps, so the node keeps one image per profile once
/// its pods move on.
fn collect_images(central: &Path, profile: &str, keep: &Path) -> Result<()> {
    let prefix = format!("warm_{profile}_");
    for entry in std::fs::read_dir(central)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !name.starts_with(&prefix) || !name.ends_with(".img") || path == keep {
            continue;
        }
        if volume::image_in_use(&path)? {
            continue;
        }
        remove_image(&path)?;
    }
    Ok(())
}

/// Removes an image with its metadata, manifest and decompressed dumps.
fn remove_image(path: &Path) -> Result<()> {
    std::fs::remove_file(path)?;
    let _ = std::fs::remove_file(path.with_extension("img.json"));
    let _ = std::fs::remove_file(image::manifest_path(path));
    for dir in [
        path.with_extension("images"),
        path.with_extension("partial"),
    ] {
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
    }
    Ok(())
}

/// Bytes free for an unprivileged writer on the file system of `path`.
fn free_bytes(path: &Path) -> Result<u64> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("statvfs {}", path.display()));
    }
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Removes the images of profiles other than `profile` that no pod has
/// mounted, least recently pulled first, until `min_free` bytes are free.
/// Each profile's job pods only collect that profile's older images, so a
/// node that took images of many profiles kept them all until its disk
/// filled up. Called under `profile`'s lock; an image of another profile
/// that is being pulled is a `.partial`, never removed here.
fn make_room(central: &Path, profile: &str, min_free: u64) -> Result<()> {
    if free_bytes(central)? >= min_free {
        return Ok(());
    }
    let own = format!("warm_{profile}_");
    let mut others = Vec::new();
    for entry in std::fs::read_dir(central)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.starts_with("warm_") && name.ends_with(".img") && !name.starts_with(&own) {
            others.push((std::fs::metadata(&path)?.modified()?, path));
        }
    }
    others.sort();
    for (_, path) in others {
        if free_bytes(central)? >= min_free {
            break;
        }
        if volume::image_in_use(&path)? {
            continue;
        }
        eprintln!("ferris: removing {} to make room", path.display());
        remove_image(&path)?;
    }
    Ok(())
}

/// An exclusive `flock` on `path`, held until the file is dropped.
fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("locking {}", path.display()));
    }
    Ok(file)
}

/// Adds this warm-up to the counters every job pod of the node shares in
/// node-exporter's textfile directory: read, add and replace under a lock.
fn count_warmup(metrics: &Path, job_type: &str, ok: bool, started: Instant) -> Result<()> {
    std::fs::create_dir_all(metrics)?;
    let _lock = lock(&metrics.join(".ferris_jobs.lock"))?;
    let path = metrics.join("ferris_jobs.prom");
    let mut counters = parse_counters(&std::fs::read_to_string(&path).unwrap_or_default());
    let result = if ok { "ok" } else { "failed" };
    let labels = format!("{{type=\"{job_type}\",result=\"{result}\"}}");
    *counters
        .entry(format!("ferris_job_warmups_total{labels}"))
        .or_default() += 1.0;
    *counters
        .entry(format!("ferris_job_warmup_seconds_total{labels}"))
        .or_default() += started.elapsed().as_secs_f64();
    let partial = metrics.join("ferris_jobs.prom.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o644)
        .open(&partial)?;
    file.write_all(render_counters(&counters).as_bytes())?;
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&partial, &path)?;
    Ok(())
}

fn parse_counters(text: &str) -> BTreeMap<String, f64> {
    let mut counters = BTreeMap::new();
    for line in text.lines() {
        if let Some((name, value)) = line.rsplit_once(' ') {
            if let Ok(value) = value.parse::<f64>() {
                *counters.entry(name.to_string()).or_default() += value;
            }
        }
    }
    counters
}

fn render_counters(counters: &BTreeMap<String, f64>) -> String {
    counters
        .iter()
        .map(|(name, value)| format!("{name} {value:.3}\n"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_neutral_names_win_and_the_gitlab_ones_still_name_the_same_profile() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        let gitlab = lookup(&[("CI_JOB_NAME", "quality:build")]);
        let neutral = lookup(&[("JOB_NAME", "quality:build")]);
        assert_eq!(
            renamed(gitlab, "JOB_NAME", "CI_JOB_NAME"),
            renamed(neutral, "JOB_NAME", "CI_JOB_NAME")
        );
        let both = lookup(&[("JOB_NAME", "build"), ("CI_JOB_NAME", "quality:build")]);
        assert_eq!(renamed(both, "JOB_NAME", "CI_JOB_NAME"), "build");
        assert_eq!(renamed(lookup(&[]), "REPO_URL", "CI_PROJECT_URL"), "");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn a_node_fills_its_disk_with_one_image_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let (at_once, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    one_pull_at_a_time(dir.path(), || {
                        most.fetch_max(
                            at_once.fetch_add(1, Ordering::SeqCst) + 1,
                            Ordering::SeqCst,
                        );
                        std::thread::sleep(Duration::from_millis(30));
                        at_once.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(most.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_pull_that_fails_or_a_pod_that_dies_lets_the_next_one_in() {
        let dir = tempfile::tempdir().unwrap();
        one_pull_at_a_time(dir.path(), || -> Result<()> { bail!("no space") }).unwrap_err();
        let died = lock(&dir.path().join(PULL_LOCK)).unwrap();
        drop(died);
        one_pull_at_a_time(dir.path(), || Ok(())).unwrap();
    }

    #[test]
    fn dumps_already_unpacked_wait_for_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("warm_build_1.images");
        std::fs::create_dir(&images).unwrap();
        let _another_pull = lock(&dir.path().join(PULL_LOCK)).unwrap();
        let (done, waited) = std::sync::mpsc::channel();
        let (central, images) = (dir.path().to_path_buf(), images.clone());
        std::thread::spawn(move || {
            unpack_once(&central, Path::new("/nowhere"), &images).unwrap();
            done.send(()).unwrap();
        });
        waited.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn counters_add_up_across_pods() {
        let mut counters = parse_counters(
            "ferris_job_warmups_total{type=\"build\",result=\"ok\"} 3.000\n\
             ferris_job_warmup_seconds_total{type=\"build\",result=\"ok\"} 7.250\n",
        );
        *counters
            .entry("ferris_job_warmups_total{type=\"build\",result=\"ok\"}".to_string())
            .or_default() += 1.0;
        *counters
            .entry("ferris_job_warmups_total{type=\"lint\",result=\"failed\"}".to_string())
            .or_default() += 1.0;
        assert_eq!(
            render_counters(&counters),
            "ferris_job_warmup_seconds_total{type=\"build\",result=\"ok\"} 7.250\n\
             ferris_job_warmups_total{type=\"build\",result=\"ok\"} 4.000\n\
             ferris_job_warmups_total{type=\"lint\",result=\"failed\"} 1.000\n"
        );
    }

    #[test]
    fn older_images_of_the_profile_go_unless_kept() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "warm_build_1.img",
            "warm_build_1.img.json",
            "warm_build_2.img",
            "warm_lint_1.img",
            "build.lock",
        ] {
            File::create(dir.path().join(name)).unwrap();
        }
        for name in [
            "warm_build_1.images/build",
            "warm_build_1.partial",
            "warm_build_2.images",
        ] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        collect_images(dir.path(), "build", &dir.path().join("warm_build_2.img")).unwrap();
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "build.lock",
                "warm_build_2.images",
                "warm_build_2.img",
                "warm_lint_1.img"
            ]
        );
    }

    #[test]
    fn making_room_removes_other_profiles_images_only_while_space_is_short() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            "warm_lint_1.img",
            "warm_lint_1.img.json",
            "warm_lint_1.img.manifest",
            "warm_test_1.img",
            "warm_build_1.img",
            "warm_test_2.partial",
        ];
        for name in names {
            File::create(dir.path().join(name)).unwrap();
        }
        std::fs::create_dir_all(dir.path().join("warm_lint_1.images/lint")).unwrap();
        let left = || {
            let mut left: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            left
        };

        make_room(dir.path(), "build", 0).unwrap();
        assert_eq!(left().len(), names.len() + 1, "{:?}", left());

        make_room(dir.path(), "build", u64::MAX).unwrap();
        assert_eq!(left(), ["warm_build_1.img", "warm_test_2.partial"]);
    }
}
