//! Checkpoints a running Bazel server with CRIU and brings it back, so a
//! restored output base starts with its analysis already in memory.
//!
//! Both need root (or CAP_CHECKPOINT_RESTORE plus CAP_SYS_ADMIN) and the
//! same absolute paths on both sides. The restored process keeps its PID and
//! the thread IDs of its threads, so all of them must be free where it comes
//! back: `reserve_pids` makes the saved server start above what a fresh
//! runner uses.
//!
//! A dump is good for one resume only: whether the resume works or not, it
//! is removed, so no server comes back over an output base another server
//! has written since.
//!
//! With a scratch directory, CRIU writes and reads its images there and the
//! output base keeps them compressed with zstd: the volume then moves a fifth
//! of the bytes, and it, not the CPU, bounds both ends.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::{cpu, host_files};

/// Where the dump lives inside the output base, so it travels with it.
const DUMP_DIR: &str = "server/criu";
const COMPRESSED: &str = "zst";
const ZSTD_LEVEL: i32 = 3;
const NO_PERF_DATA: &str = "-XX:-UsePerfData";
const PID_FLOOR: u32 = 1 << 20;
const NS_LAST_PID: &str = "/proc/sys/kernel/ns_last_pid";
/// How long `checkpoint_all` waits for a running command to finish.
const COMMAND_WAIT: Duration = Duration::from_secs(15);
/// How long one `criu dump` or `criu restore` may take. A background resume
/// holds the output base lock meanwhile, so a hung CRIU would block every
/// Bazel command on it; the dump also has to fit the pod's grace period.
const CRIU_TIMEOUT: Duration = Duration::from_secs(300);

/// Lines of a CRIU log an error reports.
const LOG_TAIL_LINES: usize = 12;
/// How long `stop_servers` lets a server shut down before killing it.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Bazel's client prefers OFD locks; they conflict with POSIX ones where the
/// kernel has no OFD locks, so the fallback matches it too.
#[cfg(target_os = "linux")]
const SET_LOCK: libc::c_int = libc::F_OFD_SETLK;
#[cfg(not(target_os = "linux"))]
const SET_LOCK: libc::c_int = libc::F_SETLK;

/// Makes the next processes of this PID namespace, Bazel's server among them,
/// take PIDs from `PID_FLOOR` up.
pub fn reserve_pids() -> Result<()> {
    let pid_max: u32 = std::fs::read_to_string("/proc/sys/kernel/pid_max")?
        .trim()
        .parse()?;
    if pid_max <= 2 * PID_FLOOR {
        bail!("kernel.pid_max is {pid_max}; reserving PIDs from {PID_FLOOR} needs more");
    }
    std::fs::write(NS_LAST_PID, (PID_FLOOR - 1).to_string())
        .with_context(|| format!("writing {NS_LAST_PID} needs CAP_SYS_ADMIN"))
}

pub fn dump_dir(output_base: &Path) -> PathBuf {
    output_base.join(DUMP_DIR)
}

/// Holds the output base lock the way Bazel's client takes it for every
/// command, a write lock on its first byte, so no command runs meanwhile.
struct OutputBaseLock {
    _file: File,
}

fn try_lock_output_base(output_base: &Path) -> Result<Option<OutputBaseLock>> {
    let path = output_base.join("lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_len = 1;
    if unsafe { libc::fcntl(file.as_raw_fd(), SET_LOCK, &lock) } == 0 {
        return Ok(Some(OutputBaseLock { _file: file }));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN) => Ok(None),
        _ => Err(error).with_context(|| format!("locking {}", path.display())),
    }
}

fn lock_output_base(output_base: &Path, wait: Duration) -> Result<Option<OutputBaseLock>> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(lock) = try_lock_output_base(output_base)? {
            return Ok(Some(lock));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn server_pid(output_base: &Path) -> Result<u32> {
    let file = output_base.join("server/server.pid.txt");
    let text = std::fs::read_to_string(&file)
        .with_context(|| format!("no Bazel server is running in {}", output_base.display()))?;
    text.trim()
        .parse()
        .with_context(|| format!("{} does not hold a PID", file.display()))
}

/// The JVM maps its hsperfdata file under /tmp, which CRIU cannot bring back
/// once the file is gone, so the server must run without it.
fn runs_without_perf_data(cmdline: &[u8]) -> bool {
    cmdline
        .split(|&b| b == 0)
        .any(|arg| arg == NO_PERF_DATA.as_bytes())
}

/// Field 22 of `/proc/<pid>/stat`, the start time Bazel's client compares
/// with `server.starttime` before it trusts a running server.
fn start_time(stat: &str) -> Option<&str> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().nth(19)
}

/// The PID of the server of `output_base` while it runs. Its start time must
/// match `server.starttime`, as Bazel's client checks, so a process that
/// reused the PID of a dead server is not taken for it.
fn running_server(output_base: &Path) -> Option<u32> {
    let pid = server_pid(output_base).ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let recorded = std::fs::read_to_string(output_base.join("server/server.starttime")).ok()?;
    (start_time(&stat)? == recorded.trim()).then_some(pid)
}

/// The output bases under `output_user_root`, the directories Bazel gave a
/// `server` directory.
fn output_bases(output_user_root: &Path) -> Result<Vec<PathBuf>> {
    let mut bases = Vec::new();
    for entry in std::fs::read_dir(output_user_root)
        .with_context(|| format!("reading {}", output_user_root.display()))?
    {
        let path = entry?.path();
        if path.join("server").is_dir() {
            bases.push(path);
        }
    }
    bases.sort();
    Ok(bases)
}

/// Runs CRIU on the images in `dir`. Its log and other files go to `work`,
/// so `dir` may be read-only, as the images a node shares between pods are.
fn criu(args: &[&str], dir: &Path, work: &Path, log: &str) -> Result<()> {
    let program = std::env::var("CRIU").unwrap_or_else(|_| "criu".to_string());
    run_criu(&program, args, dir, work, log, CRIU_TIMEOUT)
}

/// [`criu`] with `program` and `timeout` given. A run that fails or does not
/// finish in time reports the end of its log: the step it stopped at is
/// the only trace once `work` is removed.
fn run_criu(
    program: &str,
    args: &[&str],
    dir: &Path,
    work: &Path,
    log: &str,
    timeout: Duration,
) -> Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .arg("-D")
        .arg(dir)
        .arg("-W")
        .arg(work)
        .args(["--file-locks", "--ext-unix-sk", "-o", log])
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{program} {} did not finish in {timeout:?}; its log ended with:\n{}",
                args[0],
                log_tail(&work.join(log))
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        bail!(
            "{program} {} failed ({status}):\n{}",
            args[0],
            log_tail(&work.join(log))
        );
    }
    Ok(())
}

/// The last lines of a CRIU log, or an empty string when there is none.
fn log_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let tail: Vec<&str> = text.lines().rev().take(LOG_TAIL_LINES).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn fresh_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Writes every file of `from` into `to` compressed, as `<name>.zst`.
fn compress_images(from: &Path, to: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from)? {
        let path = entry?.path();
        let mut name = path.file_name().context("image without a name")?.to_owned();
        name.push(format!(".{COMPRESSED}"));
        zstd::stream::copy_encode(File::open(&path)?, File::create(to.join(name))?, ZSTD_LEVEL)
            .with_context(|| format!("compressing {}", path.display()))?;
    }
    Ok(())
}

/// Writes every `<name>.zst` of `from` into `to` as `<name>`.
fn decompress_images(from: &Path, to: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != COMPRESSED) {
            continue;
        }
        let name = path.file_stem().context("image without a name")?;
        zstd::stream::copy_decode(File::open(&path)?, File::create(to.join(name))?)
            .with_context(|| format!("decompressing {}", path.display()))?;
    }
    Ok(())
}

fn is_compressed(dump: &Path) -> Result<bool> {
    for entry in std::fs::read_dir(dump)? {
        if entry?
            .path()
            .extension()
            .is_some_and(|ext| ext == COMPRESSED)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where CRIU works on the images of `output_base` under `scratch`, one
/// directory per output base.
fn staging_dir(scratch: &Path, output_base: &Path) -> PathBuf {
    scratch.join(output_base.file_name().unwrap_or(output_base.as_os_str()))
}

/// The thread IDs of `pid` below `floor`, in order: CRIU restores every
/// thread at its ID, so one taken by a process of a later pod fails the
/// restore with EEXIST.
fn threads_below(pid: u32, floor: u32) -> Result<Vec<u32>> {
    let tasks = format!("/proc/{pid}/task");
    let mut low: Vec<u32> = std::fs::read_dir(&tasks)
        .with_context(|| format!("listing the threads of the Bazel server {pid}"))?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|tid| *tid < floor)
        .collect();
    low.sort_unstable();
    Ok(low)
}

/// Dumps the server of `output_base` into its dump directory, through
/// `scratch` when given. The server stops unless `leave_running`, as a
/// producer of generations keeps its own; open TCP connections are recorded
/// and closed on restore.
pub fn checkpoint(output_base: &Path, scratch: Option<&Path>, leave_running: bool) -> Result<()> {
    let pid = running_server(output_base)
        .with_context(|| format!("no Bazel server is running in {}", output_base.display()))?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
        .with_context(|| format!("the Bazel server {pid} is not running"))?;
    if pid < PID_FLOOR {
        bail!("the Bazel server {pid} started below PID {PID_FLOOR} and would collide with a fresh runner's processes; run `ferris-runner reserve-pids` before the first Bazel command");
    }
    let low = threads_below(pid, PID_FLOOR)?;
    if !low.is_empty() {
        let ids: Vec<String> = low.iter().map(u32::to_string).collect();
        bail!(
            "the Bazel server {pid} has {} threads below PID {PID_FLOOR} ({}): they were born before the floor was written and would collide with a fresh runner's processes",
            low.len(),
            ids.join(", ")
        );
    }
    if !runs_without_perf_data(&cmdline) {
        bail!("the Bazel server {pid} was started without --host_jvm_args={NO_PERF_DATA}");
    }
    let host_files = host_files::mapped_outside(pid, output_base.parent().unwrap_or(output_base))?;
    let dir = dump_dir(output_base);
    fresh_dir(&dir)?;
    let images = scratch.map_or_else(|| dir.clone(), |s| staging_dir(s, output_base));
    let dumped = fresh_dir(&images).and_then(|()| {
        let pid = pid.to_string();
        let mut args = vec!["dump", "-t", &pid, "--tcp-established", "--link-remap"];
        if leave_running {
            args.push("--leave-running");
        }
        criu(&args, &images, &images, "dump.log")?;
        if images != dir {
            compress_images(&images, &dir)?;
        }
        cpu::record(&dir)?;
        host_files::record(&dir, &host_files)
    });
    if images != dir {
        let _ = std::fs::remove_dir_all(&images);
    }
    if dumped.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    dumped
}

/// Dumps every Bazel server running under `output_user_root`, each one once
/// the command it may be running ends. A server still busy after
/// `COMMAND_WAIT` keeps running and is left out.
pub fn checkpoint_all(
    output_user_root: &Path,
    scratch: Option<&Path>,
    leave_running: bool,
) -> Result<Vec<(PathBuf, f64)>> {
    let mut failed = 0;
    let mut dumped = Vec::new();
    for output_base in output_bases(output_user_root)? {
        if running_server(&output_base).is_none() {
            continue;
        }
        let started = Instant::now();
        let outcome = lock_output_base(&output_base, COMMAND_WAIT).and_then(|lock| {
            let Some(_lock) = lock else {
                bail!("a command is still running after {COMMAND_WAIT:?}");
            };
            checkpoint(&output_base, scratch, leave_running)
        });
        match outcome {
            Ok(()) => {
                let seconds = started.elapsed().as_secs_f64();
                eprintln!(
                    "dumped the Bazel server of {} in {seconds:.1} s",
                    output_base.display()
                );
                dumped.push((output_base, seconds));
            }
            Err(e) => {
                failed += 1;
                eprintln!(
                    "left the Bazel server of {} out: {e:#}",
                    output_base.display()
                );
            }
        }
    }
    if failed > 0 {
        bail!("{failed} Bazel servers were not dumped");
    }
    Ok(dumped)
}

/// Resumes every Bazel server dumped under `output_user_root`, or only the one
/// of `only`, and reserves the PIDs before each restore and once more at the
/// end, for the servers started afterwards. A dump that does not come back is
/// removed, and its output base starts a new server.
///
/// With `background`, it returns once it holds the lock of every output base
/// with a dump, and a forked child does the rest: a Bazel command meanwhile
/// waits for the lock and then finds its server back, and one on another
/// output base does not wait at all. Until the child reserves the PIDs, new
/// processes take low ones, so a server started then is not dumped later.
/// The fork is safe because `in_place` runs no other thread, and the child
/// leaves the session of whoever started it (sudo, a shell) so it outlives it.
pub fn resume_all(
    output_user_root: &Path,
    scratch: Option<&Path>,
    images: Option<&Path>,
    only: Option<&Path>,
    background: bool,
) -> Result<()> {
    let mut dumped = Vec::new();
    for output_base in output_bases(output_user_root)? {
        if !dump_dir(&output_base).is_dir() || only.is_some_and(|only| output_base != only) {
            continue;
        }
        match try_lock_output_base(&output_base)? {
            Some(lock) => dumped.push((output_base, lock)),
            None => {
                let _ = std::fs::remove_dir_all(dump_dir(&output_base));
                eprintln!(
                    "dropped the dumped Bazel server of {}: a command already holds its lock",
                    output_base.display()
                );
            }
        }
    }
    if background {
        match unsafe { libc::fork() } {
            -1 => return Err(std::io::Error::last_os_error()).context("forking the resume"),
            0 => {
                unsafe { libc::setsid() };
                let outcome = resume_locked(dumped, scratch, images);
                if let Err(e) = &outcome {
                    eprintln!("error: {e:#}");
                }
                std::process::exit(i32::from(outcome.is_err()));
            }
            child => {
                eprintln!("resuming the Bazel servers in the background (PID {child})");
                return Ok(());
            }
        }
    }
    resume_locked(dumped, scratch, images)
}

fn resume_locked(
    dumped: Vec<(PathBuf, OutputBaseLock)>,
    scratch: Option<&Path>,
    images: Option<&Path>,
) -> Result<()> {
    let mut failed = 0;
    for (output_base, _lock) in dumped {
        let started = Instant::now();
        match resume(&output_base, scratch, images) {
            Ok(pid) => eprintln!(
                "resumed the Bazel server of {} as PID {pid} in {:.1} s",
                output_base.display(),
                started.elapsed().as_secs_f64()
            ),
            Err(e) => {
                failed += 1;
                let _ = std::fs::remove_dir_all(dump_dir(&output_base));
                eprintln!(
                    "dropped the dumped Bazel server of {}: {e:#}",
                    output_base.display()
                );
            }
        }
    }
    reserve_pids()?;
    if failed > 0 {
        bail!("{failed} dumped Bazel servers did not come back");
    }
    Ok(())
}

/// Removes the dump of every output base under `output_user_root`, as a
/// producer does once the volume holding them is frozen.
pub fn remove_dumps(output_user_root: &Path) {
    for output_base in output_bases(output_user_root).unwrap_or_default() {
        let _ = std::fs::remove_dir_all(dump_dir(&output_base));
    }
}

/// The names of the environment each running server of `output_user_root`
/// was started with, from `/proc/<pid>/environ`.
pub fn server_environments(output_user_root: &Path) -> Result<Vec<(PathBuf, Vec<String>)>> {
    let mut found = Vec::new();
    for output_base in output_bases(output_user_root)? {
        let Some(pid) = running_server(&output_base) else {
            continue;
        };
        let environ = std::fs::read(format!("/proc/{pid}/environ"))
            .with_context(|| format!("reading the environment of the Bazel server {pid}"))?;
        found.push((output_base, environ_names(&environ)));
    }
    Ok(found)
}

/// The variable names in a `/proc/<pid>/environ` buffer.
fn environ_names(environ: &[u8]) -> Vec<String> {
    environ
        .split(|byte| *byte == 0)
        .filter_map(|entry| entry.split(|byte| *byte == b'=').next())
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

/// Stops every Bazel server of every output user root under `dir`: SIGTERM,
/// then SIGKILL to those still running after `STOP_WAIT`. Only a process
/// whose start time matches `server.starttime` is signalled, so a PID reused
/// since is left alone.
pub fn stop_servers(dir: &Path) {
    let mut running = Vec::new();
    for root in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        for output_base in output_bases(&root.path()).unwrap_or_default() {
            if let Some(pid) = running_server(&output_base) {
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                running.push(output_base);
            }
        }
    }
    let deadline = Instant::now() + STOP_WAIT;
    while running.iter().any(|base| running_server(base).is_some()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    for output_base in &running {
        if let Some(pid) = running_server(output_base) {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// Decompresses the dump of every output base under `output_user_root` into
/// `<images>/<output base>`, once for every pod that resumes from them with
/// `--images`. The dumps stay in place.
pub fn unpack_all(output_user_root: &Path, images: &Path) -> Result<Vec<(PathBuf, f64)>> {
    let mut unpacked = Vec::new();
    for output_base in output_bases(output_user_root)? {
        let dir = dump_dir(&output_base);
        if !dir.is_dir() || !is_compressed(&dir)? {
            continue;
        }
        let started = Instant::now();
        let target = staging_dir(images, &output_base);
        fresh_dir(&target)?;
        decompress_images(&dir, &target)?;
        let seconds = started.elapsed().as_secs_f64();
        eprintln!(
            "unpacked the dumped Bazel server of {} into {} in {seconds:.1} s",
            output_base.display(),
            target.display()
        );
        unpacked.push((output_base, seconds));
    }
    Ok(unpacked)
}

/// Restores the server dumped into `output_base` and removes the dump.
/// The images come from `images` when it holds this output base's, as
/// `unpack` leaves them, or else from the dump, decompressed into `scratch`
/// (or next to the dump) first when they are compressed. Points
/// `server.starttime` at the restored process and returns its PID.
///
/// The PIDs are reserved right before the restore: the thawed JVM starts
/// threads at once (JIT compiler, GC, idle tasks) and they take the next
/// PIDs of this namespace, so without the floor in place a thread born here
/// carries a low TID into the next dump, where it collides with whatever
/// process of a later pod took that ID.
pub fn resume(output_base: &Path, scratch: Option<&Path>, images: Option<&Path>) -> Result<u32> {
    let dir = dump_dir(output_base);
    let dumped = server_pid(output_base)?;
    if Path::new(&format!("/proc/{dumped}")).exists() {
        bail!("PID {dumped} of the dumped Bazel server is taken here; restore it in a fresh PID namespace");
    }
    cpu::check(&dir)?;
    host_files::check(&dir)?;
    let scratch_dir = || {
        scratch.map_or_else(
            || dir.with_extension("unpacked"),
            |s| staging_dir(s, output_base),
        )
    };
    let shared = images
        .map(|root| staging_dir(root, output_base))
        .filter(|shared| shared.is_dir());
    let (from, work) = if let Some(shared) = shared {
        let work = scratch_dir();
        fresh_dir(&work)?;
        (shared, work)
    } else if is_compressed(&dir)? {
        let unpacked = scratch_dir();
        fresh_dir(&unpacked)?;
        decompress_images(&dir, &unpacked)?;
        (unpacked.clone(), unpacked)
    } else {
        (dir.clone(), dir.clone())
    };
    reserve_pids()?;
    let restored = criu(
        &["restore", "--tcp-close", "--restore-detached"],
        &from,
        &work,
        "restore.log",
    );
    if work != dir {
        let _ = std::fs::remove_dir_all(&work);
    }
    restored?;
    let pid = server_pid(output_base)?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .with_context(|| format!("the restored Bazel server {pid} is not running"))?;
    let started = start_time(&stat).context("unreadable /proc stat of the Bazel server")?;
    std::fs::write(output_base.join("server/server.starttime"), started)?;
    std::fs::remove_dir_all(&dir)?;
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_criu_that_does_not_finish_reports_where_its_log_stopped() {
        let work = tempfile::TempDir::new().unwrap();
        let program = work.path().join("criu");
        std::fs::write(
            &program,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case $1 in -o) log=$2 ;; -W) work=$2 ;; esac; shift; done\nprintf 'Dumping pid 7\\nLocking TCP connections\\n' > \"$work/$log\"\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        let error = run_criu(
            program.to_str().unwrap(),
            &["dump"],
            work.path(),
            work.path(),
            "dump.log",
            Duration::from_millis(500),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("did not finish"), "{error}");
        assert!(error.contains("Locking TCP connections"), "{error}");
    }

    #[test]
    fn only_a_process_with_the_recorded_start_time_is_the_server() {
        let root = tempfile::TempDir::new().unwrap();
        let output_base = root.path().join("ob");
        let server = output_base.join("server");
        std::fs::create_dir_all(&server).unwrap();
        std::fs::create_dir_all(root.path().join("install")).unwrap();
        let pid = std::process::id();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        std::fs::write(server.join("server.pid.txt"), pid.to_string()).unwrap();
        std::fs::write(server.join("server.starttime"), start_time(&stat).unwrap()).unwrap();

        assert_eq!(
            output_bases(root.path()).unwrap(),
            vec![output_base.clone()]
        );
        assert_eq!(running_server(&output_base), Some(pid));
        std::fs::write(server.join("server.starttime"), "1").unwrap();
        assert_eq!(running_server(&output_base), None);
    }

    /// The lock is released when its last descriptor closes. Another test of
    /// this binary spawning a child in between (the CRIU timeout one does)
    /// copies the descriptors into it until its exec closes them, so the
    /// release is waited for the way [`lock_output_base`] waits for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_output_base_lock_is_exclusive_like_the_clients() {
        let output_base = tempfile::TempDir::new().unwrap();
        let held = try_lock_output_base(output_base.path()).unwrap();
        assert!(held.is_some());
        assert!(try_lock_output_base(output_base.path()).unwrap().is_none());
        drop(held);
        assert!(lock_output_base(output_base.path(), Duration::from_secs(5))
            .unwrap()
            .is_some());
    }

    #[test]
    fn compressed_images_come_back_byte_for_byte() {
        let root = tempfile::TempDir::new().unwrap();
        let (images, dump, back) = (
            root.path().join("images"),
            root.path().join("dump"),
            root.path().join("back"),
        );
        for dir in [&images, &dump, &back] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let pages: Vec<u8> = (0..(5 << 20)).map(|i| (i % 7) as u8).collect();
        std::fs::write(images.join("pages-1.img"), &pages).unwrap();
        std::fs::write(images.join("core-42.img"), b"core").unwrap();
        assert!(!is_compressed(&images).unwrap());

        compress_images(&images, &dump).unwrap();
        assert!(is_compressed(&dump).unwrap());
        assert!(
            std::fs::metadata(dump.join("pages-1.img.zst"))
                .unwrap()
                .len()
                < pages.len() as u64 / 10
        );

        decompress_images(&dump, &back).unwrap();
        assert_eq!(std::fs::read(back.join("pages-1.img")).unwrap(), pages);
        assert_eq!(std::fs::read(back.join("core-42.img")).unwrap(), b"core");
        assert_eq!(std::fs::read_dir(&back).unwrap().count(), 2);
    }

    #[test]
    fn the_start_time_is_read_past_a_command_name_with_spaces() {
        let stat =
            "4242 (java (bazel) x) S 1 4242 4242 0 -1 4194560 1 0 0 0 7 3 0 0 20 0 80 0 987654 1 2";
        assert_eq!(start_time(stat), Some("987654"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_threads_below_the_floor_are_listed_in_order() {
        let pid = std::process::id();
        let all = threads_below(pid, u32::MAX).unwrap();
        assert!(all.contains(&pid));
        assert!(all.windows(2).all(|w| w[0] < w[1]));
        assert!(threads_below(pid, 1).unwrap().is_empty());
    }

    #[test]
    fn the_environment_names_are_read_up_to_each_equals_sign() {
        assert_eq!(
            environ_names(b"PATH=/bin\0FERRIS_GIT_TOKEN=a=b\0\0=odd\0EMPTY=\0"),
            ["PATH", "FERRIS_GIT_TOKEN", "EMPTY"]
        );
    }

    #[test]
    fn a_server_with_perf_data_cannot_be_checkpointed() {
        assert!(runs_without_perf_data(
            b"java\0-Xss4m\0-XX:-UsePerfData\0-jar\0"
        ));
        assert!(!runs_without_perf_data(b"java\0-XX:-UsePerfDataX\0-jar\0"));
    }
}
