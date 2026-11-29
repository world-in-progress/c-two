//! Ownership of the process-local C-Two runtime and native resources.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};

static OWNER_PID: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForkedProcessError {
    pub owner_pid: u32,
    pub current_pid: u32,
}

impl fmt::Display for ForkedProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "C-Two runtime belongs to parent process {} and cannot be used in forked child process {}. Use spawn, fork before initializing C-Two, or exec after fork.",
            self.owner_pid, self.current_pid
        )
    }
}

impl std::error::Error for ForkedProcessError {}

/// Bind C-Two to the current process on first activation.
pub fn ensure_owner_process() -> Result<(), ForkedProcessError> {
    let current_pid = std::process::id();
    let mut owner_pid = OWNER_PID.load(Ordering::Relaxed);
    if owner_pid == 0 {
        match OWNER_PID.compare_exchange(0, current_pid, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(()),
            Err(existing) => owner_pid = existing,
        }
    }
    if owner_pid == current_pid {
        Ok(())
    } else {
        Err(ForkedProcessError {
            owner_pid,
            current_pid,
        })
    }
}

/// Check inheritance without binding the PID during observation or teardown.
pub fn is_forked_child() -> bool {
    let owner_pid = OWNER_PID.load(Ordering::Relaxed);
    owner_pid != 0 && owner_pid != std::process::id()
}
