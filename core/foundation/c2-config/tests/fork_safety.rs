#[cfg(unix)]
fn main() {
    use c2_config::{ForkedProcessError, ensure_owner_process, is_forked_child};

    assert!(!is_forked_child());
    let unbound_child = unsafe { libc::fork() };
    assert!(unbound_child >= 0);
    if unbound_child == 0 {
        let ok = !is_forked_child() && ensure_owner_process().is_ok();
        unsafe { libc::_exit(i32::from(!ok)) };
    }
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(unbound_child, &mut status, 0) },
        unbound_child
    );
    assert_eq!(status, 0);

    let owner_pid = std::process::id();
    assert_eq!(ensure_owner_process(), Ok(()));
    assert_eq!(ensure_owner_process(), Ok(()));
    assert!(!is_forked_child());

    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        let expected = ForkedProcessError {
            owner_pid,
            current_pid: std::process::id(),
        };
        let ok = is_forked_child() && ensure_owner_process() == Err(expected);
        unsafe { libc::_exit(i32::from(!ok)) };
    }
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, 0);
}

#[cfg(not(unix))]
fn main() {}
