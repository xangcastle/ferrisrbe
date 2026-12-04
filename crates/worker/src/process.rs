//! Runs the command of one action as a child process.
//!
//! The child gets exactly the environment and working directory it is
//! given, runs in its own process group, and is bounded by a timeout and a
//! cancellation signal. Whatever ends it, the whole group is killed
//! afterwards, so a background child can neither outlive the action nor
//! hold its stdout open. With [`ProcessSpec::isolate_network`] it runs in
//! network namespace of its own, with loopback only. With
//! [`ProcessSpec::sandbox`] it runs under bubblewrap and sees only the system
//! directories and its own execution directory. Its stdout and stderr go to
//! files, of which at most [`ProcessSpec::capture_limit`] bytes each are
//! kept: memory stays flat whatever the action prints.

use std::ffi::OsString;
use std::future::Future;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tracing::warn;

/// `PATH` of a command whose environment does not set one.
pub const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// What to run and under which conditions.
#[derive(Debug, Clone)]
pub struct ProcessSpec {
    pub program: String,
    pub args: Vec<String>,
    /// The complete environment; nothing is inherited from the worker.
    pub env: Vec<(String, String)>,
    pub working_dir: PathBuf,
    pub timeout: Duration,
    /// Run without network: only a loopback interface is visible.
    pub isolate_network: bool,
    /// Run under bubblewrap instead of directly in the worker's namespaces.
    pub sandbox: Option<Sandbox>,
    /// Where stdout and stderr are written; created or replaced.
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    /// Bytes of each stream kept; the rest is read and dropped, so the
    /// process never blocks on a full pipe, and a notice closes the file.
    pub capture_limit: u64,
    /// An open `cgroup.procs` of the cgroup the process runs in, which the
    /// child writes to before `exec`; the worker's cgroup when `None`.
    pub cgroup_procs: Option<RawFd>,
}

/// Paths an action sees read-only when they exist on the worker; a symlink is
/// reproduced as the same symlink, so merged-`/usr` layouts keep working.
const SYSTEM_PATHS: [&str; 10] = [
    "/usr", "/etc", "/opt", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/sys",
];

/// A bubblewrap sandbox for one action: user, mount, IPC, UTS and cgroup
/// namespaces of its own, no capabilities, the [`SYSTEM_PATHS`] read-only,
/// `writable` read-write at its own path and `tmp` as `/tmp`. The rest of the
/// worker's filesystem (other executions, the blob cache, mounted secrets) is
/// not there. With [`ProcessSpec::isolate_network`] it also gets a network
/// namespace with loopback only.
///
/// `/proc` is the worker's, bound read-only: a container runtime masks parts
/// of it, and the kernel refuses a fresh procfs to a user namespace while
/// those masks exist. That is also why the PID namespace is shared: in a PID
/// namespace of its own, `/proc/<getpid()>` would name another process. The
/// action still cannot read other processes' `environ`, `mem` or `root`: they
/// live in another user namespace, where it has no capabilities. Signals do
/// not stop at a user namespace, though: with a [`Sandbox::user`] of its own,
/// the action can signal neither the worker nor the other actions.
#[derive(Debug, Clone)]
pub struct Sandbox {
    pub bwrap: PathBuf,
    pub writable: PathBuf,
    pub tmp: PathBuf,
    /// The uid and gid bubblewrap runs as, which the worker can only set as
    /// root; the action still sees itself as root. The worker's when `None`.
    pub user: Option<u32>,
}

impl Sandbox {
    /// The bubblewrap options that precede the command.
    fn arguments(&self, isolate_network: bool, working_dir: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--unshare-user",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--cap-drop",
            "ALL",
            "--die-with-parent",
        ]
        .map(OsString::from)
        .into();
        if isolate_network {
            args.push("--unshare-net".into());
        }
        if self.user.is_some() {
            args.extend(["--uid", "0", "--gid", "0"].map(OsString::from));
        }
        for path in SYSTEM_PATHS {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_symlink() => {
                    if let Ok(target) = std::fs::read_link(path) {
                        args.extend(["--symlink".into(), target.into(), path.into()]);
                    }
                }
                Ok(_) => args.extend(["--ro-bind".into(), path.into(), path.into()]),
                Err(_) => {}
            }
        }
        args.extend(["--ro-bind", "/proc", "/proc", "--dev", "/dev", "--bind"].map(OsString::from));
        args.extend([self.tmp.clone().into(), "/tmp".into(), "--bind".into()]);
        args.extend([self.writable.clone().into(), self.writable.clone().into()]);
        args.extend(["--chdir".into(), working_dir.into(), "--".into()]);
        args
    }
}

/// One output stream of the process, as kept on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub path: PathBuf,
    /// Bytes in the file, the truncation notice included.
    pub size: u64,
    /// Bytes the process wrote; more than were kept when it was truncated.
    pub written: u64,
}

impl Captured {
    pub fn truncated(&self) -> bool {
        self.written > self.size
    }

    /// The kept bytes; none when the file could not be created.
    pub async fn read(&self) -> std::io::Result<Vec<u8>> {
        match tokio::fs::read(&self.path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            read => read,
        }
    }
}

/// How the process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    Exited(i32),
    Signaled(i32),
    TimedOut,
    Cancelled,
}

/// The end of a process and everything it wrote.
#[derive(Debug)]
pub struct ProcessOutcome {
    pub termination: Termination,
    pub stdout: Captured,
    pub stderr: Captured,
    pub duration: Duration,
}

impl ProcessOutcome {
    /// The exit code reported to the client: the process's own, `128 + n`
    /// for signal `n` (the shell convention Bazel also uses), and `-1` when
    /// the worker ended it.
    pub fn exit_code(&self) -> i32 {
        match self.termination {
            Termination::Exited(code) => code,
            Termination::Signaled(signal) => 128 + signal,
            Termination::TimedOut | Termination::Cancelled => -1,
        }
    }
}

/// How long the output pipes may stay open once the process group is gone:
/// a descendant that left the group (`setsid`, job control) and inherited
/// stdout or stderr keeps them open after the group is killed, and waiting
/// for their end would hold the worker slot for as long as it lives.
const STDIO_DRAIN: Duration = Duration::from_secs(5);

/// Runs `spec` until it exits, its timeout expires, or `cancel` resolves.
///
/// # Errors
///
/// When the process cannot be spawned (missing program, bad working
/// directory, network isolation unavailable) or waiting on it fails. Under a
/// sandbox, bubblewrap is what is spawned: a sandbox it cannot set up, or a
/// program missing inside it, is an exit code of 1 with bubblewrap's reason
/// on stderr.
pub async fn run(
    spec: ProcessSpec,
    cancel: impl Future<Output = ()>,
) -> std::io::Result<ProcessOutcome> {
    let started = Instant::now();
    let mut command = match &spec.sandbox {
        Some(sandbox) => {
            let mut command = Command::new(&sandbox.bwrap);
            command
                .args(sandbox.arguments(spec.isolate_network, &spec.working_dir))
                .arg(&spec.program);
            if let Some(user) = sandbox.user {
                command.uid(user).gid(user);
            }
            command
        }
        None => Command::new(&spec.program),
    };
    command
        .args(&spec.args)
        .env_clear()
        .envs(spec.env.iter().map(|(name, value)| (name, value)))
        .current_dir(&spec.working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(procs) = spec.cgroup_procs {
        join_cgroup(&mut command, procs);
    }
    if spec.isolate_network && spec.sandbox.is_none() {
        isolate_network(&mut command)?;
    }
    let mut child = {
        let _starting = crate::fork_lock::starting();
        command.spawn()?
    };
    let group = child.id().and_then(|id| i32::try_from(id).ok());
    let stdout = tokio::spawn(capture(
        child.stdout.take(),
        spec.stdout_path.clone(),
        spec.capture_limit,
    ));
    let stderr = tokio::spawn(capture(
        child.stderr.take(),
        spec.stderr_path.clone(),
        spec.capture_limit,
    ));

    tokio::pin!(cancel);
    let termination = tokio::select! {
        status = child.wait() => termination_of(status?),
        _ = tokio::time::sleep(spec.timeout) => Termination::TimedOut,
        _ = &mut cancel => Termination::Cancelled,
    };
    kill_group(group);
    let _ = child.wait().await;

    let drained_by = tokio::time::Instant::now() + STDIO_DRAIN;
    Ok(ProcessOutcome {
        termination,
        stdout: collect(stdout, &spec.stdout_path, drained_by).await,
        stderr: collect(stderr, &spec.stderr_path, drained_by).await,
        duration: started.elapsed(),
    })
}

/// What a capture task kept, waiting for it until `deadline`. A pipe still
/// open by then belongs to a descendant that escaped the process group: the
/// task is aborted and the stream is what reached the file so far.
async fn collect(
    task: tokio::task::JoinHandle<Captured>,
    path: &Path,
    deadline: tokio::time::Instant,
) -> Captured {
    let abort = task.abort_handle();
    let kept = |size: u64| Captured {
        path: path.to_path_buf(),
        size,
        written: size,
    };
    match tokio::time::timeout_at(deadline, task).await {
        Ok(Ok(captured)) => captured,
        Ok(Err(_)) => kept(0),
        Err(_) => {
            abort.abort();
            warn!(
                "{} stayed open {:?} after the action ended: a process it started left its group and kept it",
                path.display(),
                STDIO_DRAIN
            );
            kept(tokio::fs::metadata(path).await.map_or(0, |m| m.len()))
        }
    }
}

/// Starts the child in user and network namespaces of its own, with the
/// loopback interface up so it can still serve and connect on localhost.
///
/// A pod without `CAP_SYS_ADMIN` cannot unshare a network namespace alone,
/// but can inside a new user namespace. That namespace maps the worker's
/// uid and gid to themselves, so files keep their owner and permissions.
/// Between fork and exec the hook only makes system calls on buffers
/// allocated before the fork, which is what `pre_exec` requires.
#[cfg(target_os = "linux")]
fn isolate_network(command: &mut Command) -> std::io::Result<()> {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let uid_map = format!("{uid} {uid} 1");
    let gid_map = format!("{gid} {gid} 1");
    unsafe {
        command.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            write_proc_file(c"/proc/self/setgroups", b"deny")?;
            write_proc_file(c"/proc/self/uid_map", uid_map.as_bytes())?;
            write_proc_file(c"/proc/self/gid_map", gid_map.as_bytes())?;
            bring_loopback_up()
        });
    }
    Ok(())
}

/// Moves the child into the cgroup whose `cgroup.procs` is `procs` before
/// anything else runs in it, bubblewrap included. The hook only writes to a
/// descriptor opened before the fork.
#[cfg(target_os = "linux")]
fn join_cgroup(command: &mut Command, procs: RawFd) {
    unsafe {
        command.pre_exec(move || {
            if libc::write(procs, b"0".as_ptr().cast(), 1) != 1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn join_cgroup(_: &mut Command, _: RawFd) {}

#[cfg(not(target_os = "linux"))]
fn isolate_network(_: &mut Command) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "network isolation needs Linux namespaces",
    ))
}

#[cfg(target_os = "linux")]
unsafe fn write_proc_file(path: &std::ffi::CStr, content: &[u8]) -> std::io::Result<()> {
    let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let written = libc::write(fd, content.as_ptr().cast(), content.len());
    let result = if written == content.len() as isize {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    };
    libc::close(fd);
    result
}

#[cfg(target_os = "linux")]
unsafe fn bring_loopback_up() -> std::io::Result<()> {
    let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut request: libc::ifreq = std::mem::zeroed();
    for (slot, byte) in request.ifr_name.iter_mut().zip(b"lo") {
        *slot = *byte as libc::c_char;
    }
    let mut result = Ok(());
    if libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut request) < 0 {
        result = Err(std::io::Error::last_os_error());
    } else {
        request.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        if libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &request) < 0 {
            result = Err(std::io::Error::last_os_error());
        }
    }
    libc::close(fd);
    result
}

/// Size of each read from a child's pipe.
const CAPTURE_CHUNK: usize = 64 * 1024;

/// Drains `pipe` into a new file at `path`, keeping its first `limit` bytes
/// and a notice of how many more it dropped. A file that cannot be written
/// stops keeping bytes, but the pipe is still drained to the end.
async fn capture(pipe: Option<impl AsyncRead + Unpin>, path: PathBuf, limit: u64) -> Captured {
    let mut file = match tokio::fs::File::create(&path).await {
        Ok(file) => Some(file),
        Err(e) => {
            warn!("Cannot capture output to {}: {}", path.display(), e);
            None
        }
    };
    let (mut kept, mut written) = (0u64, 0u64);
    if let Some(mut pipe) = pipe {
        let mut buffer = vec![0u8; CAPTURE_CHUNK];
        loop {
            let n = match pipe.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            written += n as u64;
            let room = limit.saturating_sub(kept).min(n as u64) as usize;
            if room == 0 {
                continue;
            }
            if let Some(f) = file.as_mut() {
                if let Err(e) = f.write_all(&buffer[..room]).await {
                    warn!("Stopped capturing output to {}: {}", path.display(), e);
                    file = None;
                    continue;
                }
                kept += room as u64;
            }
        }
    }
    if let Some(f) = file.as_mut() {
        if written > kept {
            let notice = format!("\n[Output truncated: kept {kept} of {written} bytes]\n");
            if f.write_all(notice.as_bytes()).await.is_ok() {
                kept += notice.len() as u64;
            }
        }
        let _ = f.flush().await;
    }
    Captured {
        path,
        size: kept,
        written,
    }
}

fn termination_of(status: ExitStatus) -> Termination {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => Termination::Exited(code),
        (None, Some(signal)) => Termination::Signaled(signal),
        (None, None) => Termination::Exited(-1),
    }
}

/// Kills every process of the group led by the child. `killpg` takes only
/// integers and reports an unknown or already-exited group as `ESRCH`, which
/// is ignored, so the call is sound for any value.
fn kill_group(group: Option<i32>) {
    if let Some(group) = group {
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;

    fn bash(script: &str, timeout: Duration) -> ProcessSpec {
        ProcessSpec {
            program: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: vec![("PATH".to_string(), DEFAULT_PATH.to_string())],
            working_dir: std::env::temp_dir(),
            timeout,
            isolate_network: false,
            sandbox: None,
            stdout_path: scratch_file("out"),
            stderr_path: scratch_file("err"),
            capture_limit: 1 << 20,
            cgroup_procs: None,
        }
    }

    fn scratch_file(stream: &str) -> PathBuf {
        std::env::temp_dir().join(format!("process-test-{}.{stream}", uuid::Uuid::new_v4()))
    }

    const GENEROUS: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn the_exit_code_and_output_come_back() {
        let outcome = run(bash("echo out; echo err >&2; exit 3", GENEROUS), pending())
            .await
            .unwrap();
        assert_eq!(outcome.termination, Termination::Exited(3));
        assert_eq!(outcome.exit_code(), 3);
        assert_eq!(outcome.stdout.read().await.unwrap(), b"out\n");
        assert_eq!(outcome.stderr.read().await.unwrap(), b"err\n");
    }

    #[tokio::test]
    async fn the_timeout_kills_the_process_and_its_children() {
        let outcome = run(
            bash("sleep 60 & sleep 60", Duration::from_millis(200)),
            pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.termination, Termination::TimedOut);
        assert_eq!(outcome.exit_code(), -1);
        assert!(
            outcome.duration < Duration::from_secs(10),
            "{:?}",
            outcome.duration
        );
    }

    #[tokio::test]
    async fn a_background_child_does_not_outlive_the_action() {
        let outcome = run(bash("sleep 60 & echo done", GENEROUS), pending())
            .await
            .unwrap();
        assert_eq!(outcome.termination, Termination::Exited(0));
        assert_eq!(outcome.stdout.read().await.unwrap(), b"done\n");
        assert!(
            outcome.duration < Duration::from_secs(10),
            "{:?}",
            outcome.duration
        );
    }

    #[tokio::test]
    async fn a_descendant_that_leaves_the_group_with_the_output_does_not_hold_the_slot() {
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            run(
                bash("set -m; sleep 60 & echo started $!", GENEROUS),
                pending(),
            ),
        )
        .await
        .expect("run returns while the escaped descendant still holds stdout")
        .unwrap();

        let stdout = String::from_utf8(outcome.stdout.read().await.unwrap()).unwrap();
        let escaped: i32 = stdout
            .trim()
            .strip_prefix("started ")
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("{stdout:?}"));
        unsafe {
            libc::kill(escaped, libc::SIGKILL);
        }
        assert_eq!(outcome.termination, Termination::Exited(0));
        assert!(
            outcome.duration < STDIO_DRAIN + Duration::from_secs(5),
            "{:?}",
            outcome.duration
        );
    }

    #[tokio::test]
    async fn cancellation_kills_the_process() {
        let outcome = run(
            bash("sleep 60", GENEROUS),
            tokio::time::sleep(Duration::from_millis(200)),
        )
        .await
        .unwrap();
        assert_eq!(outcome.termination, Termination::Cancelled);
        assert!(
            outcome.duration < Duration::from_secs(10),
            "{:?}",
            outcome.duration
        );
    }

    #[tokio::test]
    async fn a_signal_is_reported_as_128_plus_its_number() {
        let outcome = run(bash("kill -TERM $$", GENEROUS), pending())
            .await
            .unwrap();
        assert_eq!(outcome.termination, Termination::Signaled(libc::SIGTERM));
        assert_eq!(outcome.exit_code(), 128 + libc::SIGTERM);
    }

    #[tokio::test]
    async fn output_past_the_capture_limit_is_dropped_without_blocking_the_process() {
        let mut spec = bash("head -c 300000 /dev/zero; echo done >&2", GENEROUS);
        spec.capture_limit = 1000;

        let outcome = run(spec, pending()).await.unwrap();

        assert_eq!(outcome.termination, Termination::Exited(0));
        assert!(outcome.stdout.truncated());
        assert_eq!(outcome.stdout.written, 300_000);
        let kept = outcome.stdout.read().await.unwrap();
        assert_eq!(kept.len() as u64, outcome.stdout.size);
        assert!(kept[..1000].iter().all(|b| *b == 0));
        assert_eq!(
            &kept[1000..],
            b"\n[Output truncated: kept 1000 of 300000 bytes]\n"
        );
        assert_eq!(outcome.stderr.read().await.unwrap(), b"done\n");
        assert!(!outcome.stderr.truncated());
    }

    #[tokio::test]
    async fn the_environment_and_working_directory_are_exactly_the_given_ones() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut spec = bash("pwd; env | sort", GENEROUS);
        spec.env.push(("ONLY".to_string(), "this".to_string()));
        spec.working_dir = dir.path().to_path_buf();

        let outcome = run(spec, pending()).await.unwrap();
        let stdout = String::from_utf8(outcome.stdout.read().await.unwrap()).unwrap();
        let mut lines = stdout.lines();
        let pwd = std::fs::canonicalize(lines.next().unwrap()).unwrap();
        assert_eq!(pwd, std::fs::canonicalize(dir.path()).unwrap());
        let env: Vec<&str> = lines
            .filter(|l| !l.starts_with("PWD=") && !l.starts_with("SHLVL=") && !l.starts_with("_="))
            .collect();
        assert_eq!(env, vec!["ONLY=this", &format!("PATH={DEFAULT_PATH}")[..]]);
    }

    /// Namespaces need a privileged host (the CI pod), which a FerrisRBE
    /// worker is not; `RBE_PRIVILEGED_TESTS` opts in.
    #[cfg(target_os = "linux")]
    fn unprivileged() -> bool {
        std::env::var_os("RBE_PRIVILEGED_TESTS").is_none()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_isolated_action_sees_only_a_working_loopback() {
        if unprivileged() {
            return;
        }
        let mut spec = bash(
            "tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' '; cat /sys/class/net/lo/operstate /sys/class/net/lo/flags",
            GENEROUS,
        );
        spec.isolate_network = true;

        let outcome = run(spec, pending()).await.unwrap();
        let stdout = String::from_utf8(outcome.stdout.read().await.unwrap()).unwrap();
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines[0], "lo", "{stdout}");
        assert_eq!(lines.len(), 3, "{stdout}");
        let flags = i64::from_str_radix(lines[2].trim_start_matches("0x"), 16).unwrap();
        assert_ne!(flags & i64::from(libc::IFF_UP), 0, "{stdout}");
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn network_isolation_is_refused_off_linux() {
        let mut spec = bash("true", GENEROUS);
        spec.isolate_network = true;
        assert!(run(spec, pending()).await.is_err());
    }

    /// A sandboxed `bash` with an execution directory and a sibling of it
    /// that the action must not see.
    #[cfg(target_os = "linux")]
    fn sandboxed(script: &str) -> (ProcessSpec, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let exec = root.path().join("exec");
        std::fs::create_dir_all(exec.join(".tmp")).unwrap();
        std::fs::create_dir_all(root.path().join("other")).unwrap();
        std::fs::write(root.path().join("other/input"), "another action's").unwrap();
        let mut spec = bash(script, GENEROUS);
        spec.working_dir = exec.clone();
        spec.sandbox = Some(Sandbox {
            bwrap: std::fs::canonicalize(std::env::var("RBE_TEST_BWRAP").expect("RBE_TEST_BWRAP"))
                .unwrap(),
            writable: exec.clone(),
            tmp: exec.join(".tmp"),
            user: None,
        });
        (spec, root)
    }

    #[cfg(target_os = "linux")]
    async fn stdout_of(spec: ProcessSpec) -> String {
        let outcome = run(spec, pending()).await.unwrap();
        let stderr = String::from_utf8_lossy(&outcome.stderr.read().await.unwrap()).into_owned();
        assert_eq!(outcome.termination, Termination::Exited(0), "{stderr}");
        String::from_utf8(outcome.stdout.read().await.unwrap()).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sandboxed_action_writes_only_its_execution_directory_and_tmp() {
        if unprivileged() {
            return;
        }
        let (spec, root) = sandboxed(
            "echo out > made; echo tmp > /tmp/made; pwd; \
             test -e ../other/input && echo sees-other; \
             touch /usr/made 2>/dev/null && echo wrote-usr; \
             grep CapEff /proc/self/status",
        );
        let exec = spec.working_dir.clone();

        let stdout = stdout_of(spec).await;
        assert_eq!(
            stdout,
            format!("{}\nCapEff:\t0000000000000000\n", exec.display())
        );
        assert_eq!(std::fs::read_to_string(exec.join("made")).unwrap(), "out\n");
        assert_eq!(
            std::fs::read_to_string(exec.join(".tmp/made")).unwrap(),
            "tmp\n"
        );
        assert!(root.path().join("other/input").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_sandboxed_action_without_network_sees_only_a_working_loopback() {
        if unprivileged() {
            return;
        }
        let (mut spec, _root) = sandboxed("tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' '");
        spec.isolate_network = true;

        assert_eq!(stdout_of(spec).await, "lo\n");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_action_with_a_uid_of_its_own_signals_neither_the_worker_nor_another_action() {
        let Some(users) = crate::action_user::ActionUsers::for_this_process() else {
            return;
        };
        if unprivileged() {
            return;
        }
        let sandboxed_as = |script: &str, user: u32| {
            let (mut spec, root) = sandboxed(script);
            crate::action_user::hand_over(root.path(), user).unwrap();
            spec.sandbox.as_mut().unwrap().user = Some(user);
            (spec, root)
        };
        let (victim_user, killer_user) = (users.acquire(), users.acquire());
        let (victim, _victim_root) = sandboxed_as("sleep 3; id -u", victim_user.uid());
        let (killer, _killer_root) = sandboxed_as(
            &format!(
                "kill -TERM {} 2>/dev/null || echo refused; kill -9 -1",
                std::process::id()
            ),
            killer_user.uid(),
        );

        let victim = tokio::spawn(run(victim, pending()));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let killer = run(killer, pending()).await.unwrap();
        let victim = victim.await.unwrap().unwrap();

        let output = |captured: &Captured| std::fs::read_to_string(&captured.path).unwrap();
        assert_eq!(output(&killer.stdout), "refused\n");
        assert_eq!(victim.termination, Termination::Exited(0));
        assert_eq!(output(&victim.stdout), "0\n");
    }

    #[tokio::test]
    async fn a_missing_program_is_a_spawn_error() {
        let mut spec = bash("true", GENEROUS);
        spec.program = "/does/not/exist".to_string();
        assert!(run(spec, pending()).await.is_err());
    }
}
