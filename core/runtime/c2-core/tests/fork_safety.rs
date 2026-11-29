#[cfg(unix)]
fn main() {
    use c2_core::{LifecycleError, Runtime, RuntimeOptions};
    use std::ffi::c_int;

    unsafe extern "C" {
        fn fork() -> c_int;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn alarm(seconds: u32) -> u32;
        fn _exit(status: c_int) -> !;
    }

    let runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let owner_pid = std::process::id();
    let child = unsafe { fork() };
    assert!(child >= 0);
    if child == 0 {
        unsafe { alarm(5) };
        let expected = LifecycleError::ForkedProcess(c2_config::ForkedProcessError {
            owner_pid,
            current_pid: std::process::id(),
        });
        let ok = runtime.ensure_active() == Err(expected.clone())
            && Runtime::new(RuntimeOptions::default()).err() == Some(expected);
        drop(runtime);
        unsafe { _exit(i32::from(!ok)) };
    }
    let mut status = 0;
    assert_eq!(unsafe { waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, 0);
    runtime.ensure_active().unwrap();
}

#[cfg(not(unix))]
fn main() {}
