//! Whether a marker of possible use (a socket, a `*.pid` or `*.lock` file) is in use right now.
//!
//! The markers `not_live` looks for are routinely left behind: a test server that exited
//! leaves its socket, pid file, and lock files in its temporary directory, which then never
//! counted as unused, however old. A marker counts as live only if it was touched recently, or
//! if checking it shows something still uses it:
//!
//! * a socket that a connection is accepted on (refused: nobody listens),
//! * a pid file naming a running process,
//! * a lock file someone holds a lock on (`fcntl` or `flock`).
//!
//! Anything that cannot be checked (FIFOs, devices, unreadable files, other platforms) counts
//! as live. Results are cached for [`CACHE_TTL`], so reclassifying a temporary directory does
//! not reconnect to every server in it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use bclean_tree::EntryKind;

/// A marker modified this recently counts as live without checking: a lock file whose mere
/// existence is the lock, or a server still starting.
const RECENT: Duration = Duration::from_secs(3_600);

/// How long a check's answer is reused.
const CACHE_TTL: Duration = Duration::from_secs(300);

/// Cached answers beyond this are dropped all at once.
const CACHE_MAX: usize = 100_000;

static CACHE: Mutex<BTreeMap<PathBuf, (Instant, bool)>> = Mutex::new(BTreeMap::new());

/// Whether the marker at `path` (of `kind`, as listed) is in use.
pub fn in_use(path: &Path, kind: EntryKind) -> bool {
    let now = Instant::now();
    if let Ok(cache) = CACHE.lock()
        && let Some((at, live)) = cache.get(path)
        && now.duration_since(*at) < CACHE_TTL
    {
        return *live;
    }
    let live = check(path, kind);
    if let Ok(mut cache) = CACHE.lock() {
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (now, live));
    }
    live
}

fn check(path: &Path, kind: EntryKind) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        // Gone: not in use.
        return false;
    };
    let recent = meta
        .modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_none_or(|age| age < RECENT);
    if recent {
        return true;
    }
    platform::check(path, kind, &meta)
}

#[cfg(unix)]
mod platform {
    use std::fs::{File, Metadata};
    use std::io::{ErrorKind, Read as _};
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    use bclean_tree::EntryKind;
    use rustix::fs::{FlockOperation, fcntl_lock, flock};
    use rustix::process::{Pid, test_kill_process};

    /// Longest socket path `connect` takes (`sun_path` is 104 bytes on macOS, 108 on Linux).
    const SUN_PATH_MAX: usize = 100;

    pub fn check(path: &Path, kind: EntryKind, meta: &Metadata) -> bool {
        let file_type = meta.file_type();
        if file_type.is_socket() {
            return socket_live(path);
        }
        if kind != EntryKind::File || !file_type.is_file() {
            // FIFOs, devices, directories named like markers: cannot tell.
            return true;
        }
        if let Some(pid) = read_pid(path) {
            return process_live(pid);
        }
        lock_held(path)
    }

    fn socket_live(path: &Path) -> bool {
        let connect = |p: &Path| match UnixStream::connect(p) {
            Ok(_) => Some(true),
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                Some(false)
            }
            Err(_) => None,
        };
        if path.as_os_str().len() <= SUN_PATH_MAX {
            return connect(path).unwrap_or(true);
        }
        // Too long to connect to directly: through a short symlink to it.
        let alias = std::env::temp_dir().join(format!(
            "bclean-sock-{}-{}",
            std::process::id(),
            ALIAS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if alias.as_os_str().len() > SUN_PATH_MAX
            || std::os::unix::fs::symlink(path, &alias).is_err()
        {
            return true;
        }
        let live = connect(&alias).unwrap_or(true);
        let _ = std::fs::remove_file(&alias);
        live
    }

    static ALIAS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The process id a pid file holds (its first word), if it holds one.
    fn read_pid(path: &Path) -> Option<i32> {
        let mut buf = [0_u8; 32];
        let n = File::open(path).ok()?.read(&mut buf).ok()?;
        let text = std::str::from_utf8(&buf[..n]).ok()?;
        text.split_whitespace()
            .next()?
            .parse()
            .ok()
            .filter(|&p| p > 0)
    }

    fn process_live(pid: i32) -> bool {
        let Some(pid) = Pid::from_raw(pid) else {
            return true;
        };
        match test_kill_process(pid) {
            Ok(()) => true,
            Err(e) => e != rustix::io::Errno::SRCH,
        }
    }

    /// Whether anyone holds a lock on the file (or it cannot be checked).
    fn lock_held(path: &Path) -> bool {
        let Ok(file) = File::open(path) else {
            return true;
        };
        // A shared lock of each kind, taken without waiting (and released when the file is
        // closed), shows that nobody holds an exclusive one: `fcntl` and `flock` locks are
        // separate on Linux. (`F_GETLK` would avoid taking one, but reports `flock` holders on
        // macOS with an invalid pid.)
        fcntl_lock(&file, FlockOperation::NonBlockingLockShared).is_err()
            || flock(&file, FlockOperation::NonBlockingLockShared).is_err()
    }
}

#[cfg(not(unix))]
mod platform {
    use std::fs::Metadata;
    use std::path::Path;

    use bclean_tree::EntryKind;

    pub const fn check(_path: &Path, _kind: EntryKind, _meta: &Metadata) -> bool {
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use filetime::{FileTime, set_symlink_file_times};

    fn age(path: &Path) {
        let old = FileTime::from_unix_time(1_000_000_000, 0);
        set_symlink_file_times(path, old, old).unwrap();
    }

    #[test]
    fn left_behind_markers_are_not_live() {
        let dir = tempfile::tempdir().unwrap();
        let dead_pid = dir.path().join("server.pid");
        // Pids are far below this on macOS and Linux.
        std::fs::write(&dead_pid, "999999999\n").unwrap();
        let own_pid = dir.path().join("own.pid");
        std::fs::write(&own_pid, std::process::id().to_string()).unwrap();
        let free_lock = dir.path().join("free.lock");
        std::fs::write(&free_lock, "").unwrap();
        let held_lock = dir.path().join("held.lock");
        std::fs::write(&held_lock, "").unwrap();
        let socket_path = dir.path().join("server.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        let stale_socket = dir.path().join("stale.sock");
        drop(std::os::unix::net::UnixListener::bind(&stale_socket).unwrap());
        let fresh = dir.path().join("fresh.lock");
        std::fs::write(&fresh, "").unwrap();
        for p in [
            &dead_pid,
            &own_pid,
            &free_lock,
            &held_lock,
            &socket_path,
            &stale_socket,
        ] {
            age(p);
        }
        let held = std::fs::File::open(&held_lock).unwrap();
        held.lock().unwrap();

        assert!(!check(&dead_pid, EntryKind::File));
        assert!(check(&own_pid, EntryKind::File));
        assert!(!check(&free_lock, EntryKind::File));
        assert!(check(&held_lock, EntryKind::File));
        assert!(check(&socket_path, EntryKind::Other), "someone listens");
        assert!(!check(&stale_socket, EntryKind::Other));
        assert!(check(&fresh, EntryKind::File), "touched recently");
        assert!(!check(&dir.path().join("gone.lock"), EntryKind::File));
        drop(listener);
    }
}
