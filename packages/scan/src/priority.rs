//! Background scheduling for the calling thread.
//!
//! Index maintenance nobody is waiting for (reconciling lost change history, re-measuring
//! summarized directories) should use idle resources, not compete with foreground work. A
//! process-wide nice value barely matters on macOS, where scheduling follows the thread's
//! quality-of-service band, so these threads are moved to the background band explicitly:
//!
//! * macOS: `setpriority(PRIO_DARWIN_THREAD, PRIO_DARWIN_BG)`: lowest CPU priority, efficiency
//!   cores on Apple silicon, and throttled disk I/O
//! * Windows: `THREAD_MODE_BACKGROUND_BEGIN`: low CPU, I/O, and memory priority
//! * Linux: `SCHED_BATCH` (reverting a raised nice value needs privileges, so the nice value
//!   is left alone; the daemon already runs at nice 10)
//!
//! Each change is undone when the returned [`Background`] guard drops, so the guard is safe on
//! pooled threads (tokio's blocking pool). Guards nest: only the outermost one switches.

use std::cell::Cell;
use std::marker::PhantomData;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Keeps the calling thread at background priority until dropped (see the module docs).
///
/// Not `Send`: it must drop on the thread that created it.
#[must_use = "the thread returns to normal priority when the guard drops"]
#[derive(Debug)]
pub struct Background {
    /// Whether this guard switched the thread (the outermost one that succeeded).
    switched: bool,
    _not_send: PhantomData<*const ()>,
}

impl Background {
    /// Moves the calling thread to background priority (a no-op where unsupported or when the
    /// OS refuses).
    pub fn enter() -> Self {
        let outermost = DEPTH.with(|d| {
            let depth = d.get();
            d.set(depth + 1);
            depth == 0
        });
        Self {
            switched: outermost && imp::enter(),
            _not_send: PhantomData,
        }
    }

    /// Like [`Background::enter`] when `enabled`, else a guard that does nothing.
    pub fn enter_if(enabled: bool) -> Option<Self> {
        enabled.then(Self::enter)
    }

    /// Whether the calling thread is inside a [`Background`] guard.
    #[must_use]
    pub fn is_active() -> bool {
        DEPTH.with(|d| d.get() > 0)
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        if self.switched {
            imp::leave();
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub fn enter() -> bool {
        // SAFETY: setpriority takes plain integers; `who = 0` with PRIO_DARWIN_THREAD is the
        // calling thread.
        unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) == 0 }
    }

    pub fn leave() {
        // SAFETY: as above; priority 0 takes the thread out of the background band.
        unsafe {
            libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, 0);
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::Cell;

    thread_local! {
        static PREVIOUS: Cell<libc::c_int> = const { Cell::new(libc::SCHED_OTHER) };
    }

    pub fn enter() -> bool {
        // SAFETY: sched_getscheduler(0) queries the calling thread and touches no memory.
        let policy = unsafe { libc::sched_getscheduler(0) };
        // Only the normal policy is relaxed; real-time or idle threads are left alone.
        if policy != libc::SCHED_OTHER {
            return false;
        }
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: `param` is a valid sched_param for the duration of the call; pid 0 is the
        // calling thread.
        let ok = unsafe { libc::sched_setscheduler(0, libc::SCHED_BATCH, &raw const param) } == 0;
        if ok {
            PREVIOUS.with(|p| p.set(policy));
        }
        ok
    }

    pub fn leave() {
        let param = libc::sched_param { sched_priority: 0 };
        let policy = PREVIOUS.with(Cell::get);
        // SAFETY: as in `enter`; switching between normal policies needs no privileges.
        unsafe {
            libc::sched_setscheduler(0, policy, &raw const param);
        }
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_MODE_BACKGROUND_END,
    };

    pub fn enter() -> bool {
        // SAFETY: GetCurrentThread returns a pseudo handle for the calling thread, which is
        // the only thread the background mode may be set on.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 }
    }

    pub fn leave() {
        // SAFETY: as above; ends the background mode this thread began.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    pub const fn enter() -> bool {
        false
    }

    pub const fn leave() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_nest_and_restore() {
        assert!(!Background::is_active());
        {
            let _outer = Background::enter();
            assert!(Background::is_active());
            {
                let _inner = Background::enter();
                assert!(Background::is_active());
            }
            assert!(Background::is_active());
        }
        assert!(!Background::is_active());
        assert!(Background::enter_if(false).is_none());
        assert!(!Background::is_active());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_thread_enters_and_leaves_the_background_band() {
        // SAFETY: getpriority takes plain integers; `who = 0` is the calling thread.
        let current = || unsafe { libc::getpriority(libc::PRIO_DARWIN_THREAD, 0) };
        assert_eq!(current(), 0);
        let guard = Background::enter();
        assert_eq!(current(), 1);
        drop(guard);
        assert_eq!(current(), 0);
    }
}
