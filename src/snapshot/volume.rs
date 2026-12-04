//! dm-thin volumes on loop files, driven through the kernel's ioctls: the
//! warm volume a producer keeps its Bazel cache on and the snapshots it
//! publishes, with no LVM, udev, `dmsetup` or `losetup` in the container.
//!
//! A pool keeps its files in `<dir>/pool`, laid out as the producer scripts
//! left them so a node they ran on keeps its volume: `data.img` and
//! `meta.img`, `size` (the sectors of a thin volume), `thin-0` once the
//! volume exists and `next-thin`, the last snapshot id handed out.
//!
//! Device nodes are created here from the numbers the kernel returns: a
//! privileged container gets a copy of `/dev` at start, so neither a new
//! device-mapper target nor a new loop device shows up in it by itself.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

const SECTOR_BYTES: u64 = 512;
/// The pool's allocation unit, 64 KiB, as the producer scripts created it.
const DATA_BLOCK_SECTORS: u64 = 128;
const META_BYTES: u64 = 1 << 30;
const LOOP_MAJOR: u32 = 7;
const EXT4_MAGIC_OFFSET: u64 = 0x438;
const EXT4_MAGIC: [u8; 2] = [0x53, 0xef];

/// Major and minor of a device number as the kernel encodes it, which is
/// also how glibc's `dev_t` keeps it.
fn split_dev(dev: u64) -> (u32, u32) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major as u32, minor as u32)
}

fn join_dev(major: u32, minor: u32) -> u64 {
    let (major, minor) = (u64::from(major), u64::from(minor));
    ((major & 0xfff) << 8) | ((major & !0xfff) << 32) | (minor & 0xff) | ((minor & !0xff) << 12)
}

/// `major:minor`, the form device-mapper tables name their devices in.
fn dev_name(dev: u64) -> String {
    let (major, minor) = split_dev(dev);
    format!("{major}:{minor}")
}

/// Makes `path` a block device node for `dev` unless it already is one.
fn ensure_node(path: &Path, dev: u64) -> Result<()> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.file_type().is_block_device() && meta.rdev() == dev {
            return Ok(());
        }
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFBLK | 0o600, dev as libc::dev_t) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::AlreadyExists {
            return Err(error).with_context(|| format!("creating {}", path.display()));
        }
    }
    Ok(())
}

fn ioctl<T>(file: &File, request: u64, arg: *mut T) -> std::io::Result<libc::c_int> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg) };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// `_IOC(dir, type, nr, size)` as Linux encodes it on arm64 and x86.
const fn ioc(dir: u64, kind: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | (kind << 8) | nr
}

const IOC_READ: u64 = 2;
const IOC_READ_WRITE: u64 = 3;

/// The device-mapper control interface (`linux/dm-ioctl.h`, version 4).
mod dm {
    use super::*;

    const CONTROL: &str = "/dev/mapper/control";
    const DM_TYPE: u64 = 0xfd;
    const HEADER_BYTES: usize = 312;
    const PAYLOAD_BYTES: usize = 16 * 1024 - HEADER_BYTES;
    const SPEC_BYTES: usize = 40;
    const NAME_BYTES: usize = 128;
    const SUSPEND_FLAG: u32 = 1 << 1;

    const CREATE: u64 = 3;
    const REMOVE: u64 = 4;
    const SUSPEND: u64 = 6;
    const STATUS: u64 = 7;
    const TABLE_LOAD: u64 = 9;
    const TARGET_MSG: u64 = 14;

    /// `struct dm_ioctl`.
    #[repr(C)]
    struct Header {
        version: [u32; 3],
        data_size: u32,
        data_start: u32,
        target_count: u32,
        open_count: i32,
        flags: u32,
        event_nr: u32,
        padding: u32,
        dev: u64,
        name: [u8; NAME_BYTES],
        uuid: [u8; 129],
        data: [u8; 7],
    }

    /// `struct dm_target_spec`, followed by the target's parameters.
    #[repr(C)]
    struct TargetSpec {
        sector_start: u64,
        length: u64,
        status: i32,
        next: u32,
        target_type: [u8; 16],
    }

    const _: () = assert!(std::mem::size_of::<Header>() == HEADER_BYTES);
    const _: () = assert!(std::mem::size_of::<TargetSpec>() == SPEC_BYTES);

    #[repr(C)]
    struct Request {
        header: Header,
        payload: [u8; PAYLOAD_BYTES],
    }

    /// What `DM_DEV_STATUS` tells about a device.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Status {
        pub dev: u64,
        pub open_count: i32,
    }

    impl Request {
        fn new(name: &str) -> Result<Box<Self>> {
            if name.is_empty() || name.len() >= NAME_BYTES {
                bail!(
                    "device-mapper name {name:?} must have 1 to {} bytes",
                    NAME_BYTES - 1
                );
            }
            let mut request: Box<Self> = Box::new(unsafe { std::mem::zeroed() });
            request.header.version = [4, 0, 0];
            request.header.data_size = std::mem::size_of::<Self>() as u32;
            request.header.data_start = HEADER_BYTES as u32;
            request.header.name[..name.len()].copy_from_slice(name.as_bytes());
            Ok(request)
        }

        fn send(&mut self, command: u64) -> std::io::Result<()> {
            let control = OpenOptions::new().read(true).write(true).open(CONTROL)?;
            let request = ioc(IOC_READ_WRITE, DM_TYPE, command, HEADER_BYTES);
            ioctl(&control, request, self as *mut Self).map(drop)
        }

        /// Writes `text` NUL-terminated at `offset` of the payload and returns
        /// the offset past it, aligned to 8 bytes as the kernel reads specs.
        fn put_text(&mut self, offset: usize, text: &str) -> Result<usize> {
            let end = offset + text.len() + 1;
            if end > PAYLOAD_BYTES {
                bail!("device-mapper parameters too long: {text}");
            }
            self.payload[offset..end - 1].copy_from_slice(text.as_bytes());
            self.payload[end - 1] = 0;
            Ok(end.next_multiple_of(8))
        }
    }

    fn named(error: std::io::Error, what: &str, name: &str) -> anyhow::Error {
        anyhow::Error::new(error).context(format!("{what} device-mapper device {name}"))
    }

    /// The status of `name`, `None` when no such device exists.
    pub fn status(name: &str) -> Result<Option<Status>> {
        let mut request = Request::new(name)?;
        match request.send(STATUS) {
            Ok(()) => Ok(Some(Status {
                dev: request.header.dev,
                open_count: request.header.open_count,
            })),
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(None),
            Err(e) => Err(named(e, "reading", name)),
        }
    }

    /// Creates `name` with one target over `sectors` and activates it,
    /// returning its device number. A device that fails to load is removed.
    pub fn create(name: &str, target: &str, sectors: u64, params: &str) -> Result<u64> {
        let mut request = Request::new(name)?;
        request
            .send(CREATE)
            .map_err(|e| named(e, "creating", name))?;
        let dev = request.header.dev;
        let loaded = load(name, target, sectors, params).and_then(|()| resume(name));
        if loaded.is_err() {
            let _ = remove(name);
        }
        loaded.map(|()| dev)
    }

    fn load(name: &str, target: &str, sectors: u64, params: &str) -> Result<()> {
        let mut request = Request::new(name)?;
        if target.len() >= 16 {
            bail!("device-mapper target type {target} is too long");
        }
        let next = request.put_text(SPEC_BYTES, params)?;
        let mut target_type = [0u8; 16];
        target_type[..target.len()].copy_from_slice(target.as_bytes());
        let spec = TargetSpec {
            sector_start: 0,
            length: sectors,
            status: 0,
            next: next as u32,
            target_type,
        };
        unsafe {
            std::ptr::write_unaligned(request.payload.as_mut_ptr().cast::<TargetSpec>(), spec);
        }
        request.header.target_count = 1;
        request
            .send(TABLE_LOAD)
            .map_err(|e| named(e, "loading the table of", name))
    }

    pub fn suspend(name: &str) -> Result<()> {
        let mut request = Request::new(name)?;
        request.header.flags = SUSPEND_FLAG;
        request
            .send(SUSPEND)
            .map_err(|e| named(e, "suspending", name))
    }

    /// Resumes `name`, which also activates a table loaded since.
    pub fn resume(name: &str) -> Result<()> {
        let mut request = Request::new(name)?;
        request
            .send(SUSPEND)
            .map_err(|e| named(e, "resuming", name))
    }

    /// Sends `message` to the target of `name` at sector 0, as
    /// `dmsetup message <name> 0 <message>` does.
    pub fn message(name: &str, message: &str) -> Result<()> {
        let mut request = Request::new(name)?;
        request.put_text(8, message)?;
        request
            .send(TARGET_MSG)
            .map_err(|e| named(e, &format!("sending {message:?} to"), name))
    }

    /// Removes `name`: `Ok(false)` when it is still open, so a caller can
    /// retry once whoever holds it lets go; `Ok(true)` when it is gone,
    /// whether it existed or not.
    pub fn remove(name: &str) -> Result<bool> {
        let mut request = Request::new(name)?;
        match request.send(REMOVE) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {}
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => return Ok(false),
            Err(e) => return Err(named(e, "removing", name)),
        }
        let _ = std::fs::remove_file(node(name));
        Ok(true)
    }

    pub fn node(name: &str) -> PathBuf {
        Path::new("/dev/mapper").join(name)
    }
}

/// Loop devices (`linux/loop.h`).
mod loopdev {
    use super::*;

    const CONTROL: &str = "/dev/loop-control";
    const LOOP_TYPE: u64 = 0x4c;
    const SET_FD: u64 = 0x4c00;
    const SET_STATUS64: u64 = 0x4c04;
    const GET_STATUS64: u64 = 0x4c05;
    const CTL_GET_FREE: u64 = 0x4c82;
    const FLAGS_AUTOCLEAR: u32 = 4;
    const ATTACH_ATTEMPTS: usize = 16;

    /// `struct loop_info64`.
    #[repr(C)]
    struct Info {
        device: u64,
        inode: u64,
        rdevice: u64,
        offset: u64,
        size_limit: u64,
        number: u32,
        encrypt_type: u32,
        encrypt_key_size: u32,
        flags: u32,
        file_name: [u8; 64],
        crypt_name: [u8; 64],
        encrypt_key: [u8; 32],
        init: [u64; 2],
    }

    const _: () = assert!(std::mem::size_of::<Info>() == 232);
    const _: () = assert!(SET_FD >> 8 == LOOP_TYPE);

    /// A loop device bound to a file.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Loop {
        pub number: u32,
        pub dev: u64,
    }

    impl Loop {
        pub fn path(&self) -> PathBuf {
            PathBuf::from(format!("/dev/loop{}", self.number))
        }
    }

    fn open(number: u32, writable: bool) -> Result<File> {
        let path = PathBuf::from(format!("/dev/loop{number}"));
        ensure_node(&path, join_dev(LOOP_MAJOR, number))?;
        OpenOptions::new()
            .read(true)
            .write(writable)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))
    }

    /// The loop device `file` is bound to, if any.
    pub fn find(file: &Path) -> Result<Option<Loop>> {
        let meta =
            std::fs::metadata(file).with_context(|| format!("reading {}", file.display()))?;
        for entry in std::fs::read_dir("/sys/block")? {
            let entry = entry?;
            let Some(number) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix("loop"))
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if !entry.path().join("loop").is_dir() {
                continue;
            }
            let Ok(device) = open(number, false) else {
                continue;
            };
            let mut info: Info = unsafe { std::mem::zeroed() };
            if ioctl(&device, GET_STATUS64, &mut info).is_err() {
                continue;
            }
            if info.device == meta.dev() && info.inode == meta.ino() {
                return Ok(Some(Loop {
                    number,
                    dev: join_dev(LOOP_MAJOR, number),
                }));
            }
        }
        Ok(None)
    }

    /// Binds `file` to a free loop device. With `autoclear` the kernel
    /// unbinds it once the last user, such as a mount, lets go of it.
    pub fn attach(file: &Path, read_only: bool, autoclear: bool) -> Result<Loop> {
        let backing = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(file)
            .with_context(|| format!("opening {}", file.display()))?;
        let control = OpenOptions::new()
            .read(true)
            .write(true)
            .open(CONTROL)
            .with_context(|| format!("opening {CONTROL}"))?;
        for _ in 0..ATTACH_ATTEMPTS {
            let number = ioctl(&control, CTL_GET_FREE, std::ptr::null_mut::<u8>())
                .context("asking for a free loop device")? as u32;
            let device = open(number, !read_only)?;
            match unsafe { libc::ioctl(device.as_raw_fd(), SET_FD as _, backing.as_raw_fd()) } {
                0 => {}
                _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::EBUSY) => {
                    continue;
                }
                _ => {
                    return Err(std::io::Error::last_os_error())
                        .with_context(|| format!("binding {} to loop{number}", file.display()))
                }
            }
            let mut info: Info = unsafe { std::mem::zeroed() };
            let name = file.as_os_str().as_bytes();
            let shown = name.len().min(info.file_name.len() - 1);
            info.file_name[..shown].copy_from_slice(&name[..shown]);
            if autoclear {
                info.flags = FLAGS_AUTOCLEAR;
            }
            ioctl(&device, SET_STATUS64, &mut info)
                .with_context(|| format!("configuring loop{number}"))?;
            return Ok(Loop {
                number,
                dev: join_dev(LOOP_MAJOR, number),
            });
        }
        bail!(
            "no free loop device for {} after {ATTACH_ATTEMPTS} attempts",
            file.display()
        )
    }

    /// Makes `bound` unbind once its last user lets go of it. Set only
    /// after something holds it, such as a mount: set at attach time, the
    /// host's udev probing the new device and closing it again can unbind it
    /// before the mount, which then reads an empty device and fails with EIO.
    pub fn set_autoclear(bound: &Loop) -> Result<()> {
        let device = open(bound.number, false)?;
        let mut info: Info = unsafe { std::mem::zeroed() };
        ioctl(&device, GET_STATUS64, &mut info)
            .with_context(|| format!("reading the status of loop{}", bound.number))?;
        info.flags |= FLAGS_AUTOCLEAR;
        ioctl(&device, SET_STATUS64, &mut info)
            .with_context(|| format!("marking loop{} to unbind with its mount", bound.number))?;
        Ok(())
    }

    /// The loop device of `file`, bound now if it is not yet.
    pub fn find_or_attach(file: &Path) -> Result<Loop> {
        match find(file)? {
            Some(found) => Ok(found),
            None => attach(file, false, false),
        }
    }

    /// Unbinds the loop device of `file`. One still open elsewhere is only
    /// marked to unbind when its last user closes it.
    pub fn detach(file: &Path) -> Result<()> {
        const CLR_FD: u64 = 0x4c01;
        if let Some(found) = find(file)? {
            let device = open(found.number, false)?;
            ioctl(&device, CLR_FD, std::ptr::null_mut::<u8>())
                .with_context(|| format!("unbinding loop{}", found.number))?;
        }
        Ok(())
    }
}

/// The size of a block device in sectors.
fn sectors(device: &Path) -> Result<u64> {
    let file = File::open(device).with_context(|| format!("opening {}", device.display()))?;
    let mut bytes = 0u64;
    ioctl(&file, ioc(IOC_READ, 0x12, 114, 8), &mut bytes)
        .with_context(|| format!("reading the size of {}", device.display()))?;
    Ok(bytes / SECTOR_BYTES)
}

/// Whether `device` holds an ext4 (or ext2/3) file system.
pub fn has_ext4(device: &Path) -> Result<bool> {
    let mut file = File::open(device).with_context(|| format!("opening {}", device.display()))?;
    file.seek(SeekFrom::Start(EXT4_MAGIC_OFFSET))?;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic)?;
    Ok(magic == EXT4_MAGIC)
}

/// The device number mounted at `target`, from `/proc/self/mountinfo`.
pub fn mounted_dev(target: &Path) -> Result<Option<u64>> {
    let text = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(mounted_dev_in(&text, target))
}

/// The last mount at `target` wins, as it hides the earlier ones.
fn mounted_dev_in(mountinfo: &str, target: &Path) -> Option<u64> {
    let wanted = target.as_os_str().as_bytes();
    mountinfo
        .lines()
        .rev()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let numbers = fields.nth(2)?;
            let point = fields.nth(1)?;
            (unescape(point) == wanted).then_some(numbers)
        })
        .next()
        .and_then(|numbers| {
            let (major, minor) = numbers.split_once(':')?;
            Some(join_dev(major.parse().ok()?, minor.parse().ok()?))
        })
}

/// mountinfo writes space, tab, newline and backslash as `\ooo`.
fn unescape(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(u8::is_ascii_digit)
        {
            out.push(u8::from_str_radix(&field[i + 1..i + 4], 8).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn c_path(path: &Path) -> Result<std::ffi::CString> {
    Ok(std::ffi::CString::new(path.as_os_str().as_bytes())?)
}

/// Mounts `source` at `target` with `fstype`, `flags` and `data`.
pub fn mount(
    source: &Path,
    target: &Path,
    fstype: &str,
    flags: libc::c_ulong,
    data: &str,
) -> Result<()> {
    std::fs::create_dir_all(target)?;
    let (source_c, target_c) = (c_path(source)?, c_path(target)?);
    let fstype_c = std::ffi::CString::new(fstype)?;
    let data_c = std::ffi::CString::new(data)?;
    let mounted = unsafe {
        libc::mount(
            source_c.as_ptr(),
            target_c.as_ptr(),
            fstype_c.as_ptr(),
            flags,
            data_c.as_ptr().cast(),
        )
    };
    if mounted != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "mounting {} ({fstype}, {data}) at {}",
                source.display(),
                target.display()
            )
        });
    }
    Ok(())
}

pub fn unmount(target: &Path) -> Result<()> {
    if unsafe { libc::umount2(c_path(target)?.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("unmounting {}", target.display()));
    }
    Ok(())
}

/// Unmounts `target`, retrying for up to `wait` while it is busy: the
/// processes of a server just stopped, such as its workers, take a moment
/// to exit after it. Any other error fails at once.
pub fn unmount_when_free(target: &Path, wait: Duration) -> Result<()> {
    let deadline = Instant::now() + wait;
    loop {
        if unsafe { libc::umount2(c_path(target)?.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBUSY) || Instant::now() >= deadline {
            return Err(error).with_context(|| format!("unmounting {}", target.display()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Hands the blocks no file uses back to the device below, as `fstrim`
/// does; on a thin volume they go back to the pool.
pub fn trim(mountpoint: &Path) -> Result<()> {
    #[repr(C)]
    struct Range {
        start: u64,
        len: u64,
        min_len: u64,
    }
    let dir =
        File::open(mountpoint).with_context(|| format!("opening {}", mountpoint.display()))?;
    let mut range = Range {
        start: 0,
        len: u64::MAX,
        min_len: 0,
    };
    ioctl(
        &dir,
        ioc(
            IOC_READ_WRITE,
            b'X' as u64,
            121,
            std::mem::size_of::<Range>(),
        ),
        &mut range,
    )
    .with_context(|| format!("trimming {}", mountpoint.display()))?;
    Ok(())
}

/// A dm-thin pool over the loop files of `<dir>/pool`.
pub struct Pool {
    dir: PathBuf,
    name: String,
    dev: u64,
    thin_sectors: u64,
}

/// Resumes a suspended device when dropped, so no error path leaves the
/// volume under a running Bazel frozen.
struct Suspended<'a>(&'a str);

impl Drop for Suspended<'_> {
    fn drop(&mut self) {
        if let Err(e) = dm::resume(self.0) {
            eprintln!("error: {e:#}");
        }
    }
}

impl Pool {
    /// Opens the pool `name` over `<dir>/pool`, binds its files to loop
    /// devices and activates it unless it is active already. A pool without
    /// files is created with `create_size` bytes of data, or refused when
    /// none is given.
    pub fn open(dir: &Path, name: &str, create_size: Option<u64>) -> Result<Self> {
        let dir = dir.join("pool");
        std::fs::create_dir_all(&dir)?;
        let (data, meta) = (dir.join("data.img"), dir.join("meta.img"));
        if !data.exists() {
            let Some(size) = create_size else {
                bail!("no pool in {}", dir.display());
            };
            File::create(&data)?.set_len(size)?;
            let mut meta_file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&meta)?;
            meta_file.set_len(META_BYTES)?;
            meta_file.write_all(&[0u8; 4096])?;
            meta_file.sync_all()?;
        }
        let dev = match dm::status(name)? {
            Some(status) => status.dev,
            None => {
                let data_loop = loopdev::find_or_attach(&data)?;
                let meta_loop = loopdev::find_or_attach(&meta)?;
                let data_sectors = sectors(&data_loop.path())?;
                dm::create(
                    name,
                    "thin-pool",
                    data_sectors,
                    &format!(
                        "{} {} {DATA_BLOCK_SECTORS} 0",
                        dev_name(meta_loop.dev),
                        dev_name(data_loop.dev)
                    ),
                )?
            }
        };
        ensure_node(&dm::node(name), dev)?;
        let thin_sectors = std::fs::metadata(&data)?.len() / SECTOR_BYTES;
        std::fs::write(dir.join("size"), format!("{thin_sectors}\n"))?;
        Ok(Self {
            dir,
            name: name.to_string(),
            dev,
            thin_sectors,
        })
    }

    /// Activates thin volume `thin` of the pool as `name` and returns its
    /// device node.
    pub fn activate(&self, name: &str, thin: u32) -> Result<PathBuf> {
        let dev = match dm::status(name)? {
            Some(status) => status.dev,
            None => dm::create(
                name,
                "thin",
                self.thin_sectors,
                &format!("{} {thin}", dev_name(self.dev)),
            )?,
        };
        let node = dm::node(name);
        ensure_node(&node, dev)?;
        Ok(node)
    }

    /// The pool's working volume, thin id 0, active as `name`; created
    /// empty the first time.
    pub fn volume(&self, name: &str) -> Result<PathBuf> {
        let created = self.dir.join("thin-0");
        if !created.exists() {
            dm::message(&self.name, "create_thin 0")?;
            File::create(&created)?;
        }
        self.activate(name, 0)
    }

    /// Takes a snapshot of the volume active as `volume` and returns its
    /// thin id. The volume is suspended meanwhile, which flushes what its
    /// file system wrote, and resumed whatever happens.
    pub fn freeze(&self, volume: &str) -> Result<u32> {
        let last_file = self.dir.join("next-thin");
        let last: u32 = match std::fs::read_to_string(&last_file) {
            Ok(text) => text
                .trim()
                .parse()
                .context("next-thin does not hold a number")?,
            Err(e) if e.kind() == ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        let next = last + 1;
        std::fs::write(&last_file, format!("{next}\n"))?;
        dm::suspend(volume)?;
        let _resume = Suspended(volume);
        dm::message(&self.name, &format!("create_snap {next} 0"))?;
        Ok(next)
    }

    /// Deletes the last snapshot handed out, which a producer killed between
    /// the freeze and the delete leaves in the pool. One already deleted is
    /// not an error.
    pub fn discard_pending(&self) -> Result<()> {
        match std::fs::read_to_string(self.dir.join("next-thin")) {
            Ok(text) => {
                let thin: u32 = text
                    .trim()
                    .parse()
                    .context("next-thin does not hold a number")?;
                if let Err(e) = self.delete(thin) {
                    eprintln!("snapshot {thin} was not in the pool: {e:#}");
                }
                Ok(())
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Deletes thin volume `thin`, whose device must be gone.
    pub fn delete(&self, thin: u32) -> Result<()> {
        dm::message(&self.name, &format!("delete {thin}"))
    }

    /// Removes the pool and the devices named in `devices` that sit on it,
    /// unbinds its loop devices and deletes its files: the volume and
    /// every snapshot are gone. The file systems on it must be unmounted.
    pub fn destroy(dir: &Path, name: &str, devices: &[&str]) -> Result<()> {
        for device in devices.iter().copied().chain([name]) {
            if !dm::remove(device)? {
                bail!("device-mapper device {device} is still in use");
            }
        }
        let dir = dir.join("pool");
        for file in ["data.img", "meta.img"] {
            let path = dir.join(file);
            if path.exists() {
                loopdev::detach(&path)?;
            }
        }
        for file in ["data.img", "meta.img", "size", "thin-0", "next-thin"] {
            match std::fs::remove_file(dir.join(file)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }
}

/// Removes the device-mapper device `name`; `Ok(false)` while it is open.
pub fn deactivate(name: &str) -> Result<bool> {
    dm::remove(name)
}

/// How many openers `name` has, `None` when it does not exist.
pub fn open_count(name: &str) -> Result<Option<i32>> {
    Ok(dm::status(name)?.map(|status| status.open_count))
}

/// Makes `device` an ext4 file system mounted at `mountpoint`, owned by
/// `owner`: formats it if it holds none and mounts it unless it is
/// mounted there already.
pub fn mount_volume(device: &Path, mountpoint: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    if !has_ext4(device)? {
        let status = Command::new("mkfs.ext4")
            .arg("-q")
            .arg(device)
            .status()
            .context("running mkfs.ext4")?;
        if !status.success() {
            bail!("mkfs.ext4 {} failed with {status}", device.display());
        }
    }
    let dev = std::fs::metadata(device)?.rdev();
    if mounted_dev(mountpoint)? != Some(dev) {
        mount(device, mountpoint, "ext4", 0, "")?;
    }
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::chown(mountpoint, Some(uid), Some(gid))?;
    }
    Ok(())
}

/// Binds the image file `file` read-only to a loop device that goes away
/// with the mount, and mounts its ext4 file system at `mountpoint` without
/// replaying its journal, as `mount -o loop,ro,noload` does.
pub fn mount_image(file: &Path, mountpoint: &Path) -> Result<()> {
    mount_bound(file, true, |device| {
        mount(device, mountpoint, "ext4", libc::MS_RDONLY, "noload")
    })
}

/// Binds `file` to a loop device, runs `mount_it` on it, and only then
/// makes the device unbind with that mount ([`loopdev::set_autoclear`]);
/// a failed mount unbinds it at once.
fn mount_bound(
    file: &Path,
    read_only: bool,
    mount_it: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let bound = loopdev::attach(file, read_only, false)?;
    if let Err(e) = mount_it(&bound.path()) {
        let _ = loopdev::detach(file);
        return Err(e);
    }
    loopdev::set_autoclear(&bound)
}

/// Binds the image file `file` read-write to a loop device that goes away
/// with the mount and mounts it at `mountpoint` for `owner`, formatting it
/// first when it holds no file system yet, as an empty sparse file does.
/// The file is checked and formatted before it is bound, so nothing but
/// the mount opens the device.
pub fn mount_image_rw(file: &Path, mountpoint: &Path, owner: (u32, u32)) -> Result<()> {
    if !has_ext4(file)? {
        let status = Command::new("mkfs.ext4")
            .args(["-q", "-F"])
            .arg(file)
            .status()
            .context("running mkfs.ext4")?;
        if !status.success() {
            bail!("mkfs.ext4 {} failed with {status}", file.display());
        }
    }
    mount_bound(file, false, |device| {
        mount(device, mountpoint, "ext4", 0, "")
    })?;
    std::os::unix::fs::chown(mountpoint, Some(owner.0), Some(owner.1))?;
    Ok(())
}

/// Whether a loop device is bound to `file`, as one is while a pod has the
/// image mounted.
pub fn image_in_use(file: &Path) -> Result<bool> {
    Ok(loopdev::find(file)?.is_some())
}

/// Parses a size such as `200G`, `512M` or `1048576`.
pub fn parse_size(text: &str) -> Result<u64> {
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => text.split_at(at),
        None => (text, ""),
    };
    let shift = match unit {
        "" => 0,
        "K" | "k" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => bail!("size {text} must end in K, M, G or T"),
    };
    let number: u64 = number
        .parse()
        .with_context(|| format!("size {text} has no number"))?;
    number
        .checked_mul(1 << shift)
        .with_context(|| format!("size {text} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_busy_for_a_moment_comes_off_once_free() {
        if unsafe { libc::geteuid() } != 0 || std::env::var_os("RBE_PRIVILEGED_TESTS").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = c_path(dir.path()).unwrap();
        let tmpfs = std::ffi::CString::new("tmpfs").unwrap();
        let mounted = unsafe {
            libc::mount(
                tmpfs.as_ptr(),
                target.as_ptr(),
                tmpfs.as_ptr(),
                0,
                std::ptr::null(),
            )
        };
        assert_eq!(mounted, 0, "{}", std::io::Error::last_os_error());
        let mut holder = Command::new("sleep")
            .arg("2")
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let started = Instant::now();
        unmount_when_free(dir.path(), Duration::from_secs(30)).unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1));
        holder.wait().unwrap();
    }

    #[test]
    fn only_a_busy_mount_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        assert!(unmount_when_free(dir.path(), Duration::from_secs(30)).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn device_numbers_split_and_join_as_the_kernel_encodes_them() {
        for (major, minor) in [(7, 0), (7, 300), (253, 4), (259, 1_048_575)] {
            assert_eq!(split_dev(join_dev(major, minor)), (major, minor));
        }
        assert_eq!(join_dev(253, 4), 0xfd04);
        assert_eq!(dev_name(join_dev(7, 300)), "7:300");
    }

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        assert_eq!(ioc(IOC_READ_WRITE, 0xfd, 7, 312), 0xc138_fd07);
        assert_eq!(ioc(IOC_READ, 0x12, 114, 8), 0x8008_1272);
        assert_eq!(ioc(IOC_READ_WRITE, b'X' as u64, 121, 24), 0xc018_5879);
    }

    #[test]
    fn the_last_mount_at_a_path_is_the_one_seen() {
        let mountinfo = "\
22 1 259:1 / / rw,relatime - ext4 /dev/root rw
40 22 253:4 / /home/podman/.cache rw,relatime - ext4 /dev/mapper/ferris-work rw
41 40 0:50 / /home/podman/.cache rw,relatime - overlay overlay rw,xino=off
42 22 7:3 / /var/lib/with\\040space ro - ext4 /dev/loop3 ro";
        assert_eq!(
            mounted_dev_in(mountinfo, Path::new("/home/podman/.cache")),
            Some(join_dev(0, 50))
        );
        assert_eq!(
            mounted_dev_in(mountinfo, Path::new("/var/lib/with space")),
            Some(join_dev(7, 3))
        );
        assert_eq!(mounted_dev_in(mountinfo, Path::new("/scratch")), None);
    }

    #[test]
    fn sizes_take_binary_units() {
        assert_eq!(parse_size("70G").unwrap(), 70 << 30);
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert!(parse_size("2GB").is_err());
        assert!(parse_size("G").is_err());
    }
}
