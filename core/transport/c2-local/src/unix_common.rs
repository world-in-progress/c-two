//! Verified Unix directory, identity and descriptor-relative socket tools.
use crate::{EndpointReapResult, EndpointUnverifiedReason, UnixSocketIdentity};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
#[cfg(test)]
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
pub(crate) mod fault {
    use std::cell::{Cell, RefCell};
    use std::fs::File;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Failure {
        /// `fchmodat` on the freshly bound socket fails.
        SocketPermissions,
        SocketPermissionsWithDuplicate,
        LeaseAfterLock,
        GateAfterLock,
        GateFstat,
        GateEntryStat,
        GateFenceStat,
        DirectoryPathStat,
        SweepFinalDirectoryStat,
        PinnedDirectoryStat,
        PinnedDirectoryValidate,
        ReapAfterLeaseLock,
        ReapAfterLeaseLockThenFinalStat,
        LeaseAfterReplacement,
        LeaseAfterGateReplacement,
        /// Permission failure after replacement must preserve the foreign entry.
        SocketPermissionsAfterReplacement,
        /// Read-back reports a mode other than 0600.
        SocketModeMismatch,
        /// listen fails after permissions have been verified.
        Listen,
        ListenAfterReplacement,
        /// Observe the real socket immediately before listen in a child process.
        BeforeListen,
        /// A managed-v2 owner record write fails outright.
        ManagedRecordWrite,
        /// The managed socket entry is replaced by a foreign object before the
        /// owner record is written.
        ManagedRecordWriteAfterReplacement,
        VerifyLeaseFstat,
        VerifyLeaseStat,
        FinalLeaseStat,
        SocketPermissionsThenFinalLeaseStat,
        ReadLeaseStat,
        ReadLeaseOpen,
        ReadLeaseRecord,
        MissingLeaseSocketStat,
        InspectFinalLeaseStat,
        InspectSocketReplacementThenLeaseStat,
    }

    thread_local! {
        static PENDING: Cell<Option<Failure>> = const { Cell::new(None) };
        static DUPLICATE: RefCell<Option<File>> = const { RefCell::new(None) };
    }

    pub(crate) fn inject(failure: Failure) {
        PENDING.with(|pending| pending.set(Some(failure)));
    }

    pub(crate) fn take_if(expected: Failure) -> bool {
        PENDING.with(|pending| {
            if pending.get() == Some(expected) {
                pending.set(None);
                true
            } else {
                false
            }
        })
    }

    pub(crate) fn retain_duplicate(file: &File) {
        DUPLICATE.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(file.try_clone().unwrap());
        });
    }

    pub(crate) fn take_duplicate() -> File {
        DUPLICATE.with(|slot| slot.borrow_mut().take().expect("fault retained a real dup"))
    }
}

pub(crate) type SocketIdentity = UnixSocketIdentity;

impl UnixSocketIdentity {
    pub(crate) fn from_stat(stat: &libc::stat) -> Self {
        Self {
            inode: stat.st_ino as u64,
            changed_secs: stat.st_ctime,
            changed_nanos: stat.st_ctime_nsec,
        }
    }
}

#[derive(Debug)]
pub(crate) struct EndpointDirectory {
    file: File,
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl EndpointDirectory {
    pub(crate) fn open(path: &Path, create: bool) -> io::Result<Self> {
        if create {
            create_private_directory(path)?;
        }
        let file = Self::open_directory(path)?;
        let stat = fstat(file.as_raw_fd())?;
        let directory = Self {
            file,
            path: path.to_owned(),
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
        };
        directory.validate()?;
        Ok(directory)
    }

    /// Opens an independent file description for a listener's namespace lock.
    pub(crate) fn reopen(&self) -> io::Result<File> {
        let file = Self::open_directory(&self.path)?;
        let stat = fstat(file.as_raw_fd())?;
        if !same_file(&stat, &fstat(self.fd())?) {
            return Err(directory_policy_error(
                &self.path,
                &stat,
                "path no longer names the opened directory",
            ));
        }
        Ok(file)
    }

    fn open_directory(path: &Path) -> io::Result<File> {
        let path_c = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "directory path contains NUL")
        })?;
        // O_NOFOLLOW applies to the managed namespace directory itself. The
        // system /tmp alias on macOS is an intentional intermediate component.
        let fd = unsafe {
            libc::open(
                path_c.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if let Ok(metadata) = fs::symlink_metadata(path) {
                if metadata.file_type().is_symlink()
                    || error.kind() == io::ErrorKind::PermissionDenied
                {
                    return Err(io::Error::new(
                        error.kind(),
                        crate::ContextIoError {
                            message: format!(
                                "endpoint directory {} owner {} mode {:04o}: cannot open final directory without following symlinks: {error}",
                                path.display(),
                                metadata.uid(),
                                metadata.mode() & 0o7777
                            ),
                            source: error,
                        },
                    ));
                }
            }
            return Err(error);
        }
        // SAFETY: open returned a fresh descriptor and File assumes ownership.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub(crate) fn fd(&self) -> libc::c_int {
        self.file.as_raw_fd()
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The same owner/access policy applies at open and every identity fence.
    /// Application directories may be 0755; none are chmod-ed by C-Two.
    pub(crate) fn validate(&self) -> io::Result<()> {
        let stat = fstat(self.fd())?;
        verify_directory_stat(&self.path, &stat)?;
        #[cfg(target_os = "macos")]
        directory_acl::verify(self.fd())
            .map_err(|error| directory_policy_io_error(&self.path, &stat, "extended ACL", error))?;
        // Check effective credentials and ACLs against the pinned directory,
        // rather than testing a pathname that a rename could redirect.
        if unsafe {
            libc::faccessat(
                self.fd(),
                c".".as_ptr(),
                libc::R_OK | libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        } != 0
        {
            return Err(directory_policy_io_error(
                &self.path,
                &stat,
                "effective user lacks read/write/traverse access",
                io::Error::last_os_error(),
            ));
        }
        let metadata = fs::symlink_metadata(&self.path);
        #[cfg(test)]
        let metadata = if fault::take_if(fault::Failure::DirectoryPathStat) {
            Err(io::Error::from_raw_os_error(libc::EIO))
        } else {
            metadata
        };
        let metadata = metadata.map_err(|error| {
            directory_policy_io_error(
                &self.path,
                &stat,
                "cannot verify directory path identity",
                error,
            )
        })?;
        if !metadata.file_type().is_dir()
            || metadata.dev() != self.device
            || metadata.ino() != self.inode
        {
            return Err(directory_policy_error(
                &self.path,
                &stat,
                "path no longer names the opened directory",
            ));
        }
        Ok(())
    }

    pub(crate) fn path_still_names_open_directory(&self) -> io::Result<bool> {
        directory_is_current(self.validate())
    }

    pub(crate) fn stat(&self, name: &CString) -> io::Result<Option<libc::stat>> {
        let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe {
            libc::fstatat(
                self.fd(),
                name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            return Ok(Some(stat));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        }
    }

    pub(crate) fn open_file(
        &self,
        name: &CString,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> io::Result<Option<File>> {
        let fd = unsafe {
            libc::openat(
                self.fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                mode as libc::c_int,
            )
        };
        if fd >= 0 {
            // SAFETY: openat returned a fresh descriptor and File assumes ownership.
            return Ok(Some(unsafe { File::from_raw_fd(fd) }));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        }
    }

    pub(crate) fn unlink(&self, name: &CString) -> io::Result<()> {
        if unsafe { libc::unlinkat(self.fd(), name.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(test)]
    pub(crate) fn socket_path(&self, socket_name: &OsStr) -> PathBuf {
        self.path.join(socket_name)
    }

    /// Test-only: replace one entry with a foreign regular file so rollback
    /// must refuse to delete it.
    #[cfg(test)]
    pub(crate) fn replace_entry_with_file_for_test(&self, name: &CString) -> io::Result<()> {
        self.unlink(name)?;
        let mut file = self
            .open_file(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "replacement file missing"))?;
        file.write_all(b"replacement-marker")?;
        file.sync_all()
    }
}

pub(crate) fn fstat(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(fd, &mut stat) } == 0 {
        Ok(stat)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Creates only the requested private leaf directory with an explicit 0700 mode.
///
/// `fs::create_dir_all` applies the process umask to 0777, so a permissive
/// 002/000 umask would create a group- or world-writable directory that this
/// same module then refuses to open. The explicit mode keeps a new namespace
/// private without ever relaxing a pre-existing directory: an existing unsafe
/// directory remains an explicit error instead of being silently chmod-ed.
/// Never create ancestors: only the platform default leaf is initialized by
/// production callers. Custom directories must already exist.
fn create_private_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false).mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn directory_policy_error(path: &Path, stat: &libc::stat, condition: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "endpoint directory {} owner {} mode {:04o}: {condition}",
            path.display(),
            stat.st_uid,
            stat.st_mode as libc::mode_t & 0o7777
        ),
    )
}

fn directory_policy_denied(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
    ) || matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
}

pub(crate) fn directory_is_current(validation: io::Result<()>) -> io::Result<bool> {
    match validation {
        Ok(()) => Ok(true),
        Err(error) if directory_policy_denied(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn directory_policy_io_error(
    path: &Path,
    stat: &libc::stat,
    condition: &str,
    source: io::Error,
) -> io::Error {
    if !directory_policy_denied(&source) {
        return source;
    }
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        crate::ContextIoError {
            message: format!(
                "endpoint directory {} owner {} mode {:04o}: {condition}: {source}",
                path.display(),
                stat.st_uid,
                stat.st_mode as libc::mode_t & 0o7777,
            ),
            source,
        },
    )
}

fn verify_directory_stat(path: &Path, stat: &libc::stat) -> io::Result<()> {
    let mode = stat.st_mode as libc::mode_t;
    let condition = if mode & libc::S_IFMT != libc::S_IFDIR {
        Some("final object is not a directory")
    } else if stat.st_uid != unsafe { libc::geteuid() } {
        Some("owner must equal the current effective uid")
    } else if mode & 0o022 != 0 {
        // Linux POSIX access ACLs map ACL_MASK (or ACL_GROUP_OBJ without
        // a mask) to these group bits. Named users/groups cannot gain write
        // beyond the mask. Darwin extended ACLs do not share that property
        // and are checked separately on the pinned fd at every validation.
        Some("group and other users must not have write permission")
    } else {
        None
    };
    match condition {
        Some(condition) => Err(directory_policy_error(path, stat, condition)),
        None => Ok(()),
    }
}

/// Darwin's extended ACL API is not exposed by libc. Keep its ABI and policy
/// confined to macOS; neither Linux POSIX ACLs nor Windows SID checks use it.
#[cfg(target_os = "macos")]
mod directory_acl {
    use std::io;
    use std::ptr;

    type Acl = *mut libc::c_void;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> Acl;
        fn acl_valid(acl: Acl) -> libc::c_int;
        fn acl_free(acl: Acl) -> libc::c_int;
        fn acl_get_entry(acl: Acl, index: libc::c_int, entry: *mut Acl) -> libc::c_int;
        fn acl_get_tag_type(entry: Acl, tag: *mut libc::c_int) -> libc::c_int;
        fn acl_get_permset_mask_np(entry: Acl, mask: *mut u64) -> libc::c_int;
    }

    struct OwnedAcl(Acl);
    impl Drop for OwnedAcl {
        fn drop(&mut self) {
            // SAFETY: this allocation came from acl_get_fd_np, and entries
            // borrowed from it never outlive this owner.
            unsafe { acl_free(self.0) };
        }
    }

    pub(super) fn verify(fd: libc::c_int) -> io::Result<()> {
        const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
        const ACL_EXTENDED_ALLOW: libc::c_int = 1;
        const ACL_EXTENDED_DENY: libc::c_int = 2;
        // sys/acl.h: directory aliases and all metadata/security mutations.
        const MUTATIONS: &[(u64, &str)] = &[
            (1 << 2, "add_file"),
            (1 << 4, "delete"),
            (1 << 5, "add_subdirectory"),
            (1 << 6, "delete_child"),
            (1 << 8, "writeattr"),
            (1 << 10, "writeextattr"),
            (1 << 12, "writesecurity"),
            (1 << 13, "chown"),
        ];
        // SAFETY: the caller owns the pinned directory fd for this call.
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            let error = io::Error::last_os_error();
            // Darwin filesec_get_property reports ENOENT for FILESEC_ACL
            // when the opened object has no ACL. No pathname is involved.
            return if error.raw_os_error() == Some(libc::ENOENT) {
                Ok(())
            } else {
                Err(error)
            };
        }
        let acl = OwnedAcl(acl);
        if unsafe { acl_valid(acl.0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut index = 0; // ACL_FIRST_ENTRY
        let mut ordinal = 0;
        loop {
            let mut entry = ptr::null_mut();
            if unsafe { acl_get_entry(acl.0, index, &mut entry) } != 0 {
                let error = io::Error::last_os_error();
                // Darwin returns 0 for a valid entry and -1/EINVAL at end,
                // including an empty valid ACL (unlike Linux's 1/0 iterator).
                return if error.raw_os_error() == Some(libc::EINVAL) {
                    Ok(())
                } else {
                    Err(error)
                };
            }
            let mut tag = 0;
            let mut mask = 0;
            if unsafe { acl_get_tag_type(entry, &mut tag) } != 0
                || unsafe { acl_get_permset_mask_np(entry, &mut mask) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            if tag == ACL_EXTENDED_ALLOW {
                let mutations: Vec<_> = MUTATIONS
                    .iter()
                    .filter_map(|(bit, name)| (mask & bit != 0).then_some(*name))
                    .collect();
                if !mutations.is_empty() {
                    // Deliberately reject all such grants, including owner or
                    // inherit-only entries, without UUID membership resolution
                    // or guessing whether an earlier deny cancels the grant.
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "allow entry {ordinal} grants {} (permission mask {mask:#x})",
                            mutations.join(",")
                        ),
                    ));
                }
            } else if tag != ACL_EXTENDED_DENY {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("entry {ordinal} has unsupported tag {tag}"),
                ));
            }
            index = -1; // ACL_NEXT_ENTRY
            ordinal += 1;
        }
    }
}

pub(crate) fn same_file(left: &libc::stat, right: &libc::stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

// macOS spells the thread-local `fchdir` as `pthread_fchdir_np`. The libc
// crate does not bind it on Apple targets, so it is declared here. The symbol
// has no equivalent on other Unix systems, so the binding and the helper
// below exist only on Apple targets; Linux binds and connects through
// `/proc/self/fd/<fd>`, and other Unix targets fail closed with `Unsupported`
// in their own entry points instead of routing through a per-thread directory
// here.
//
// `pthread_fchdir_np` changes only the calling thread's working directory; the
// process-wide directory of every other thread is untouched. Callers must
// therefore own the thread they call it on for the whole switch, which is why
// the managed bind runs it on a short-lived dedicated thread that exits
// immediately afterwards: the caller's own thread directory is never read,
// written, or restored, so an existing per-thread cwd cannot be disturbed.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
}

/// Switches the *calling* thread's working directory to `fd` on macOS.
///
/// This is a macOS-only primitive. Linux expresses a descriptor-relative bind
/// through `/proc/self/fd/<fd>` instead, and every other Unix target has no
/// verified way to make the kernel resolve a socket bind against a descriptor,
/// so those targets fail closed with `Unsupported` in their own bind and
/// connect entry points rather than falling back to a path a concurrent
/// rename can redirect.
#[cfg(target_os = "macos")]
pub(crate) fn set_thread_directory(fd: libc::c_int) -> io::Result<()> {
    if unsafe { pthread_fchdir_np(fd) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The dirfd-relative socket path to bind, expressed in a form the kernel
/// resolves through the descriptor itself rather than through a directory name.
///
/// Linux exposes the descriptor as `/proc/self/fd/<fd>`. macOS and every other
/// Unix target have no equivalent path (`/dev/fd/<n>/name` returns `ENOENT` for
/// a socket bind on macOS), so they return `None` and the caller must use its
/// platform's descriptor-anchored bind primitive or fail closed. This never
/// returns the absolute path derived from the endpoint, which is exactly the
/// string a concurrent rename can redirect.
pub(crate) fn dirfd_relative_socket_path(
    directory: &EndpointDirectory,
    socket_name: &OsStr,
) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let _ = directory;
        let mut path = PathBuf::from(format!("/proc/self/fd/{}", directory.fd()));
        path.push(socket_name);
        Some(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = directory;
        let _ = socket_name;
        None
    }
}

/// Binds without listening. macOS resolves the bare name on a dedicated
/// thread with a descriptor-pinned cwd; the caller's cwd is untouched. Socket
/// initialization and rollback stay on the caller, under its ownership guard.
#[cfg(target_os = "macos")]
pub(crate) fn bind_in_directory_on_thread(
    directory: &EndpointDirectory,
    socket_name: &OsStr,
) -> io::Result<socket2::Socket> {
    let name = socket_name.to_owned();
    let thread_dir = duplicate_directory_descriptor(directory)?;
    std::thread::Builder::new()
        .name("c2-managed-bind".to_owned())
        .spawn(move || {
            set_thread_directory(thread_dir.as_raw_fd())?;
            bind_socket(Path::new(&name))
        })?
        .join()
        .map_err(|_| io::Error::other("managed namespace bind thread panicked"))?
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn bind_in_directory_on_thread(
    _directory: &EndpointDirectory,
    _socket_name: &OsStr,
) -> io::Result<socket2::Socket> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "descriptor-anchored socket bind is only available on macOS",
    ))
}

pub(crate) fn bind_socket(path: &Path) -> io::Result<socket2::Socket> {
    let address = socket2::SockAddr::unix(path)?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.bind(&address)?;
    Ok(socket)
}

/// Duplicates a directory descriptor with close-on-exec so a thread can own it
/// independently of the `EndpointDirectory` that created it.
#[cfg(target_os = "macos")]
fn duplicate_directory_descriptor(directory: &EndpointDirectory) -> io::Result<File> {
    let fd = unsafe { libc::fcntl(directory.fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a fresh descriptor that File now owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(crate) fn stat_is(stat: &libc::stat, file_type: libc::mode_t) -> bool {
    stat.st_mode as libc::mode_t & libc::S_IFMT == file_type
}

#[derive(Clone)]
pub(crate) struct EndpointNames {
    pub(crate) socket: CString,
    pub(crate) socket_os: OsString,
    pub(crate) lock: CString,
}

fn lock_entry_matches(
    directory: &EndpointDirectory,
    name: &CString,
    opened: &libc::stat,
) -> io::Result<bool> {
    #[cfg(test)]
    if fault::take_if(fault::Failure::FinalLeaseStat) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(directory
        .stat(name)?
        .is_some_and(|current| stat_is(&current, libc::S_IFREG) && same_file(opened, &current)))
}

pub(crate) fn socket_unverified(stat: &libc::stat) -> Option<EndpointUnverifiedReason> {
    if stat_is(stat, libc::S_IFLNK) {
        Some(EndpointUnverifiedReason::Symlink)
    } else if !stat_is(stat, libc::S_IFSOCK) {
        Some(EndpointUnverifiedReason::UnexpectedObject)
    } else if stat.st_uid != unsafe { libc::geteuid() } {
        Some(EndpointUnverifiedReason::ForeignOwner)
    } else {
        None
    }
}

fn io_unverified(error: &io::Error) -> Option<EndpointUnverifiedReason> {
    match error.raw_os_error() {
        Some(libc::ELOOP) => Some(EndpointUnverifiedReason::Symlink),
        _ => None,
    }
}

pub(crate) fn unlink_verified(
    directory: &EndpointDirectory,
    ownership_directory: &EndpointDirectory,
    names: &EndpointNames,
    opened_lock: &libc::stat,
    expected: &libc::stat,
) -> EndpointReapResult {
    let directories_current = directory
        .path_still_names_open_directory()
        .and_then(|current| {
            if current && !std::ptr::eq(directory, ownership_directory) {
                ownership_directory.path_still_names_open_directory()
            } else {
                Ok(current)
            }
        });
    match directories_current {
        Ok(true) => {}
        Ok(false) => {
            return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidOwnership);
        }
        Err(error) => return EndpointReapResult::IoError(error),
    }
    match lock_entry_matches(ownership_directory, &names.lock, opened_lock) {
        Ok(true) => {}
        Ok(false) => {
            return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidOwnership);
        }
        Err(error) => return EndpointReapResult::IoError(error),
    }
    let current = match directory.stat(&names.socket) {
        Ok(Some(stat)) => stat,
        Ok(None) => return EndpointReapResult::AlreadyAbsent,
        Err(error) => {
            return io_unverified(&error).map_or(
                EndpointReapResult::IoError(error),
                EndpointReapResult::Unverified,
            );
        }
    };
    if let Some(reason) = socket_unverified(&current) {
        return EndpointReapResult::Unverified(reason);
    }
    if !same_verified_socket(expected, &current) {
        return EndpointReapResult::StaleTarget;
    }
    match directory.unlink(&names.socket) {
        Ok(()) => EndpointReapResult::Reaped,
        Err(error) if error.kind() == io::ErrorKind::NotFound => EndpointReapResult::AlreadyAbsent,
        Err(error) => EndpointReapResult::IoError(error),
    }
}

fn same_verified_socket(expected: &libc::stat, current: &libc::stat) -> bool {
    same_file(expected, current)
        && SocketIdentity::from_stat(expected) == SocketIdentity::from_stat(current)
}

#[cfg(test)]
mod verified_socket_tests {
    use super::*;

    #[test]
    fn final_socket_comparison_rejects_device_and_persistent_identity_changes() {
        let mut expected = unsafe { std::mem::zeroed::<libc::stat>() };
        expected.st_dev = 7;
        expected.st_ino = 11;
        expected.st_ctime = 13;
        expected.st_ctime_nsec = 17;
        let mut current = expected;
        assert!(same_verified_socket(&expected, &current));
        current.st_dev += 1;
        assert_eq!(
            SocketIdentity::from_stat(&expected),
            SocketIdentity::from_stat(&current)
        );
        assert!(!same_verified_socket(&expected, &current));
        current.st_dev = expected.st_dev;
        current.st_ino += 1;
        assert!(!same_verified_socket(&expected, &current));
        current.st_ino = expected.st_ino;
        current.st_ctime += 1;
        assert!(!same_verified_socket(&expected, &current));
        current.st_ctime = expected.st_ctime;
        current.st_ctime_nsec += 1;
        assert!(!same_verified_socket(&expected, &current));
    }
}

/// Withdraws one freshly bound socket when the rest of initialization fails.
///
/// The guard is armed only after `bind` succeeded and the entry was captured
/// through the verified directory descriptor. It deliberately does not read or
/// trust the owner record: a failed record write is one of the failures it
/// must roll back. The captured identity is device/inode/type/owner rather than
/// the full record identity because `fchmodat` rewrites ctime before the record
/// is written, and the filesystem inode is taken from the directory entry
/// instead of the listening descriptor.
pub(crate) struct BoundSocketGuard<'a> {
    directory: &'a EndpointDirectory,
    ownership_directory: &'a EndpointDirectory,
    names: &'a EndpointNames,
    ownership: &'a File,
    device: u64,
    inode: u64,
    armed: bool,
}

impl<'a> BoundSocketGuard<'a> {
    pub(crate) fn capture(
        directory: &'a EndpointDirectory,
        ownership_directory: &'a EndpointDirectory,
        names: &'a EndpointNames,
        ownership: &'a File,
    ) -> io::Result<Self> {
        let stat = directory
            .stat(&names.socket)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bound socket disappeared"))?;
        if let Some(reason) = socket_unverified(&stat) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
        }
        Ok(Self {
            directory,
            ownership_directory,
            names,
            ownership,
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            armed: true,
        })
    }

    pub(crate) fn matches(&self, stat: &libc::stat) -> bool {
        stat_is(stat, libc::S_IFSOCK)
            && stat.st_uid == unsafe { libc::geteuid() }
            && stat.st_dev as u64 == self.device
            && stat.st_ino as u64 == self.inode
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    fn withdraw(&self) -> EndpointReapResult {
        match self.directory.path_still_names_open_directory() {
            Ok(true) => {}
            Ok(false) => {
                return EndpointReapResult::Unverified(EndpointUnverifiedReason::UnsafeDirectory);
            }
            Err(error) => return EndpointReapResult::IoError(error),
        }
        let current = match self.directory.stat(&self.names.socket) {
            Ok(Some(stat)) => stat,
            Ok(None) => return EndpointReapResult::AlreadyAbsent,
            Err(error) => return EndpointReapResult::IoError(error),
        };
        if !self.matches(&current) {
            // A replacement object is never removed by rollback.
            return EndpointReapResult::StaleTarget;
        }
        let opened_lock = match fstat(self.ownership.as_raw_fd()) {
            Ok(stat) => stat,
            Err(error) => return EndpointReapResult::IoError(error),
        };
        unlink_verified(
            self.directory,
            self.ownership_directory,
            self.names,
            &opened_lock,
            &current,
        )
    }
}

impl Drop for BoundSocketGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !c2_config::is_forked_child() {
            // Rollback is best effort: the original initialization error is the
            // result the caller must see. An unprovable entry stays in place and
            // remains visible as Unverified rather than being guessed away.
            let _ = self.withdraw();
            self.armed = false;
        }
    }
}

/// Initiates exactly one nonblocking connect using the verified directory.
/// Pending connections are completed on the caller's reactor, never in the
/// macOS directory thread. RAII owns every descriptor through the handoff.
pub(crate) fn start_connect_in_directory(
    directory: &EndpointDirectory,
    socket_name: &OsStr,
) -> io::Result<socket2::Socket> {
    directory.validate()?;
    if let Some(path) = dirfd_relative_socket_path(directory, socket_name) {
        return start_nonblocking_connect(&path);
    }
    #[cfg(target_os = "macos")]
    {
        let thread_dir = duplicate_directory_descriptor(directory)?;
        let name = socket_name.to_owned();
        std::thread::Builder::new()
            .name("c2-local-connect".to_owned())
            .spawn(move || {
                set_thread_directory(thread_dir.as_raw_fd())?;
                start_nonblocking_connect(Path::new(&name))
            })?
            .join()
            .map_err(|_| io::Error::other("local endpoint connect thread panicked"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "descriptor-relative socket connect is unavailable",
        ))
    }
}

fn start_nonblocking_connect(path: &Path) -> io::Result<socket2::Socket> {
    // SockAddr validates the actual short argument against sun_path capacity.
    let address = socket2::SockAddr::unix(path)?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    match socket.connect(&address) {
        Ok(()) => Ok(socket),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINPROGRESS | libc::EALREADY)
            ) =>
        {
            Ok(socket)
        }
        Err(error) => Err(error),
    }
}

/// Denial-only native socket replacement probe.
///
/// `true` means a live or undecidable listener owns the path, so replacement
/// must be refused. `false` means the kernel reported a dead rendezvous; a
/// failed connect is never positive proof of death by itself, which is why the
/// caller still requires a matching owner record for the exact inode.
pub(crate) fn probe_listener_is_live(
    directory: &EndpointDirectory,
    socket_name: &OsStr,
) -> io::Result<bool> {
    match start_connect_in_directory(directory, socket_name) {
        Ok(_socket) => Ok(true),
        Err(error)
            if error.kind() == io::ErrorKind::WouldBlock
                || matches!(
                    error.raw_os_error(),
                    Some(libc::EINPROGRESS | libc::EALREADY)
                ) =>
        {
            Ok(true)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

static SWEEP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Process-wide lease so one process never runs two maintenance sweeps.
pub(crate) struct SweepLease;

impl SweepLease {
    pub(crate) fn acquire() -> io::Result<Self> {
        SWEEP_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "an endpoint maintenance sweep is already active in this process",
                )
            })
    }
}

impl Drop for SweepLease {
    fn drop(&mut self) {
        SWEEP_ACTIVE.store(false, Ordering::Release);
    }
}

/// The only production listen point. Establish and verify mode 0600 before listening.
pub(crate) fn listen_verified_socket(
    socket: &socket2::Socket,
    directory: &EndpointDirectory,
    names: &EndpointNames,
    guard: &BoundSocketGuard<'_>,
) -> io::Result<()> {
    #[cfg(test)]
    if fault::take_if(fault::Failure::SocketPermissionsThenFinalLeaseStat) {
        fault::inject(fault::Failure::FinalLeaseStat);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected socket permission failure before rollback stat",
        ));
    }
    #[cfg(test)]
    if fault::take_if(fault::Failure::SocketPermissionsWithDuplicate) {
        fault::retain_duplicate(guard.ownership);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected socket permission failure with a live lease duplicate",
        ));
    }
    #[cfg(test)]
    if fault::take_if(fault::Failure::SocketPermissionsAfterReplacement) {
        directory.replace_entry_with_file_for_test(&names.socket)?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected socket permission failure after replacement",
        ));
    }
    #[cfg(test)]
    if fault::take_if(fault::Failure::SocketPermissions) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected socket permission failure",
        ));
    }
    directory.validate()?;
    let current = directory
        .stat(&names.socket)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bound socket disappeared"))?;
    if !guard.matches(&current) {
        let reason =
            socket_unverified(&current).unwrap_or(EndpointUnverifiedReason::RecordMismatch);
        return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
    }
    if unsafe {
        libc::fchmodat(
            directory.fd(),
            names.socket.as_ptr(),
            0o600,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    #[cfg(test)]
    if fault::take_if(fault::Failure::SocketModeMismatch) {
        assert_eq!(
            unsafe {
                libc::fchmodat(
                    directory.fd(),
                    names.socket.as_ptr(),
                    0o640,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            },
            0
        );
    }
    let stat = directory
        .stat(&names.socket)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bound socket disappeared"))?;
    if !guard.matches(&stat) {
        let reason = socket_unverified(&stat).unwrap_or(EndpointUnverifiedReason::RecordMismatch);
        return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
    }
    if stat.st_mode as libc::mode_t & 0o7777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "bound socket mode {:04o}, required 0600",
                stat.st_mode as libc::mode_t & 0o7777
            ),
        ));
    }
    directory.validate()?;
    #[cfg(test)]
    {
        if fault::take_if(fault::Failure::BeforeListen) {
            assert_eq!(stat.st_mode as libc::mode_t & 0o7777, 0o600);
            // A same-uid, descriptor-relative connect must reach the real socket
            // and be refused. ENOENT or a permission failure is not evidence of
            // a bound socket that has not started listening.
            let error = start_connect_in_directory(directory, &names.socket_os)
                .expect_err("same-user connect must be refused before listen");
            assert_eq!(
                error.raw_os_error(),
                Some(libc::ECONNREFUSED),
                "pre-listen connect must fail specifically with ECONNREFUSED: {error}"
            );
            // macOS defines SO_ACCEPTCONN but getsockopt rejects it with
            // ENOPROTOOPT. Linux supports this additional listener-state check.
            #[cfg(target_os = "linux")]
            {
                let mut accepting: libc::c_int = -1;
                let mut len = std::mem::size_of_val(&accepting) as libc::socklen_t;
                let result = unsafe {
                    libc::getsockopt(
                        socket.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_ACCEPTCONN,
                        (&mut accepting as *mut libc::c_int).cast(),
                        &mut len,
                    )
                };
                assert_eq!(result, 0, "SO_ACCEPTCONN: {}", io::Error::last_os_error());
                assert_eq!(
                    accepting, 0,
                    "socket must not be listening before mode verification"
                );
            }
        }
        if fault::take_if(fault::Failure::ListenAfterReplacement) {
            directory.replace_entry_with_file_for_test(&names.socket)?;
            return Err(io::Error::other(
                "injected listen failure after replacement",
            ));
        }
        if fault::take_if(fault::Failure::Listen) {
            return listen_failure_on_regular_fd_for_test(socket, guard.ownership);
        }
    }
    socket.listen(128)
}

#[cfg(test)]
pub(crate) fn listen_failure_on_regular_fd_for_test(
    socket: &socket2::Socket,
    ownership: &File,
) -> io::Result<()> {
    // Call real OS listen on the regular lease fd without replacing any
    // descriptor. dup2 would clear CLOEXEC on the socket and open a concurrent
    // child-spawn inheritance window in this harness. This seam also allows
    // checking the fault mechanism without binding a socket in a sandbox.
    let socket_flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) };
    let lease_flags = unsafe { libc::fcntl(ownership.as_raw_fd(), libc::F_GETFD) };
    assert!(socket_flags >= 0 && socket_flags & libc::FD_CLOEXEC != 0);
    assert!(lease_flags >= 0 && lease_flags & libc::FD_CLOEXEC != 0);
    let result = unsafe { libc::listen(ownership.as_raw_fd(), 128) };
    let error = io::Error::last_os_error();
    assert_eq!(result, -1);
    assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK));
    assert_eq!(
        unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) },
        socket_flags
    );
    assert_eq!(
        unsafe { libc::fcntl(ownership.as_raw_fd(), libc::F_GETFD) },
        lease_flags
    );
    assert_eq!(socket.r#type()?, socket2::Type::STREAM);
    Err(error)
}
