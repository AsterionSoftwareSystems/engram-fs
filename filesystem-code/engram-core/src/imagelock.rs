//! The `<image>.lock` sidecar, shared by the FUSE mount and engramctl.
//!
//! One protocol for both binaries (t-2153, Jim's review of PR #10):
//!
//! * The holder keeps `flock(LOCK_EX)` on the lock file for as long as it
//!   holds the image. Whether the image is held is whether that flock is
//!   taken, so a lock whose holder died is free the moment the kernel closes
//!   its descriptor. Taking over a stale lock is taking the flock: there is
//!   no check-then-delete, and exactly one contender can win.
//! * The file still carries the holder's decimal PID on line 1, and
//!   [`FLOCK_MARK`] on line 2. A marked file whose flock is free is stale
//!   even if its PID is alive again (reused after a crash). Line 1 is kept for
//!   people, for `engramctl status`, and for builds older than this one,
//!   which only read the PID. An unmarked flock-free file with a live
//!   PID is therefore still held (an older build's lock), and an empty one younger
//!   than [`EMPTY_GRACE`] is still being published. Both count as busy.
//!   A file with content that is not a PID is stale, as before.
//! * Release removes the file while the flock is still held. A contender
//!   that opened the old file before the removal and then gets its flock
//!   sees that the path no longer names that file, and starts over.
//!
//! flock works on vfat and exFAT: those filesystems have no flock method of
//! their own, so the kernel's generic local locks apply. The earlier
//! hard-link scheme failed there. Where flock is not supported at all (some
//! network and FUSE filesystems), a lock we create ourselves with O_EXCL is
//! still ours, but a stale one is not taken over automatically: the error
//! names the file to remove. Refusing there is preferred to two writers.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long an empty or unparsable flock-free lock file counts as being
/// published by an older build, before it counts as abandoned.
pub const EMPTY_GRACE: Duration = Duration::from_secs(10);

/// `<image>.lock`.
pub fn lock_path(image_path: &str) -> PathBuf {
    PathBuf::from(format!("{}.lock", image_path))
}

/// What a reader can tell about the lock without taking it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Probe {
    /// No lock file.
    Unlocked,
    /// Held. The PID is 0 when the file does not name one yet.
    Held(u32),
    /// A lock file nobody holds; the PID it names (0 if none).
    Stale(u32),
}

/// Why [`acquire`] did not take the lock.
#[derive(Debug)]
pub enum AcquireError {
    /// Another holder has it. The PID is 0 when the file does not name one.
    Busy(u32),
    /// A stale lock on a filesystem without flock, left for a person.
    StaleNoFlock(u32, PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireError::Busy(0) => write!(f, "the image lock is held by another process"),
            AcquireError::Busy(pid) => write!(f, "the image lock is held by live PID {}", pid),
            AcquireError::StaleNoFlock(pid, p) => write!(f,
                "the lock file {:?} names PID {}, which is gone, but this filesystem has no \
                 flock, so it is not taken over automatically. Remove it if no engram \
                 process uses the image.", p, pid),
            AcquireError::Io(e) => write!(f, "{}", e),
        }
    }
}

/// A held image lock. Dropping it removes the file, then releases the flock.
#[derive(Debug)]
pub struct ImageLock {
    file: Option<File>,
    path: PathBuf,
}

impl ImageLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Release now (the same as dropping it).
    pub fn release(mut self) {
        self.release_inner();
    }
    fn release_inner(&mut self) {
        if let Some(f) = self.file.take() {
            // Only remove the path if it is still our file.
            if same_file(&f, &self.path) {
                let _ = std::fs::remove_file(&self.path);
            }
            drop(f);
        }
    }
}

impl Drop for ImageLock {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn same_file(f: &File, path: &Path) -> bool {
    match (f.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

enum Flock { Taken, Busy, Unsupported }

fn try_flock(f: &File, op: libc::c_int) -> std::io::Result<Flock> {
    // SAFETY: flock on a descriptor we own.
    let rc = unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Flock::Taken);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EWOULDBLOCK) => Ok(Flock::Busy),
        Some(libc::ENOLCK) | Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) | Some(libc::EINVAL) =>
            Ok(Flock::Unsupported),
        _ => Err(e),
    }
}

/// The file is empty: nothing was written to it yet.
fn is_empty(f: &File) -> bool {
    f.metadata().map_or(false, |m| m.len() == 0)
}

/// Line 2 of a lock written by this protocol. Older builds parse line 1
/// only, so they still see the PID.
pub const FLOCK_MARK: &str = "flock";

fn read_lines(f: &mut File) -> Option<String> {
    let mut s = String::new();
    f.seek(SeekFrom::Start(0)).ok()?;
    Read::by_ref(f).take(64).read_to_string(&mut s).ok()?;
    Some(s)
}

fn read_pid(f: &mut File) -> Option<u32> {
    read_lines(f)?.lines().next()?.trim().parse().ok()
}

/// Written by a holder that kept a flock: its flock, not its PID, decides.
fn flock_marked(f: &mut File) -> bool {
    read_lines(f).map_or(false, |s| s.lines().nth(1).map(str::trim) == Some(FLOCK_MARK))
}

/// `kill(pid, 0)`: alive, or alive but another user's (EPERM).
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 performs the existence and permission check only.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn young(f: &File) -> bool {
    f.metadata().ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map_or(true, |age| age < EMPTY_GRACE)
}

/// What a flock-free lock file means: held by an older build, or stale.
fn judge_unflocked(f: &mut File) -> Probe {
    // A lock from this protocol whose flock is free is stale, whatever its
    // PID: after a crash that PID may have been reused by an unrelated
    // process, which used to keep the lock "held" (Jim's re-check).
    if flock_marked(f) {
        return Probe::Stale(read_pid(f).unwrap_or(0));
    }
    match read_pid(f) {
        Some(pid) if pid_alive(pid) => Probe::Held(pid),
        Some(pid) => Probe::Stale(pid),
        None if is_empty(f) && young(f) => Probe::Held(0),
        None => Probe::Stale(0),
    }
}

fn open_existing(path: &Path, write: bool) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)
}

/// Read the lock's state. Takes a shared flock for an instant if the file is
/// free, so a contender's exclusive attempt at that instant sees it busy;
/// that contender reports busy, which is the safe direction.
pub fn probe(image_path: &str) -> Probe {
    let path = lock_path(image_path);
    let mut f = match open_existing(&path, false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Probe::Unlocked,
        // A lock file we cannot open is not ours to judge: held.
        Err(_) => return Probe::Held(0),
    };
    match try_flock(&f, libc::LOCK_SH) {
        Ok(Flock::Busy) => Probe::Held(read_pid(&mut f).unwrap_or(0)),
        Ok(Flock::Taken) => {
            let p = judge_unflocked(&mut f);
            // SAFETY: releasing the shared flock taken just above.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
            p
        }
        Ok(Flock::Unsupported) | Err(_) => judge_unflocked(&mut f),
    }
}

/// Take the lock. On success also returns the PID of the stale lock taken
/// over (the previous holder ended without releasing it), if there was one.
pub fn acquire(image_path: &str) -> Result<(ImageLock, Option<u32>), AcquireError> {
    let path = lock_path(image_path);
    for _ in 0..16 {
        let (mut f, created) = match OpenOptions::new().read(true).write(true).create_new(true)
            .mode(0o644).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&path)
        {
            Ok(f) => (f, true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match open_existing(&path, true) {
                Ok(f) => (f, false),
                // Released between the two opens: start over.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(AcquireError::Io(e)),
            },
            Err(e) => return Err(AcquireError::Io(e)),
        };
        // A file we just created can be opened by a contender before we
        // flock it. That contender finds it empty and young, backs off and
        // drops its flock, so a short retry is enough; it never takes it.
        let mut got = try_flock(&f, libc::LOCK_EX).map_err(AcquireError::Io)?;
        if created {
            for _ in 0..200 {
                if !matches!(got, Flock::Busy) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
                got = try_flock(&f, libc::LOCK_EX).map_err(AcquireError::Io)?;
            }
        }
        let stale = match got {
            Flock::Busy => return Err(AcquireError::Busy(read_pid(&mut f).unwrap_or(0))),
            Flock::Unsupported if created => None,
            Flock::Unsupported => match judge_unflocked(&mut f) {
                Probe::Stale(pid) => return Err(AcquireError::StaleNoFlock(pid, path)),
                Probe::Held(pid) => return Err(AcquireError::Busy(pid)),
                Probe::Unlocked => unreachable!(),
            },
            Flock::Taken => {
                // The holder we waited on may have removed the file we hold;
                // a newer lock may already sit at the path.
                if !same_file(&f, &path) {
                    continue;
                }
                if created {
                    None
                } else {
                    match judge_unflocked(&mut f) {
                        // An older build's live lock, or one it is still
                        // writing. Not ours: leave it as it is.
                        Probe::Held(pid) => return Err(AcquireError::Busy(pid)),
                        Probe::Stale(pid) => Some(pid),
                        Probe::Unlocked => unreachable!(),
                    }
                }
            }
        };
        f.set_len(0).map_err(AcquireError::Io)?;
        f.seek(SeekFrom::Start(0)).map_err(AcquireError::Io)?;
        f.write_all(format!("{}\n{}\n", std::process::id(), FLOCK_MARK).as_bytes()).map_err(AcquireError::Io)?;
        return Ok((ImageLock { file: Some(f), path }, stale));
    }
    Err(AcquireError::Busy(0))
}
