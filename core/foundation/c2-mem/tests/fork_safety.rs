#[cfg(unix)]
fn main() {
    use c2_mem::ShmRegion;
    use std::ffi::CString;

    let name = format!("/c2fork_{}", std::process::id());
    let owner = ShmRegion::create(&name, 4096).unwrap();
    unsafe { owner.base_ptr().write(0xab) };

    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        unsafe { libc::alarm(5) };
        drop(owner);
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, 0);
    let peer = ShmRegion::open(&name, 4096).expect("parent's shared memory still opens by name");
    assert_eq!(unsafe { peer.base_ptr().read() }, 0xab);
    drop(peer);
    drop(owner);

    let name = CString::new(name).unwrap();
    assert_eq!(
        unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[cfg(not(unix))]
fn main() {}
