//! cgroup v2 for the actions of an unprivileged worker.
//!
//! A pod's container sees its own cgroup at `/sys/fs/cgroup`, mounted
//! read-only. A process in user, mount and cgroup namespaces of its own, with
//! its uid mapped to itself, may mount a fresh writable `cgroup2` of that same
//! subtree; the files keep their owner, so the worker can write them through
//! it. The worker is multi-threaded and cannot unshare a user namespace, so it
//! runs itself again with [`DELEGATE_ARG`]: that helper mounts the hierarchy
//! over its own private `/tmp` and waits; over `/sys/fs/cgroup` the kernel
//! refuses it as a second mount of the same superblock. The worker opens the
//! mount through `/proc/<helper>/root`, which keeps it alive, and lets the
//! helper exit.
//!
//! The tree, under the container's cgroup:
//! - `worker/`: every process the container had, the worker included: a cgroup
//!   that holds processes cannot enable controllers for its children;
//! - `actions/`: memory capped at the container's limit minus a reserve, so the
//!   actions together cannot take the memory the worker needs and get the
//!   whole pod, and every other running action, killed;
//! - `actions/<name>/`: one per running action, with `memory.oom.group` so an
//!   OOM ends the whole action, and `cgroup.kill` ending whatever it left
//!   running. The action's own `CPU` and `Memory` limits, when its platform
//!   sets them, become its `cpu.max` and `memory.max`.

use std::io;
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::sync::Arc;

/// First argument that runs the worker binary as the mount helper.
pub const DELEGATE_ARG: &str = "--cgroup-delegate";

/// Where the helper mounts the hierarchy, in its own mount namespace.
#[cfg(target_os = "linux")]
const MOUNT_POINT: &str = "/tmp";

/// Controllers enabled for the actions, those of them the container has.
#[cfg(target_os = "linux")]
const CONTROLLERS: [&str; 2] = ["memory", "cpu"];

/// `FERRIS_WORKER_CGROUPS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Actions run in the worker's cgroup.
    Off,
    /// Actions run in cgroups of their own when the node allows it; the
    /// worker starts without them otherwise.
    Auto,
    /// The worker refuses to start without them.
    Required,
}

impl Mode {
    /// The mode an `FERRIS_WORKER_CGROUPS` value names; unset is [`Mode::Off`].
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("off") => Ok(Self::Off),
            Some("auto") => Ok(Self::Auto),
            Some("required") => Ok(Self::Required),
            Some(other) => Err(format!(
                "FERRIS_WORKER_CGROUPS must be off, auto or required, not {other:?}"
            )),
        }
    }
}

/// What an action's cgroup recorded when it ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Processes the OOM killer ended in the action.
    pub oom_kills: u64,
    /// Peak memory of the action, when the kernel reports it.
    pub memory_peak: Option<u64>,
    /// CPU time of the action's processes, from `cpu.stat`.
    pub cpu_usec: Option<u64>,
}

/// The memory left to the actions: the container's `memory.max` minus
/// `reserve`, or `None` when the container has no limit or the reserve
/// would take more than half of it.
pub fn actions_memory_max(container_max: &str, reserve: u64) -> Option<u64> {
    let limit: u64 = container_max.trim().parse().ok()?;
    (reserve <= limit / 2).then(|| limit - reserve)
}

/// Period of `cpu.max`, in microseconds: the kernel's default.
const CPU_PERIOD_US: u64 = 100_000;

/// The `cpu.max` of `millicores`: that share of [`CPU_PERIOD_US`] per period.
pub fn cpu_max(millicores: u32) -> String {
    let quota = (u64::from(millicores) * CPU_PERIOD_US / 1000).max(1000);
    format!("{quota} {CPU_PERIOD_US}")
}

/// The value of `key` in a flat-keyed cgroup file such as `memory.events`.
pub fn keyed_value(content: &str, key: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse().ok())?
    })
}

/// A cgroup name for the action `execution_id`, which already reads
/// `exec-<n>`: one path component, prefixed with `exec-` when it is not.
pub fn action_name(execution_id: &str) -> String {
    let id: String = execution_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if id.starts_with("exec-") {
        id
    } else {
        format!("exec-{id}")
    }
}

/// The `actions/` cgroup of a worker whose tree is set up.
pub struct Delegation {
    #[cfg(target_os = "linux")]
    actions: Arc<OwnedFd>,
    actions_memory_max: Option<u64>,
}

/// The cgroup of one running action; [`ActionCgroup::finish`] ends it.
pub struct ActionCgroup {
    #[cfg(target_os = "linux")]
    actions: Arc<OwnedFd>,
    #[cfg(target_os = "linux")]
    dir: OwnedFd,
    #[cfg(target_os = "linux")]
    procs: OwnedFd,
    name: String,
}

impl Delegation {
    /// Memory the actions share, when the container has a limit.
    pub fn actions_memory_max(&self) -> Option<u64> {
        self.actions_memory_max
    }
}

impl ActionCgroup {
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::FromRawFd;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// How long [`ActionCgroup::finish`] waits for killed processes to leave.
    const DRAIN: Duration = Duration::from_secs(2);

    fn cstring(path: &str) -> io::Result<CString> {
        CString::new(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn open_at(dir: BorrowedFd<'_>, path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
        let path = cstring(path)?;
        let fd = unsafe { libc::openat(dir.as_raw_fd(), path.as_ptr(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_dir(path: &str) -> io::Result<OwnedFd> {
        let path = cstring(path)?;
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn mkdir_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<()> {
        let name = cstring(name)?;
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) } == 0 {
            return Ok(());
        }
        match io::Error::last_os_error() {
            e if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            e => Err(e),
        }
    }

    fn rmdir_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<()> {
        let name = cstring(name)?;
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn read_at(dir: BorrowedFd<'_>, path: &str) -> io::Result<String> {
        let mut content = String::new();
        File::from(open_at(dir, path, libc::O_RDONLY)?).read_to_string(&mut content)?;
        Ok(content)
    }

    /// One `write` per call: cgroup files take one value per write.
    fn write_at(dir: BorrowedFd<'_>, path: &str, value: &str) -> io::Result<()> {
        File::from(open_at(dir, path, libc::O_WRONLY)?).write_all(value.as_bytes())
    }

    fn write_proc_file(path: &str, content: &str) -> io::Result<()> {
        std::fs::write(path, content)
    }

    /// The helper: mounts a writable `cgroup2` of its own cgroup over its
    /// [`MOUNT_POINT`], prints `ready`, and holds the mount until its stdin
    /// closes.
    pub fn delegate_main() -> io::Result<()> {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_NEWCGROUP;
        if unsafe { libc::unshare(flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        write_proc_file("/proc/self/setgroups", "deny")?;
        write_proc_file("/proc/self/uid_map", &format!("{uid} {uid} 1"))?;
        write_proc_file("/proc/self/gid_map", &format!("{gid} {gid} 1"))?;
        let root = cstring("/")?;
        let target = cstring(MOUNT_POINT)?;
        let fstype = cstring("cgroup2")?;
        unsafe {
            if libc::mount(
                std::ptr::null(),
                root.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::mount(
                fstype.as_ptr(),
                target.as_ptr(),
                fstype.as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                std::ptr::null(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "ready")?;
        stdout.flush()?;
        drop(stdout);
        io::copy(&mut io::stdin().lock(), &mut io::sink())?;
        Ok(())
    }

    /// The container's cgroup, writable, from a helper's mount.
    fn delegated_root() -> io::Result<OwnedFd> {
        let mut helper = Command::new("/proc/self/exe")
            .arg(DELEGATE_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut line = String::new();
        if let Some(stdout) = helper.stdout.take() {
            BufReader::new(stdout).read_line(&mut line)?;
        }
        let root = if line.trim() == "ready" {
            open_dir(&format!("/proc/{}/root{MOUNT_POINT}", helper.id()))
        } else {
            let mut stderr = String::new();
            if let Some(mut pipe) = helper.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            Err(io::Error::other(format!(
                "the mount helper failed: {}",
                stderr.trim()
            )))
        };
        drop(helper.stdin.take());
        let _ = helper.wait();
        root
    }

    /// Moves every process of `from` into `to`, until `from` stays empty.
    fn move_processes(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> io::Result<()> {
        for _ in 0..100 {
            let pids = read_at(from, "cgroup.procs")?;
            if pids.trim().is_empty() {
                return Ok(());
            }
            for pid in pids.lines() {
                match write_at(to, "cgroup.procs", pid) {
                    Err(e) if e.raw_os_error() != Some(libc::ESRCH) => return Err(e),
                    _ => {}
                }
            }
        }
        Err(io::Error::other(
            "processes keep appearing in the container's cgroup",
        ))
    }

    impl Delegation {
        /// Sets up the tree. `reserve` is the memory kept for the worker
        /// itself out of the container's limit.
        pub fn setup(reserve: u64) -> io::Result<Self> {
            let root = delegated_root()?;
            let available = read_at(root.as_fd(), "cgroup.controllers")?;
            let controllers: Vec<&str> = CONTROLLERS
                .into_iter()
                .filter(|c| available.split_whitespace().any(|a| a == *c))
                .collect();
            if !controllers.contains(&"memory") {
                return Err(io::Error::other(format!(
                    "the container's cgroup has no memory controller: {}",
                    available.trim()
                )));
            }
            let enable = controllers
                .iter()
                .map(|c| format!("+{c}"))
                .collect::<Vec<_>>()
                .join(" ");

            mkdir_at(root.as_fd(), "worker")?;
            let worker = open_at(root.as_fd(), "worker", libc::O_RDONLY | libc::O_DIRECTORY)?;
            move_processes(root.as_fd(), worker.as_fd())?;
            write_at(root.as_fd(), "cgroup.subtree_control", &enable)?;

            mkdir_at(root.as_fd(), "actions")?;
            let actions = open_at(root.as_fd(), "actions", libc::O_RDONLY | libc::O_DIRECTORY)?;
            write_at(actions.as_fd(), "cgroup.subtree_control", &enable)?;
            let actions_memory_max =
                actions_memory_max(&read_at(root.as_fd(), "memory.max")?, reserve);
            if let Some(max) = actions_memory_max {
                write_at(actions.as_fd(), "memory.max", &max.to_string())?;
            }
            Ok(Self {
                actions: Arc::new(actions),
                actions_memory_max,
            })
        }

        /// A new cgroup `name` for one action, limited to `cpu_millicores`
        /// and `memory_bytes` when they are not `0`.
        pub fn action(
            &self,
            name: &str,
            cpu_millicores: u32,
            memory_bytes: u64,
        ) -> io::Result<ActionCgroup> {
            mkdir_at(self.actions.as_fd(), name)?;
            let dir = open_at(
                self.actions.as_fd(),
                name,
                libc::O_RDONLY | libc::O_DIRECTORY,
            )?;
            write_at(dir.as_fd(), "memory.oom.group", "1")?;
            if cpu_millicores > 0 {
                write_at(dir.as_fd(), "cpu.max", &cpu_max(cpu_millicores))?;
            }
            if memory_bytes > 0 {
                write_at(dir.as_fd(), "memory.max", &memory_bytes.to_string())?;
            }
            let procs = open_at(dir.as_fd(), "cgroup.procs", libc::O_WRONLY)?;
            Ok(ActionCgroup {
                actions: self.actions.clone(),
                dir,
                procs,
                name: name.to_string(),
            })
        }
    }

    impl ActionCgroup {
        /// A descriptor of the cgroup's `cgroup.procs`: a child writes `0`
        /// to it before `exec` to move itself in.
        pub fn procs_fd(&self) -> RawFd {
            self.procs.as_raw_fd()
        }

        /// Reads what the action used, kills whatever it left running and
        /// removes the cgroup. Blocks for up to [`DRAIN`].
        pub fn finish(self) -> Usage {
            let dir = self.dir.as_fd();
            let usage = Usage {
                oom_kills: read_at(dir, "memory.events")
                    .ok()
                    .and_then(|events| keyed_value(&events, "oom_kill"))
                    .unwrap_or(0),
                memory_peak: read_at(dir, "memory.peak")
                    .ok()
                    .and_then(|peak| peak.trim().parse().ok()),
                cpu_usec: read_at(dir, "cpu.stat")
                    .ok()
                    .and_then(|stat| keyed_value(&stat, "usage_usec")),
            };
            let _ = write_at(dir, "cgroup.kill", "1");
            let deadline = Instant::now() + DRAIN;
            while Instant::now() < deadline {
                match read_at(dir, "cgroup.events") {
                    Ok(events) if keyed_value(&events, "populated") == Some(0) => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            if let Err(e) = rmdir_at(self.actions.as_fd(), &self.name) {
                tracing::warn!("Cannot remove cgroup actions/{}: {}", self.name, e);
            }
            usage
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::delegate_main;

#[cfg(not(target_os = "linux"))]
mod other {
    use super::*;

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "cgroups need Linux")
    }

    pub fn delegate_main() -> io::Result<()> {
        Err(unsupported())
    }

    impl Delegation {
        pub fn setup(_reserve: u64) -> io::Result<Self> {
            Err(unsupported())
        }

        pub fn action(&self, _name: &str, _cpu: u32, _memory: u64) -> io::Result<ActionCgroup> {
            Err(unsupported())
        }
    }

    impl ActionCgroup {
        pub fn procs_fd(&self) -> RawFd {
            -1
        }

        pub fn finish(self) -> Usage {
            Usage::default()
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub use other::delegate_main;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_of_the_environment_value() {
        assert_eq!(Mode::parse(None), Ok(Mode::Off));
        assert_eq!(Mode::parse(Some("off")), Ok(Mode::Off));
        assert_eq!(Mode::parse(Some("auto")), Ok(Mode::Auto));
        assert_eq!(Mode::parse(Some("required")), Ok(Mode::Required));
        assert!(Mode::parse(Some("on")).is_err());
    }

    #[test]
    fn actions_get_the_container_limit_minus_the_reserve() {
        let gib = 1u64 << 30;
        assert_eq!(
            actions_memory_max(&format!("{}\n", 14 * gib), gib),
            Some(13 * gib)
        );
        assert_eq!(actions_memory_max("max\n", gib), None);
        assert_eq!(actions_memory_max(&(gib).to_string(), gib), None);
    }

    #[test]
    fn values_of_flat_keyed_files() {
        let events = "low 0\nhigh 0\nmax 12\noom 3\noom_kill 2\noom_group_kill 1\n";
        assert_eq!(keyed_value(events, "oom_kill"), Some(2));
        assert_eq!(keyed_value(events, "oom"), Some(3));
        assert_eq!(keyed_value(events, "missing"), None);
        assert_eq!(keyed_value("populated 0\nfrozen 0\n", "populated"), Some(0));
    }

    #[test]
    fn cpu_max_is_a_share_of_the_period() {
        assert_eq!(cpu_max(1000), "100000 100000");
        assert_eq!(cpu_max(2500), "250000 100000");
        assert_eq!(cpu_max(500), "50000 100000");
        assert_eq!(cpu_max(5), "1000 100000");
    }

    #[test]
    fn action_names_are_single_path_components() {
        assert_eq!(
            action_name("exec-1515153898884554"),
            "exec-1515153898884554"
        );
        assert_eq!(action_name("abc-123"), "exec-abc-123");
        assert_eq!(action_name("tenant/op:1.2"), "exec-tenant_op_1_2");
    }
}
