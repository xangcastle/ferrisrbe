//! Reading what an action left in its execution root without following a
//! symlink anywhere on the way.
//!
//! The worker reads outputs with its own view of the filesystem while
//! processes of the action may still run (when its cgroup could not be
//! killed) and own the files. Checking a path and opening it by name leaves
//! a window to swap a directory or file for a symlink in between. Here every
//! step opens one name relative to the directory opened before it, with
//! `O_NOFOLLOW`, so a symlink on the way is an error and never crossed.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path};

/// Room for the first read of a symlink, enough for most targets.
const READ_LINK_START: usize = 256;

/// An open directory of an execution root.
#[derive(Debug)]
pub struct Dir {
    fd: OwnedFd,
}

/// What a name inside a [`Dir`] is, without following it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// A FIFO, socket or device, which is never read.
    Other,
}

/// Which file a name led to when it was hashed, so a later open can tell it
/// still leads to the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    dev: u64,
    ino: u64,
}

/// A regular file opened beneath a [`Dir`].
#[derive(Debug)]
pub struct OpenFile {
    pub file: File,
    pub identity: Identity,
    pub len: u64,
    pub executable: bool,
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn fstat(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    cvt(unsafe { libc::fstat(fd, stat.as_mut_ptr()) })?;
    Ok(unsafe { stat.assume_init() })
}

fn kind_of(mode: libc::mode_t) -> Kind {
    match mode & libc::S_IFMT {
        libc::S_IFREG => Kind::File,
        libc::S_IFDIR => Kind::Dir,
        libc::S_IFLNK => Kind::Symlink,
        _ => Kind::Other,
    }
}

fn symlink_error(name: &OsStr) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is a symlink", Path::new(name).display()),
    )
}

impl Dir {
    /// Opens `path`, a directory the worker created, following it.
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let fd = cvt(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Opens the directory `relative` beneath this one. `relative` must be
    /// made of plain names; a symlink or a non-directory on the way is an
    /// error.
    pub fn open_dir(&self, relative: &Path) -> io::Result<Self> {
        let mut dir = Self {
            fd: self.fd.try_clone()?,
        };
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a relative path of plain names",
                ));
            };
            dir = dir.child(name)?;
        }
        Ok(dir)
    }

    /// The directory `name` of this one.
    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
        let c = c_name(name)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        match cvt(unsafe { libc::openat(self.fd.as_raw_fd(), c.as_ptr(), flags) }) {
            Ok(fd) => Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            }),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(symlink_error(name)),
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {
                if self.kind(name)? == Kind::Symlink {
                    Err(symlink_error(name))
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// What `name` is, without following it.
    pub fn kind(&self, name: &OsStr) -> io::Result<Kind> {
        let c = c_name(name)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        cvt(unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok(kind_of(unsafe { stat.assume_init() }.st_mode))
    }

    /// Opens the regular file `name`. A symlink, a directory or a FIFO is an
    /// error; a FIFO is opened without blocking so that it cannot stall the
    /// worker.
    pub fn open_file(&self, name: &OsStr) -> io::Result<OpenFile> {
        let c = c_name(name)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let fd = match cvt(unsafe { libc::openat(self.fd.as_raw_fd(), c.as_ptr(), flags) }) {
            Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(symlink_error(name)),
            Err(e) => return Err(e),
        };
        let stat = fstat(fd.as_raw_fd())?;
        if kind_of(stat.st_mode) != Kind::File {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", Path::new(name).display()),
            ));
        }
        cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_RDONLY) })?;
        Ok(OpenFile {
            file: File::from(fd),
            identity: Identity {
                dev: stat.st_dev as u64,
                ino: stat.st_ino as u64,
            },
            len: stat.st_size as u64,
            executable: stat.st_mode & 0o111 != 0,
        })
    }

    /// The whole content of the symlink `name`. `readlinkat` truncates
    /// without an error a target that fills the buffer, so a full buffer is
    /// read again with twice the room.
    pub fn read_link(&self, name: &OsStr) -> io::Result<OsString> {
        let c = c_name(name)?;
        let mut buffer = vec![0u8; READ_LINK_START];
        loop {
            let n = unsafe {
                libc::readlinkat(
                    self.fd.as_raw_fd(),
                    c.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if (n as usize) < buffer.len() {
                buffer.truncate(n as usize);
                return Ok(OsString::from_vec(buffer));
            }
            buffer.resize(buffer.len() * 2, 0);
        }
    }

    /// The names in this directory, `.` and `..` left out. It reads a fresh
    /// open of the directory, so each call lists it from the start.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let dot = c".";
        let fd = cvt(unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                dot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let stream = unsafe { libc::fdopendir(fd.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(fd);
        let mut names = Vec::new();
        let outcome = loop {
            unsafe { *libc_errno() = 0 };
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                let errno = unsafe { *libc_errno() };
                break if errno == 0 {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(errno))
                };
            }
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = name.to_bytes();
            if bytes != b"." && bytes != b".." {
                names.push(OsString::from_vec(bytes.to_vec()));
            }
        };
        unsafe { libc::closedir(stream) };
        outcome.map(|()| names)
    }
}

impl OpenFile {
    /// Whether this is still the file `identity` was taken from.
    pub fn is(&self, identity: Identity) -> bool {
        self.identity == identity
    }
}

#[cfg(target_os = "linux")]
unsafe fn libc_errno() -> *mut libc::c_int {
    libc::__errno_location()
}

#[cfg(not(target_os = "linux"))]
unsafe fn libc_errno() -> *mut libc::c_int {
    libc::__error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_symlink_longer_than_the_first_read_comes_back_whole() {
        let root = tempfile::tempdir().unwrap();
        let target = "segment/".repeat(READ_LINK_START / 8 * 3) + "end";
        std::os::unix::fs::symlink(&target, root.path().join("long")).unwrap();
        std::os::unix::fs::symlink("x".repeat(READ_LINK_START), root.path().join("exact")).unwrap();
        let dir = Dir::open(root.path()).unwrap();

        assert_eq!(dir.read_link(OsStr::new("long")).unwrap(), target.as_str());
        assert_eq!(
            dir.read_link(OsStr::new("exact")).unwrap().len(),
            READ_LINK_START
        );
    }

    #[test]
    fn a_symlink_on_the_way_or_at_the_end_is_never_crossed() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "another execution").unwrap();
        std::fs::create_dir(root.path().join("real")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("real/leak")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("real/file"))
            .unwrap();
        let dir = Dir::open(root.path()).unwrap();

        let crossed = dir.open_dir(Path::new("real/leak")).unwrap_err();
        assert!(crossed.to_string().contains("is a symlink"), "{crossed}");
        let real = dir.open_dir(Path::new("real")).unwrap();
        let opened = real.open_file(OsStr::new("file")).unwrap_err();
        assert!(opened.to_string().contains("is a symlink"), "{opened}");
        assert_eq!(real.kind(OsStr::new("leak")).unwrap(), Kind::Symlink);
        assert_eq!(
            real.read_link(OsStr::new("leak")).unwrap(),
            outside.path().as_os_str()
        );
        assert!(dir.open_dir(Path::new("../x")).is_err());
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let fifo = CString::new(root.path().join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let dir = Dir::open(root.path()).unwrap();

        let refused = dir.open_file(OsStr::new("fifo")).unwrap_err();
        assert!(
            refused.to_string().contains("not a regular file"),
            "{refused}"
        );
        assert_eq!(dir.kind(OsStr::new("fifo")).unwrap(), Kind::Other);
    }

    #[test]
    fn a_file_reopened_by_name_is_told_apart_from_the_one_hashed() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("out"), "first").unwrap();
        let dir = Dir::open(root.path()).unwrap();
        let mut first = dir.open_file(OsStr::new("out")).unwrap();
        let mut content = String::new();
        first.file.read_to_string(&mut content).unwrap();
        assert_eq!((content.as_str(), first.len), ("first", 5));

        assert!(dir.open_file(OsStr::new("out")).unwrap().is(first.identity));
        std::fs::remove_file(root.path().join("out")).unwrap();
        std::fs::write(root.path().join("out"), "second").unwrap();
        assert!(!dir.open_file(OsStr::new("out")).unwrap().is(first.identity));
    }

    #[test]
    fn names_lists_a_directory_through_its_descriptor() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), "").unwrap();
        std::fs::create_dir(root.path().join("b")).unwrap();
        let mut names = Dir::open(root.path()).unwrap().names().unwrap();
        names.sort();
        assert_eq!(names, vec![OsString::from("a"), OsString::from("b")]);
    }
}
