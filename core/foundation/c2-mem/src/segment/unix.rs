//! POSIX shared memory region lifecycle.
//!
//! Provides `ShmRegion` — a raw memory-mapped POSIX SHM region
//! with no allocator attached.  The owner creates and unlinks;
//! non-owners open and detach on drop.

use std::ffi::CString;

/// A raw POSIX SHM region.
///
/// Owner process: `create()` → shm_open + ftruncate + mmap.
/// Remote process: `open()` → read-only shm_open + mmap.
/// Drop: munmap, and shm_unlink if owner.
pub struct ShmRegion {
    name: String,
    base: *mut u8,
    size: usize,
    is_owner: bool,
}

unsafe impl Send for ShmRegion {}
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    /// Create a new SHM region of exactly `size` bytes.
    ///
    /// The caller is responsible for any size rounding (e.g. page-align).
    pub fn create(name: &str, size: usize) -> Result<Self, String> {
        c2_config::ensure_owner_process().map_err(|error| error.to_string())?;
        if size == 0 || size > isize::MAX as usize {
            return Err("shared memory size must be between 1 and isize::MAX".to_string());
        }
        let c_name = CString::new(name).map_err(|e| e.to_string())?;

        unsafe {
            // An existing name belongs to another backing incarnation. Never
            // unlink or resize it while a peer may still hold that mapping.
            let fd = libc::shm_open(
                c_name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600,
            );
            if fd < 0 {
                return Err(format!(
                    "shm_open failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            if libc::ftruncate(fd, size as libc::off_t) < 0 {
                let err = std::io::Error::last_os_error();
                libc::close(fd);
                libc::shm_unlink(c_name.as_ptr());
                return Err(format!("ftruncate failed: {err}"));
            }

            let ptr = libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            libc::close(fd);

            if ptr == libc::MAP_FAILED {
                libc::shm_unlink(c_name.as_ptr());
                return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
            }

            Ok(Self {
                name: name.to_string(),
                base: ptr as *mut u8,
                size,
                is_owner: true,
            })
        }
    }

    /// Open an existing SHM region created by another process, read-only.
    ///
    /// Validates that the actual SHM file is at least `expected_size` bytes
    /// to prevent SIGBUS on access.
    pub fn open(name: &str, expected_size: usize) -> Result<Self, String> {
        if expected_size == 0 || expected_size > isize::MAX as usize {
            return Err("shared memory size must be between 1 and isize::MAX".to_string());
        }
        let c_name = CString::new(name).map_err(|e| e.to_string())?;

        unsafe {
            let fd = libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0);
            if fd < 0 {
                return Err(format!(
                    "shm_open failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let mut stat: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut stat) < 0 {
                let err = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(format!("fstat failed: {err}"));
            }
            let actual_size = match usize::try_from(stat.st_size) {
                Ok(size) if size > 0 && size <= isize::MAX as usize => size,
                _ => {
                    libc::close(fd);
                    return Err("shared memory backing has an invalid size".to_string());
                }
            };

            if actual_size < expected_size {
                libc::close(fd);
                return Err(format!(
                    "SHM region too small: actual {} < expected {}",
                    actual_size, expected_size
                ));
            }
            let map_size = actual_size;

            let ptr = libc::mmap(
                std::ptr::null_mut(),
                map_size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            );
            libc::close(fd);

            if ptr == libc::MAP_FAILED {
                return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
            }

            Ok(Self {
                name: name.to_string(),
                base: ptr as *mut u8,
                size: map_size,
                is_owner: false,
            })
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Raw mapping address. Only the owner may write through this pointer;
    /// `open()` returns an OS-enforced read-only view.
    pub fn base_ptr(&self) -> *mut u8 {
        self.base
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn is_owner(&self) -> bool {
        self.is_owner
    }
}

impl Drop for ShmRegion {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base as *mut libc::c_void, self.size);
            if self.is_owner
                && !c2_config::is_forked_child()
                && let Ok(c_name) = CString::new(self.name.as_str())
            {
                libc::shm_unlink(c_name.as_ptr());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_and_open() {
        let name = format!("/c2test_{}", std::process::id());
        let size = 4096;

        let owner = ShmRegion::create(&name, size).unwrap();
        assert_eq!(owner.size(), size);
        assert!(owner.is_owner());

        // Write some data
        unsafe {
            *owner.base_ptr() = 0x42;
        }

        let reader = ShmRegion::open(&name, size).unwrap();
        assert!(!reader.is_owner());
        assert!(reader.size() >= size);

        // Read back
        unsafe {
            assert_eq!(*reader.base_ptr(), 0x42);
        }

        drop(reader);
        drop(owner); // unlinks
    }

    #[test]
    fn test_open_nonexistent_fails() {
        let result = ShmRegion::open("/c2test_nonexistent_12345", 4096);
        assert!(result.is_err());
    }

    #[test]
    fn duplicate_create_preserves_existing_mapping() {
        let name = format!("/c2dup_{}", std::process::id());
        let owner = ShmRegion::create(&name, 4096).unwrap();
        unsafe { *owner.base_ptr() = 0x42 };
        assert!(ShmRegion::create(&name, 8192).is_err());
        let reader = ShmRegion::open(&name, 4096).unwrap();
        assert!(reader.size() >= 4096);
        assert_eq!(unsafe { *reader.base_ptr() }, 0x42);
    }

    #[test]
    fn open_validates_full_backing_size() {
        let name = format!("/c2full_{}", std::process::id());
        let owner = ShmRegion::create(&name, 3 * 4096).unwrap();
        unsafe { *owner.base_ptr().add(2 * 4096) = 0x63 };
        let reader = ShmRegion::open(&name, 4096).unwrap();
        assert!(reader.size() >= 3 * 4096);
        assert_eq!(unsafe { *reader.base_ptr().add(2 * 4096) }, 0x63);
        assert!(ShmRegion::open(&name, reader.size() + 1).is_err());
    }

    #[test]
    fn invalid_size_fails_before_creating_backing() {
        let name = format!("/c2zero_{}", std::process::id());
        assert!(ShmRegion::create(&name, 0).is_err());
        assert!(ShmRegion::open(&name, 1).is_err());
    }

    #[test]
    fn peer_mapping_rejects_writes_in_child_process() {
        let name = format!("/c2readonly_{}", std::process::id());
        let owner = ShmRegion::create(&name, 4096).unwrap();
        unsafe { *owner.base_ptr() = 0x42 };
        let peer = ShmRegion::open(&name, 4096).unwrap();

        // The expected fault must not take down the test runner or leave a core dump.
        let child = unsafe { libc::fork() };
        assert!(
            child >= 0,
            "fork failed: {}",
            std::io::Error::last_os_error()
        );
        if child == 0 {
            let no_core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            unsafe {
                libc::setrlimit(libc::RLIMIT_CORE, &no_core);
                std::ptr::write_volatile(peer.base_ptr(), 0x77);
                libc::_exit(0);
            }
        }

        let mut status = 0;
        loop {
            let waited = unsafe { libc::waitpid(child, &mut status, 0) };
            if waited == child {
                break;
            }
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EINTR)
            );
        }
        assert!(libc::WIFSIGNALED(status));
        assert!(matches!(
            libc::WTERMSIG(status),
            libc::SIGSEGV | libc::SIGBUS
        ));
        assert_eq!(unsafe { *owner.base_ptr() }, 0x42);
    }
}
