#[cfg(unix)]
fn main() {
    use c2_config::LocalEndpointContext;
    use c2_local::{EndpointReapResult, LocalListener};
    use std::fs::{self, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = LocalEndpointContext::with_unix_root(root.path())
        .unwrap()
        .endpoint("ipc://fork-regression")
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let mut listener = LocalListener::bind(&endpoint).unwrap();

    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        unsafe { libc::alarm(5) };
        drop(listener);
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, 0);
    let lease_path = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "lease"))
        .expect("parent's lease remains named");
    let independent = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lease_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(independent.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let dir_probe = fs::File::open(root.path()).unwrap();
    assert_eq!(
        unsafe { libc::flock(dir_probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let client = UnixStream::connect(Path::new(endpoint.os_name())).unwrap();
    let accepted = runtime.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await
    });
    drop(
        accepted
            .expect("parent reactor still accepts connections")
            .unwrap(),
    );
    drop(client);

    assert!(matches!(listener.close(), EndpointReapResult::Reaped));
    assert_eq!(
        unsafe { libc::flock(dir_probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    drop(dir_probe);
    let rebound = LocalListener::bind(&endpoint).expect("parent retired the original endpoint");
    assert!(matches!(rebound.close(), EndpointReapResult::Reaped));
}

#[cfg(not(unix))]
fn main() {}
