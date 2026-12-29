//! Managed Unix endpoint namespace: one fixed coordinator gate, one lease
//! per live listener, and identity-checked retirement.
//!
//! The namespace is derived by [`c2_config::LocalEndpoint`] (default
//! `/tmp/c2-v3-<uidhex>`). macOS keeps the
//! default namespace's coordination records in its non-temporary user directory;
//! other namespaces keep them beside the socket. Both locations are accessed
//! through verified directory descriptors:
//!
//! - `.gate` is the single long-lived coordinator lock. Every open, create,
//!   delete, and retire of an endpoint lease happens while holding it.
//! - `.gate.marker` records the gate inode and random identity so a
//!   replaced, missing, or damaged gate is detected instead of creating a
//!   second lock.
//! - `<sha256(address)>.lease` is the per-endpoint lease, locked exclusively by
//!   its listener for life. It stores the bounded owner record (complete
//!   logical address, fresh incarnation, socket identity).
//! - `<32-character endpoint id>` is the Unix socket.
//!
//! While the gate is held, an endpoint lease is only ever *tried*
//! (`LOCK_EX | LOCK_NB`), so a listener that holds its lease and is dropping can
//! never deadlock against a maintenance path that holds the gate.

use crate::unix_common::{
    BoundSocketGuard, EndpointDirectory, EndpointNames, SocketIdentity, SweepLease,
    directory_is_current, dirfd_relative_socket_path, fstat, listen_verified_socket,
    probe_listener_is_live, same_file, socket_unverified, stat_is,
};
use crate::{
    EndpointCredential, EndpointInspection, EndpointReapResult, EndpointUnverifiedReason,
    LocalEndpoint, LocalEndpointContext, SweepBatch, SweepBudget,
};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, ReadDir};
use std::io::{self, Write};
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

mod directories;
use directories::{DirectoryEntries, NamespaceDirectories};

pub(crate) const GATE_NAME: &str = ".gate";
pub(crate) const MARKER_NAME: &str = ".gate.marker";
pub(crate) const LEASE_SUFFIX: &str = ".lease";

/// Test-only rendezvous that pauses an opener *inside* the gate-hold window,
/// so a negative test can perform a real concurrent directory rename at the
/// exact instant the P1 blocker describes. It is thread-scoped, one-shot, and
/// bound to one namespace root: the default path never waits, unrelated roots
/// never observe it, and the parallel harness keeps running.
#[cfg(test)]
pub(crate) mod barrier {
    use std::path::{Path, PathBuf};
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    struct Gate {
        root: Option<PathBuf>,
        entered: bool,
        released: bool,
    }

    fn state() -> &'static (Mutex<Gate>, Condvar) {
        static STATE: OnceLock<(Mutex<Gate>, Condvar)> = OnceLock::new();
        STATE.get_or_init(|| {
            (
                Mutex::new(Gate {
                    root: None,
                    entered: false,
                    released: false,
                }),
                Condvar::new(),
            )
        })
    }

    pub(crate) struct Guard {
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            disarm();
        }
    }

    /// Arms the one-shot rendezvous for exactly `root`, serializing callers
    /// across parallel tests until the returned guard drops.
    pub(crate) fn arm(root: &Path) -> Guard {
        static SERIAL: OnceLock<Mutex<()>> = OnceLock::new();
        let serial = SERIAL
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (lock, cvar) = state();
        let mut gate = lock.lock().unwrap();
        gate.root = Some(root.to_owned());
        gate.entered = false;
        gate.released = false;
        cvar.notify_all();
        Guard { _serial: serial }
    }

    /// Disarms the rendezvous and wakes any waiter. Must run even when a test
    /// panics so a stuck opener cannot wedge the whole binary.
    pub(crate) fn disarm() {
        let (lock, cvar) = state();
        let mut gate = lock.lock().unwrap();
        gate.root = None;
        gate.released = true;
        cvar.notify_all();
    }

    /// Blocks until the test observes `entered` and calls `release`. Only the
    /// armed root participates.
    pub(crate) fn after_gate(root: &Path) {
        let (lock, cvar) = state();
        let mut gate = lock.lock().unwrap();
        if gate.root.as_deref() != Some(root) {
            return;
        }
        gate.entered = true;
        cvar.notify_all();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !gate.released {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Never hang a test binary: fail open after the bound.
                gate.root = None;
                break;
            }
            let (guard, timeout) = cvar.wait_timeout(gate, remaining).unwrap();
            gate = guard;
            if timeout.timed_out() && !gate.released {
                gate.root = None;
                break;
            }
        }
    }

    /// Waits until an opener is provably parked inside the gate-hold window.
    pub(crate) fn wait_entered() -> bool {
        let (lock, cvar) = state();
        let mut gate = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !gate.entered && gate.root.is_some() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = cvar.wait_timeout(gate, remaining).unwrap();
            gate = guard;
        }
        gate.entered
    }

    pub(crate) fn release() {
        let (lock, cvar) = state();
        let mut gate = lock.lock().unwrap();
        gate.released = true;
        cvar.notify_all();
    }
}

const GATE_MAGIC: &[u8; 8] = b"c2mgatv2";
const GATE_VERSION: u8 = c2_config::UNIX_NAMESPACE_FORMAT_VERSION;
const GATE_IDENTITY_LEN: usize = 8 + 1 + 16;
const MARKER_LEN: usize = 8 + 1 + 8 + 16;

const RECORD_MAGIC: &[u8; 8] = b"c2mgrec2";
const RECORD_VERSION: u8 = c2_config::UNIX_NAMESPACE_FORMAT_VERSION;
const RECORD_ADDRESS_LIMIT: usize = 1024;
const RECORD_FIXED_LEN: usize = 8 + 1 + 2 + 16 + 8 + 8 + 8;
const RECORD_MAX_LEN: usize = RECORD_FIXED_LEN + RECORD_ADDRESS_LIMIT;

/// A bounded, self-describing owner record written into an endpoint lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OwnerRecord {
    pub(crate) address: String,
    pub(crate) incarnation: [u8; 16],
    pub(crate) identity: SocketIdentity,
}

impl OwnerRecord {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let address = self.address.as_bytes();
        if address.len() > RECORD_ADDRESS_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "managed endpoint address exceeds the record bound",
            ));
        }
        let mut bytes = Vec::with_capacity(RECORD_FIXED_LEN + address.len());
        bytes.extend_from_slice(RECORD_MAGIC);
        bytes.push(RECORD_VERSION);
        bytes.extend_from_slice(&(address.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&self.incarnation);
        bytes.extend_from_slice(&self.identity.inode.to_le_bytes());
        bytes.extend_from_slice(&self.identity.changed_secs.to_le_bytes());
        bytes.extend_from_slice(&self.identity.changed_nanos.to_le_bytes());
        bytes.extend_from_slice(address);
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < RECORD_FIXED_LEN || bytes.len() > RECORD_MAX_LEN {
            return None;
        }
        if &bytes[..8] != RECORD_MAGIC || bytes[8] != RECORD_VERSION {
            return None;
        }
        let address_len = u16::from_le_bytes(bytes[9..11].try_into().ok()?) as usize;
        if address_len > RECORD_ADDRESS_LIMIT || bytes.len() != RECORD_FIXED_LEN + address_len {
            return None;
        }
        let mut incarnation = [0_u8; 16];
        incarnation.copy_from_slice(&bytes[11..27]);
        let identity = SocketIdentity {
            inode: u64::from_le_bytes(bytes[27..35].try_into().ok()?),
            changed_secs: i64::from_le_bytes(bytes[35..43].try_into().ok()?),
            changed_nanos: i64::from_le_bytes(bytes[43..51].try_into().ok()?),
        };
        let address = std::str::from_utf8(&bytes[RECORD_FIXED_LEN..]).ok()?;
        Some(Self {
            address: address.to_owned(),
            incarnation,
            identity,
        })
    }
}

fn gate_name() -> CString {
    CString::new(GATE_NAME).expect("static gate name")
}

fn marker_name() -> CString {
    CString::new(MARKER_NAME).expect("static marker name")
}

fn read_bounded(file: &File, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let len = file.metadata()?.len();
    if len == 0 || len > limit as u64 {
        return Ok(None);
    }
    let mut bytes = vec![0_u8; len as usize];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(Some(bytes))
}

fn read_record(file: &File) -> io::Result<Option<OwnerRecord>> {
    Ok(read_bounded(file, RECORD_MAX_LEN)?.and_then(|bytes| OwnerRecord::decode(&bytes)))
}

fn write_record(file: &File, record: &OwnerRecord) -> io::Result<()> {
    let bytes = record.encode()?;
    #[cfg(test)]
    if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::ManagedRecordWrite) {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "injected managed owner record write failure",
        ));
    }
    file.write_all_at(&bytes, 0)?;
    file.set_len(bytes.len() as u64)
}

fn endpoint_stem(endpoint: &LocalEndpoint) -> io::Result<OsString> {
    let name = Path::new(endpoint.os_name())
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "endpoint has no file name"))?;
    let stem = name.as_bytes();
    if !is_endpoint_stem(stem) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid endpoint file name",
        ));
    }
    Ok(OsString::from_vec(stem.to_vec()))
}

fn is_endpoint_stem(bytes: &[u8]) -> bool {
    bytes.len() == 32
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// Endpoint names for the managed protocol. `lock` carries the per-endpoint
/// lease name so the shared identity-check helpers apply unchanged; the v1
/// `.lock` file is never part of this namespace.
pub(crate) fn managed_names(endpoint: &LocalEndpoint) -> io::Result<EndpointNames> {
    let socket_os = Path::new(endpoint.os_name())
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "endpoint has no file name"))?
        .to_owned();
    let stem = endpoint_stem(endpoint)?;
    let mut lease = stem.into_vec();
    lease.extend_from_slice(LEASE_SUFFIX.as_bytes());
    let lease_os = OsString::from_vec(lease);
    Ok(EndpointNames {
        socket: CString::new(socket_os.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket name contains NUL"))?,
        socket_os,
        lock: CString::new(lease_os.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "lease name contains NUL"))?,
    })
}

/// Confirms that a record really maps back to the endpoint basename, so a hash
/// basename is never treated as a logical identity by itself. The mapping is
/// re-derived through the canonical `LocalEndpoint` authority instead of
/// reimplementing its digest here.
fn record_matches_endpoint(record: &OwnerRecord, endpoint: &LocalEndpoint) -> bool {
    if record.address != endpoint.address() {
        return false;
    }
    let Ok(derived) = endpoint.context().endpoint(&record.address) else {
        return false;
    };
    derived.os_name() == endpoint.os_name()
}

/// Failure classes for opening the managed namespace.
#[derive(Debug)]
pub(crate) enum NamespaceError {
    Absent,
    Busy,
    DirectoryBusy,
    Unverified(EndpointUnverifiedReason),
    Io(io::Error),
}

impl From<io::Error> for NamespaceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn directory_error(error: io::Error, create: bool) -> NamespaceError {
    if error.kind() == io::ErrorKind::NotFound && !create {
        NamespaceError::Absent
    } else {
        NamespaceError::Io(error)
    }
}

/// A verified managed namespace with the fixed coordinator gate held.
pub(crate) struct ManagedNamespace {
    directories: NamespaceDirectories,
    gate: FlockGuard,
}

/// Releases an OFD flock even if a fork or dup keeps another descriptor open.
struct FlockGuard(File);

impl Deref for FlockGuard {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        if c2_config::is_forked_child() {
            return;
        }
        // Closing this descriptor alone cannot release a flock while a
        // duplicate still refers to the same open file description.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl ManagedNamespace {
    /// Opens the final owner-controlled directory. Only the platform default
    /// can be created here; custom directories belong to the application.
    pub(crate) fn open_root(
        root: &Path,
        create: bool,
        blocking: bool,
    ) -> Result<Self, NamespaceError> {
        let directories = NamespaceDirectories::open(root, create)?;
        Self::open_with_directories(root, directories, create, blocking)
    }

    /// Opens the namespace for bind while acquiring the listener's shared
    /// directory flock *before* locking the gate or inspecting/creating the
    /// marker. A concurrent cleaner holding an exclusive directory flock
    /// finishes before C-Two observes or initializes coordinator files.
    fn open_for_bind(
        root: &Path,
        deadline: Option<std::time::Instant>,
    ) -> Result<(Self, FlockGuard), NamespaceError> {
        retry_bounded(deadline, || {
            let directories = NamespaceDirectories::open(root, true)?;
            let directory_lock = lock_file(
                directories
                    .socket_directory()
                    .map_err(NamespaceError::Io)?
                    .reopen()
                    .map_err(NamespaceError::Io)?,
                libc::LOCK_SH | libc::LOCK_NB,
            )
            .map_err(|error| match error {
                NamespaceError::Busy => NamespaceError::DirectoryBusy,
                other => other,
            })?;
            directories.validate().map_err(NamespaceError::Io)?;
            let namespace = Self::open_with_directories(root, directories, true, false)?;
            Ok((namespace, directory_lock))
        })
    }

    fn open_with_directories(
        #[cfg_attr(not(test), allow(unused_variables))] root: &Path,
        directories: NamespaceDirectories,
        create: bool,
        blocking: bool,
    ) -> Result<Self, NamespaceError> {
        let operation = if blocking {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        let directory = &directories.records;

        // A marker without its gate must never cause a second coordinator inode
        // to be created. The check happens before any O_CREAT attempt.
        let marker_stat = directory.stat(&marker_name()).map_err(NamespaceError::Io)?;
        let gate_entry = directory.stat(&gate_name()).map_err(NamespaceError::Io)?;
        if marker_stat.is_some() && gate_entry.is_none() {
            return Err(NamespaceError::Unverified(
                EndpointUnverifiedReason::CoordinatorMissing,
            ));
        }
        if !create && marker_stat.is_none() && gate_entry.is_none() {
            // A namespace that was never initialized carries no endpoint
            // identity. An empty one is simply absent; one that already holds
            // endpoint objects is the incomplete-initialization boundary.
            if has_endpoint_entries(directories.entries()?)? {
                return Err(NamespaceError::Unverified(
                    EndpointUnverifiedReason::InitializationIncomplete,
                ));
            }
            return Err(NamespaceError::Absent);
        }

        let gate = lock_file(
            open_gate(&directory, create && marker_stat.is_none())?,
            operation,
        )?;
        #[cfg(test)]
        if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::GateAfterLock) {
            crate::unix_common::fault::retain_duplicate(&gate);
        }
        if !gate_entry_is_current(directory, &gate)? {
            return Err(NamespaceError::Unverified(
                EndpointUnverifiedReason::CoordinatorReplaced,
            ));
        }
        // The wait for the gate is an unbounded window: after it returns, the
        // directory entries that were verified above may already name different
        // directories. Re-check the final directory through its open descriptor
        // and drop the gate without adopting a redirected name.
        directories.validate().map_err(NamespaceError::Io)?;
        #[cfg(test)]
        barrier::after_gate(root);

        // Re-read the marker while holding the gate: this is the authoritative
        // view, so two concurrent first initializations cannot both write one.
        let marker_stat = directory.stat(&marker_name()).map_err(NamespaceError::Io)?;
        match marker_stat {
            Some(_) => {
                let marker = open_verified_marker(&directory)?;
                reject_other_namespace_format(&gate)?;
                reject_other_namespace_format(&marker)?;
                validate_marker_contents(&gate, &marker)?;
            }
            None => {
                reject_other_namespace_format(&gate)?;
                if !create {
                    return Err(NamespaceError::Unverified(
                        EndpointUnverifiedReason::InitializationIncomplete,
                    ));
                }
                if has_endpoint_entries(directories.entries()?)? {
                    // An endpoint exists without a marker: the initialization
                    // identity is incomplete. The gate is a fixed inode and is
                    // never unlinked, not even when this call created it: a
                    // drop-then-unlink window would let a third party bind a
                    // fresh coordinator at the same name. Leaving the gate in
                    // place keeps every later open on the same inode and keeps
                    // this namespace visibly Unverified instead of silently
                    // re-initializable.
                    return Err(NamespaceError::Unverified(
                        EndpointUnverifiedReason::InitializationIncomplete,
                    ));
                }
                write_marker(&directory, &gate)?;
            }
        }

        Ok(Self { directories, gate })
    }

    /// The exact directory that must receive this process's socket.
    /// Callers bind relative to this descriptor, never to the absolute path it
    /// was opened from.
    fn directory(&self) -> &EndpointDirectory {
        self.directories
            .sockets
            .as_deref()
            .expect("bind has a socket directory")
    }

    /// Confirms that the final directory still names its open descriptor and
    /// that the gate entry is still
    /// the coordinator inode. A renamed or replaced directory invalidates every
    /// operation that would otherwise act on it.
    fn gate_still_named(&self) -> Result<(), NamespaceError> {
        if !directory_is_current(self.directories.validate())? {
            return Err(NamespaceError::Unverified(
                EndpointUnverifiedReason::UnsafeDirectory,
            ));
        }
        #[cfg(test)]
        if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::GateFenceStat) {
            crate::unix_common::fault::inject(crate::unix_common::fault::Failure::GateEntryStat);
        }
        if !gate_entry_is_current(&self.directories.records, &self.gate)? {
            return Err(NamespaceError::Unverified(
                EndpointUnverifiedReason::CoordinatorReplaced,
            ));
        }
        Ok(())
    }
}

fn open_gate(directory: &EndpointDirectory, create: bool) -> Result<File, NamespaceError> {
    if create {
        match directory.open_file(
            &gate_name(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        ) {
            Ok(Some(file)) => {
                verify_gate_file(&file)?;
                return Ok(file);
            }
            Ok(None) => unreachable!("O_CREAT openat must return a file"),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(NamespaceError::Io(error)),
        }
    }
    let file = directory
        .open_file(&gate_name(), libc::O_RDWR, 0o600)
        .map_err(NamespaceError::Io)?
        .ok_or(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorMissing,
        ))?;
    verify_gate_file(&file)?;
    Ok(file)
}

fn verify_gate_file(file: &File) -> Result<(), NamespaceError> {
    let stat = fstat(file.as_raw_fd()).map_err(NamespaceError::Io)?;
    if stat.st_uid != unsafe { libc::geteuid() } {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::ForeignOwner,
        ));
    }
    if !stat_is(&stat, libc::S_IFREG) || stat.st_mode as libc::mode_t & 0o677 != 0o600 {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::InvalidOwnership,
        ));
    }
    Ok(())
}

fn try_flock_fd(fd: libc::c_int, operation: libc::c_int) -> Result<(), NamespaceError> {
    loop {
        if unsafe { libc::flock(fd, operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(NamespaceError::Busy);
        }
        return Err(NamespaceError::Io(error));
    }
}

fn lock_file(file: File, operation: libc::c_int) -> Result<FlockGuard, NamespaceError> {
    try_flock_fd(file.as_raw_fd(), operation)?;
    Ok(FlockGuard(file))
}

fn gate_entry_is_current(directory: &EndpointDirectory, gate: &File) -> io::Result<bool> {
    #[cfg(test)]
    if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::GateFstat) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let opened = fstat(gate.as_raw_fd())?;
    // The coordinator inode is a long-lived constant: it is never unlinked by
    // this protocol and a replacement entry is always unverifiable.
    #[cfg(test)]
    if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::GateEntryStat) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(directory
        .stat(&gate_name())?
        .is_some_and(|current| same_file(&opened, &current)))
}

/// Whether a namespace already holds endpoint objects.
///
/// A namespace without an identity marker can only be adopted after the scan
/// reaches EOF without finding an endpoint object.
fn has_endpoint_entries(
    entries: impl Iterator<Item = io::Result<fs::DirEntry>>,
) -> io::Result<bool> {
    for entry in entries {
        let name = entry?.file_name();
        let bytes = name.as_bytes();
        if is_endpoint_stem(bytes)
            || bytes
                .strip_suffix(LEASE_SUFFIX.as_bytes())
                .is_some_and(is_endpoint_stem)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Recognize a different format from its unchanged magic and independent
/// version byte. The remaining bytes are never interpreted across formats.
fn reject_other_namespace_format(file: &File) -> Result<(), NamespaceError> {
    if file.metadata().map_err(NamespaceError::Io)?.len() < 9 {
        return Ok(());
    }
    let mut header = [0_u8; 9];
    file.read_exact_at(&mut header, 0)
        .map_err(NamespaceError::Io)?;
    if &header[..8] == GATE_MAGIC && header[8] != c2_config::UNIX_NAMESPACE_FORMAT_VERSION {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::UnsupportedNamespaceFormat,
        ));
    }
    Ok(())
}

fn gate_nonce(gate: &File) -> Result<[u8; 16], NamespaceError> {
    let bytes = read_bounded(gate, GATE_IDENTITY_LEN).map_err(NamespaceError::Io)?;
    let Some(bytes) = bytes.filter(|bytes| {
        bytes.len() == GATE_IDENTITY_LEN && &bytes[..8] == GATE_MAGIC && bytes[8] == GATE_VERSION
    }) else {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorReplaced,
        ));
    };
    Ok(bytes[9..25].try_into().unwrap())
}

fn write_marker(directory: &EndpointDirectory, gate: &File) -> Result<(), NamespaceError> {
    // Only first initialization, under the gate and after a complete scan,
    // may assign an identity. A marker-bearing empty/replaced gate is rejected
    // when opening the marker and never reaches this path.
    if gate.metadata().map_err(NamespaceError::Io)?.len() == 0 {
        let mut identity = Vec::with_capacity(GATE_IDENTITY_LEN);
        identity.extend_from_slice(GATE_MAGIC);
        identity.push(GATE_VERSION);
        identity.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        gate.write_all_at(&identity, 0)
            .map_err(NamespaceError::Io)?;
        gate.sync_all().map_err(NamespaceError::Io)?;
    }
    let nonce = gate_nonce(gate)?;
    let stat = fstat(gate.as_raw_fd()).map_err(NamespaceError::Io)?;
    let mut bytes = Vec::with_capacity(MARKER_LEN);
    bytes.extend_from_slice(GATE_MAGIC);
    bytes.push(GATE_VERSION);
    bytes.extend_from_slice(&(stat.st_ino as u64).to_le_bytes());
    bytes.extend_from_slice(&nonce);
    let mut file = directory
        .open_file(
            &marker_name(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(NamespaceError::Io)?
        .ok_or_else(|| {
            NamespaceError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "marker open returned no file",
            ))
        })?;
    let result = (|| -> io::Result<()> {
        let marker_stat = fstat(file.as_raw_fd())?;
        if marker_stat.st_mode as libc::mode_t & 0o477 != 0o400 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "created namespace marker is not private and owner-readable",
            ));
        }
        file.write_all(&bytes)?;
        file.set_len(bytes.len() as u64)?;
        file.sync_all()
    })();
    if let Err(error) = result {
        let _ = directory.unlink(&marker_name());
        return Err(NamespaceError::Io(error));
    }
    Ok(())
}

fn open_verified_marker(directory: &EndpointDirectory) -> Result<File, NamespaceError> {
    let stat = directory
        .stat(&marker_name())
        .map_err(NamespaceError::Io)?
        .ok_or(NamespaceError::Unverified(
            EndpointUnverifiedReason::InitializationIncomplete,
        ))?;
    if stat_is(&stat, libc::S_IFLNK) {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::Symlink,
        ));
    }
    if !stat_is(&stat, libc::S_IFREG)
        || stat.st_uid != unsafe { libc::geteuid() }
        || stat.st_mode as libc::mode_t & 0o477 != 0o400
    {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorReplaced,
        ));
    }
    let file = directory
        .open_file(&marker_name(), libc::O_RDONLY, 0)
        .map_err(NamespaceError::Io)?
        .ok_or(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorReplaced,
        ))?;
    let opened = fstat(file.as_raw_fd()).map_err(NamespaceError::Io)?;
    if !same_file(&stat, &opened) {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorReplaced,
        ));
    }
    Ok(file)
}

fn validate_marker_contents(gate: &File, marker: &File) -> Result<(), NamespaceError> {
    let Some(bytes) = read_bounded(marker, MARKER_LEN).map_err(NamespaceError::Io)? else {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorReplaced,
        ));
    };
    let gate_stat = fstat(gate.as_raw_fd()).map_err(NamespaceError::Io)?;
    let decoded =
        marker_matches_gate_inode(&bytes, &gate_stat) && bytes[17..33] == gate_nonce(gate)?;
    if !decoded {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::CoordinatorReplaced,
        ));
    }
    Ok(())
}

// Check the stored fields before reading the live gate nonce, preserving the
// original refusal/error order. Device numbers are not persistent identities.
fn marker_matches_gate_inode(bytes: &[u8], gate_stat: &libc::stat) -> bool {
    bytes.len() == MARKER_LEN
        && &bytes[..8] == GATE_MAGIC
        && bytes[8] == GATE_VERSION
        && u64::from_le_bytes(bytes[9..17].try_into().unwrap()) == gate_stat.st_ino as u64
}

/// Verifies that a lease entry is a private regular file naming the open file.
fn verify_lease_entry(
    directory: &EndpointDirectory,
    name: &CString,
    file: &File,
) -> Result<libc::stat, NamespaceError> {
    let opened = fstat(file.as_raw_fd());
    #[cfg(test)]
    let opened =
        if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::VerifyLeaseFstat)
        {
            Err(io::Error::from_raw_os_error(libc::EIO))
        } else {
            opened
        };
    let opened = opened?;
    if stat_is(&opened, libc::S_IFLNK) {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::Symlink,
        ));
    }
    if !stat_is(&opened, libc::S_IFREG)
        || opened.st_uid != unsafe { libc::geteuid() }
        || opened.st_mode as libc::mode_t & 0o677 != 0o600
    {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::InvalidOwnership,
        ));
    }
    let current = directory.stat(name);
    #[cfg(test)]
    let current = if crate::unix_common::fault::take_if(
        crate::unix_common::fault::Failure::VerifyLeaseStat,
    ) {
        Err(io::Error::from_raw_os_error(libc::EIO))
    } else {
        current
    };
    let current = current?.ok_or(NamespaceError::Unverified(
        EndpointUnverifiedReason::InvalidOwnership,
    ))?;
    if !same_file(&opened, &current) {
        return Err(NamespaceError::Unverified(
            EndpointUnverifiedReason::InvalidOwnership,
        ));
    }
    Ok(opened)
}

fn lease_entry_unverified(stat: &libc::stat) -> Option<EndpointUnverifiedReason> {
    if stat_is(stat, libc::S_IFLNK) {
        Some(EndpointUnverifiedReason::Symlink)
    } else if !stat_is(stat, libc::S_IFREG) || stat.st_mode as libc::mode_t & 0o677 != 0o600 {
        Some(EndpointUnverifiedReason::InvalidOwnership)
    } else if stat.st_uid != unsafe { libc::geteuid() } {
        Some(EndpointUnverifiedReason::ForeignOwner)
    } else {
        None
    }
}

fn open_lease(directory: &EndpointDirectory, name: &CString) -> io::Result<Option<File>> {
    directory.open_file(name, libc::O_RDWR, 0o600)
}

fn try_lock_lease(file: &File) -> io::Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn namespace_reap_error(error: NamespaceError) -> EndpointReapResult {
    match error {
        NamespaceError::Absent => EndpointReapResult::AlreadyAbsent,
        NamespaceError::Busy | NamespaceError::DirectoryBusy => EndpointReapResult::Busy,
        NamespaceError::Unverified(reason) => EndpointReapResult::Unverified(reason),
        NamespaceError::Io(error) => EndpointReapResult::IoError(error),
    }
}

fn namespace_inspection_error(error: NamespaceError) -> EndpointInspection {
    match error {
        NamespaceError::Absent => EndpointInspection::Absent,
        NamespaceError::Busy | NamespaceError::DirectoryBusy => EndpointInspection::IoError(
            io::Error::new(io::ErrorKind::WouldBlock, "managed namespace gate is busy"),
        ),
        NamespaceError::Unverified(reason) => EndpointInspection::Unverified(reason),
        NamespaceError::Io(error) => EndpointInspection::IoError(error),
    }
}

fn namespace_bind_error(error: NamespaceError) -> io::Error {
    match error {
        NamespaceError::Absent => io::Error::new(
            io::ErrorKind::NotFound,
            "managed endpoint namespace is absent",
        ),
        NamespaceError::Busy => io::Error::new(
            io::ErrorKind::WouldBlock,
            "managed endpoint namespace gate is busy",
        ),
        NamespaceError::DirectoryBusy => io::Error::new(
            io::ErrorKind::WouldBlock,
            "managed endpoint namespace directory is busy",
        ),
        NamespaceError::Unverified(reason) => unverified_bind_error(reason),
        NamespaceError::Io(error) => error,
    }
}

fn unverified_bind_error(reason: EndpointUnverifiedReason) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn endpoint_in_use() -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrInUse,
        "managed IPC endpoint already has an active listener or held lease",
    )
}

fn identity_of(stat: &libc::stat) -> SocketIdentity {
    SocketIdentity::from_stat(stat)
}

fn verified_socket_stat(
    directory: &EndpointDirectory,
    names: &EndpointNames,
) -> io::Result<libc::stat> {
    let stat = directory
        .stat(&names.socket)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bound socket disappeared"))?;
    if let Some(reason) = socket_unverified(&stat) {
        return Err(unverified_bind_error(reason));
    }
    Ok(stat)
}

/// Retry a non-blocking lock acquisition under the caller's deadline, or
/// retain the default 50-attempt guard for cleanup and callers without a
/// startup budget.
fn retry_bounded<T>(
    deadline: Option<std::time::Instant>,
    mut step: impl FnMut() -> Result<T, NamespaceError>,
) -> Result<T, NamespaceError> {
    const ATTEMPTS: usize = 50;
    let pause = std::time::Duration::from_millis(2);
    let mut attempts = 0;
    let mut last_busy = NamespaceError::Busy;
    loop {
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(last_busy);
        }
        match step() {
            Ok(value) => return Ok(value),
            Err(error @ (NamespaceError::Busy | NamespaceError::DirectoryBusy)) => {
                last_busy = error;
            }
            Err(error) => return Err(error),
        }
        attempts += 1;
        let wait = match deadline {
            Some(deadline) => {
                pause.min(deadline.saturating_duration_since(std::time::Instant::now()))
            }
            None if attempts == ATTEMPTS => return Err(last_busy),
            None => pause,
        };
        std::thread::sleep(wait);
    }
}

fn open_root_bounded(
    root: &Path,
    create: bool,
    deadline: Option<std::time::Instant>,
) -> Result<ManagedNamespace, NamespaceError> {
    retry_bounded(deadline, || {
        ManagedNamespace::open_root(root, create, false)
    })
}

/// Binds the managed socket inside the exact verified directory.
///
/// The kernel must resolve the address against the directory *descriptor*, not
/// the absolute path that descriptor was opened from. Linux names the
/// descriptor through `/proc/self/fd/<fd>`; macOS has no such path for a socket
/// bind, so it switches a *dedicated short-lived thread's* working directory to
/// the verified descriptor, binds the bare relative name there, and lets the
/// thread exit. The caller's own thread directory is never touched, so an
/// existing per-thread cwd survives a bind unchanged. Every other Unix target
/// reports `Unsupported`. There is deliberately no fallback to the absolute
/// path: if the descriptor cannot carry the bind, the operation fails instead
/// of risking a socket in a replacement directory.
fn bind_in_verified_directory(
    namespace: &ManagedNamespace,
    names: &EndpointNames,
) -> io::Result<socket2::Socket> {
    let directory = namespace.directory();
    if let Some(path) = dirfd_relative_socket_path(directory, &names.socket_os) {
        return crate::unix_common::bind_socket(&path);
    }
    crate::unix_common::bind_in_directory_on_thread(directory, &names.socket_os)
}

/// Removes a stale managed socket only when the lease record proves the exact
/// current inode is the previous owner's. A failed connect never authorizes
/// removal on its own.
fn remove_stale_managed_socket(
    namespace: &ManagedNamespace,
    endpoint: &LocalEndpoint,
    names: &EndpointNames,
    lease: &File,
    lease_created: bool,
) -> io::Result<()> {
    let Some(socket_stat) = namespace.directories.socket_stat(&names.socket)? else {
        return Ok(());
    };
    if let Some(reason) = socket_unverified(&socket_stat) {
        return Err(unverified_bind_error(reason));
    }
    if probe_listener_is_live(namespace.directories.socket_directory()?, &names.socket_os)? {
        return Err(endpoint_in_use());
    }
    if lease_created {
        return Err(unverified_bind_error(
            EndpointUnverifiedReason::MissingOwnership,
        ));
    }
    let Some(record) = read_record(lease)? else {
        return Err(unverified_bind_error(
            EndpointUnverifiedReason::InvalidRecord,
        ));
    };
    if !record_matches_endpoint(&record, endpoint) || record.identity != identity_of(&socket_stat) {
        return Err(unverified_bind_error(
            EndpointUnverifiedReason::RecordMismatch,
        ));
    }
    let opened_lock = fstat(lease.as_raw_fd())?;
    match crate::unix_common::unlink_verified(
        namespace.directories.socket_directory()?,
        &namespace.directories.records,
        names,
        &opened_lock,
        &socket_stat,
    ) {
        EndpointReapResult::Reaped | EndpointReapResult::AlreadyAbsent => Ok(()),
        EndpointReapResult::IoError(error) => Err(error),
        EndpointReapResult::Unverified(reason) => Err(unverified_bind_error(reason)),
        EndpointReapResult::StaleTarget => Err(unverified_bind_error(
            EndpointUnverifiedReason::RecordMismatch,
        )),
        EndpointReapResult::Busy => Err(endpoint_in_use()),
        EndpointReapResult::NotApplicable => unreachable!("Unix socket reap is applicable"),
    }
}

/// Retires one endpoint the caller still owns: verifies the recorded identity
/// against the current entries and unlinks socket and lease under the gate.
fn retire_owned(
    namespace: &ManagedNamespace,
    endpoint: &LocalEndpoint,
    lease: &File,
    expected: &OwnerRecord,
) -> EndpointReapResult {
    if let Err(error) = namespace.gate_still_named() {
        return namespace_reap_error(error);
    }
    let names = match managed_names(endpoint) {
        Ok(names) => names,
        Err(error) => return EndpointReapResult::IoError(error),
    };
    let opened_lock = match verify_lease_entry(&namespace.directories.records, &names.lock, lease) {
        Ok(stat) => stat,
        Err(error) => return namespace_reap_error(error),
    };
    match read_record(lease) {
        Ok(Some(record)) if record == *expected => {}
        Ok(Some(_)) => return EndpointReapResult::StaleTarget,
        Ok(None) => return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidRecord),
        Err(error) => return EndpointReapResult::IoError(error),
    }
    let socket_stat = match namespace.directories.socket_stat(&names.socket) {
        Ok(stat) => stat,
        Err(error) => return EndpointReapResult::IoError(error),
    };
    if let Some(socket_stat) = socket_stat {
        if let Some(reason) = socket_unverified(&socket_stat) {
            return EndpointReapResult::Unverified(reason);
        }
        if identity_of(&socket_stat) != expected.identity {
            return EndpointReapResult::StaleTarget;
        }
        match crate::unix_common::unlink_verified(
            namespace.directory(),
            &namespace.directories.records,
            &names,
            &opened_lock,
            &socket_stat,
        ) {
            EndpointReapResult::Reaped | EndpointReapResult::AlreadyAbsent => {}
            other => return other,
        }
    }
    match namespace.directories.records.unlink(&names.lock) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return EndpointReapResult::IoError(error),
    }
    EndpointReapResult::Reaped
}

fn retire_listener_with_namespace(
    namespace: &ManagedNamespace,
    directories_pin: Option<&NamespaceDirectories>,
    endpoint: &LocalEndpoint,
    lease: &Lease,
    record: &OwnerRecord,
) -> EndpointReapResult {
    if let Some(directories) = directories_pin {
        match directories.same_as(&namespace.directories) {
            Ok(true) => {}
            Ok(false) => {
                return EndpointReapResult::Unverified(EndpointUnverifiedReason::UnsafeDirectory);
            }
            Err(error) => return EndpointReapResult::IoError(error),
        }
    }
    retire_owned(namespace, endpoint, lease.file(), record)
}

/// The per-endpoint lease a listener holds for life.
///
/// `flock` locks are attached to the *open file description*, not the
/// descriptor. A `fork`/`dup`/`try_clone` duplicate therefore shares this
/// listener's OFD, and merely closing this descriptor would leave the flock
/// held until the last unrelated duplicate also closed. Retirement must release
/// ownership for *this* listener deterministically, so `release` issues an
/// explicit `LOCK_UN` on the OFD and then closes the local descriptor: a
/// duplicate that outlives the listener can no longer block a fresh bind or
/// reap, and this listener never extends ownership past its own close.
struct Lease(Option<File>);

impl Lease {
    fn file(&self) -> &File {
        self.0
            .as_ref()
            .expect("an armed lease always owns its descriptor")
    }

    /// Releases the lease flock and closes the local descriptor exactly once.
    ///
    /// `LOCK_UN` is issued before `close` on purpose: `close` alone cannot
    /// release a lock that another duplicate of the same OFD still refers to.
    fn release(&mut self) {
        if let Some(file) = self.0.take()
            && !c2_config::is_forked_child()
        {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            // `file` drops here, closing this listener's descriptor.
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A lease that is dropped without an explicit retire still must not
        // outlive its listener through a shared OFD.
        self.release();
    }
}

static DROP_RETIREMENTS_SUCCEEDED: AtomicUsize = AtomicUsize::new(0);
static DROP_RETIREMENTS_FAILED: AtomicUsize = AtomicUsize::new(0);

/// Writes Drop diagnostics without panicking when stderr is closed or broken.
fn write_drop_warning(message: &str) {
    let _ = io::Write::write_all(&mut io::stderr(), message.as_bytes());
}

fn observe_drop_retirement(
    endpoint_address: &str,
    outcome: &Result<EndpointReapResult, NamespaceError>,
) {
    match outcome {
        Ok(EndpointReapResult::Reaped | EndpointReapResult::AlreadyAbsent) => {
            DROP_RETIREMENTS_SUCCEEDED.fetch_add(1, Ordering::Relaxed);
        }
        Ok(outcome) => {
            DROP_RETIREMENTS_FAILED.fetch_add(1, Ordering::Relaxed);
            write_drop_warning(&format!(
                "Warning: could not retire local endpoint {endpoint_address} during Drop: {outcome:?}\n"
            ));
        }
        Err(error) => {
            DROP_RETIREMENTS_FAILED.fetch_add(1, Ordering::Relaxed);
            write_drop_warning(&format!(
                "Warning: could not open namespace to retire local endpoint {endpoint_address} during Drop: {error:?}\n"
            ));
        }
    }
}

/// The Drop worker retains ownership through its bounded attempt. Field order
/// releases the lease, then the namespace flock, then the gate pin.
struct DropRetirement {
    lease: Lease,
    _directory_lock: FlockGuard,
    _gate_pin: File,
    directories_pin: Option<NamespaceDirectories>,
    root: PathBuf,
    endpoint: LocalEndpoint,
    record: OwnerRecord,
    #[cfg(test)]
    retry_observer: Option<DropRetryObserver>,
}

#[cfg(test)]
struct DropRetryObserver {
    started: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
    finished: std::sync::mpsc::Sender<Result<EndpointReapResult, NamespaceError>>,
}

impl DropRetirement {
    fn run(self) {
        #[cfg(test)]
        if let Some(observer) = &self.retry_observer {
            observer.started.send(()).unwrap();
            observer.resume.recv().unwrap();
        }
        let endpoint_address = self.endpoint.address().to_owned();
        let outcome = open_root_bounded(&self.root, false, None).map(|namespace| {
            retire_listener_with_namespace(
                &namespace,
                self.directories_pin.as_ref(),
                &self.endpoint,
                &self.lease,
                &self.record,
            )
        });
        #[cfg(test)]
        let finished = self
            .retry_observer
            .as_ref()
            .map(|observer| observer.finished.clone());
        // Release lease, directory flock, and gate pin before diagnostic I/O.
        drop(self);
        observe_drop_retirement(&endpoint_address, &outcome);
        #[cfg(test)]
        if let Some(finished) = finished {
            let _ = finished.send(outcome);
        }
    }
}

/// Rolls back only the lease created by this bind, while its gate and file
/// descriptor are still held. Existing slots never acquire this authority.
struct BindLeaseGuard<'a> {
    namespace: &'a ManagedNamespace,
    names: &'a EndpointNames,
    lease: &'a File,
    created: bool,
    socket_bound: bool,
}

impl Drop for BindLeaseGuard<'_> {
    fn drop(&mut self) {
        if c2_config::is_forked_child() {
            return;
        }
        if !self.created
            || self.namespace.gate_still_named().is_err()
            || verify_lease_entry(
                &self.namespace.directories.records,
                &self.names.lock,
                self.lease,
            )
            .is_err()
            || try_lock_lease(self.lease).is_err()
        {
            return;
        }
        // After bind, the socket guard runs first. Preserve the lease if that
        // socket could not be withdrawn, including an unverified replacement.
        if self.socket_bound
            && !matches!(
                self.namespace.directories.socket_stat(&self.names.socket),
                Ok(None)
            )
        {
            return;
        }
        let _ = self.namespace.directories.records.unlink(&self.names.lock);
    }
}

/// A bound managed listener: the socket, its lease handle, and the record
/// written at bind time.
pub(crate) struct ManagedListener {
    inner: Option<tokio::net::UnixListener>,
    endpoint: LocalEndpoint,
    identity: SocketIdentity,
    record: OwnerRecord,
    root: PathBuf,
    // Release in order: endpoint lease, namespace flock, original gate pin.
    lease: Option<Lease>,
    directory_lock: Option<FlockGuard>,
    // Pin the original OS coordinator object for the entire listener lifetime,
    // including a close/drop that cannot reacquire its named gate. Namespace
    // Drop releases the shared OFD flock; this descriptor holds only the inode.
    _gate_pin: Option<File>,
    directories_pin: Option<NamespaceDirectories>,
    #[cfg(test)]
    gate_identity: SocketIdentity,
    #[cfg(test)]
    retry_observer: Option<DropRetryObserver>,
    cleaned: bool,
}

impl ManagedListener {
    pub fn bind_until(
        endpoint: &LocalEndpoint,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Self> {
        bind_managed(endpoint, deadline)
    }
    pub(crate) fn credential(&self) -> EndpointCredential {
        EndpointCredential::unix_managed(
            self.endpoint.clone(),
            self.identity,
            self.record.incarnation,
        )
    }

    pub(crate) async fn accept(&mut self) -> io::Result<tokio::net::UnixStream> {
        match self.inner.as_mut() {
            Some(inner) => inner.accept().await.map(|(stream, _)| stream),
            None => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "managed listener is already closed",
            )),
        }
    }

    /// Explicit close: acquire the gate with a bounded retry, close the
    /// listening descriptor, verify and withdraw this instance's socket and
    /// lease, then release lease and gate.
    ///
    /// The wait is bounded on purpose. A coordinator held by another process is
    /// not a reason to stall the event loop forever, and an unretired slot is
    /// still safe: the complete record stays for the reaper. The listener
    /// descriptor always closes before the gate attempt, so this can never hold
    /// the listening socket open while waiting.
    pub(crate) fn close(mut self) -> EndpointReapResult {
        if let Err(error) = c2_config::ensure_owner_process() {
            return EndpointReapResult::IoError(io::Error::other(error));
        }
        self.cleaned = true;
        self.inner.take();
        let namespace = match open_root_bounded(&self.root, false, None) {
            Ok(namespace) => namespace,
            Err(error) => {
                // Even when the gate cannot be taken, this listener's ownership
                // ends here: release the lease flock and close the descriptor so
                // a duplicate cannot extend it. The complete record stays for
                // the reaper.
                self.lease.take();
                return namespace_reap_error(error);
            }
        };
        match self.lease.as_ref() {
            Some(lease) => retire_listener_with_namespace(
                &namespace,
                self.directories_pin.as_ref(),
                &self.endpoint,
                lease,
                &self.record,
            ),
            None => EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidOwnership),
        }
    }

    /// Close the listening descriptor, then try immediate retirement. Gate
    /// contention moves the lease to a short-lived thread that uses the same
    /// bounded wait as explicit close, without waiting on the Drop caller.
    /// A failed wait leaves the complete record for the reaper and releases
    /// the lease flock even when another descriptor shares its description.
    fn drop_bounded(&mut self) {
        if c2_config::is_forked_child() {
            // Tokio's listener destructor deregisters from the inherited
            // reactor. Leave this copy for the OS to close at process exit.
            std::mem::forget(self.inner.take());
            return;
        }
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        self.inner.take();
        let Some(lease) = self.lease.take() else {
            return;
        };
        match ManagedNamespace::open_root(&self.root, false, false) {
            Ok(namespace) => {
                let outcome = retire_listener_with_namespace(
                    &namespace,
                    self.directories_pin.as_ref(),
                    &self.endpoint,
                    &lease,
                    &self.record,
                );
                // Release gate, lease, directory flock, and gate pin before diagnostic I/O.
                drop(namespace);
                drop(lease);
                self.directory_lock.take();
                self._gate_pin.take();
                self.directories_pin.take();
                observe_drop_retirement(self.endpoint.address(), &Ok(outcome));
            }
            Err(NamespaceError::Busy) => {
                let retirement = DropRetirement {
                    lease,
                    _directory_lock: self
                        .directory_lock
                        .take()
                        .expect("bound listener locks its namespace"),
                    _gate_pin: self._gate_pin.take().expect("bound listener pins its gate"),
                    directories_pin: self.directories_pin.take(),
                    root: self.root.clone(),
                    endpoint: self.endpoint.clone(),
                    record: self.record.clone(),
                    #[cfg(test)]
                    retry_observer: self.retry_observer.take(),
                };
                if let Err(error) = std::thread::Builder::new()
                    .name("c2-local-drop-retire".into())
                    .spawn(move || retirement.run())
                {
                    DROP_RETIREMENTS_FAILED.fetch_add(1, Ordering::Relaxed);
                    write_drop_warning(&format!(
                        "Warning: could not start Drop retirement for local endpoint {}: {error}\n",
                        self.endpoint.address()
                    ));
                }
            }
            Err(error) => {
                drop(lease);
                self.directory_lock.take();
                self._gate_pin.take();
                self.directories_pin.take();
                observe_drop_retirement(self.endpoint.address(), &Err(error));
            }
        }
    }
    /// Test-only: simulate a process exit without destructors, leaving the
    /// socket and its complete record behind while releasing the lease flock.
    #[cfg(test)]
    pub(crate) fn abandon_for_test(mut self) -> OwnerRecord {
        self.cleaned = true;
        self.inner.take();
        self.lease.take();
        self.record.clone()
    }

    /// Test-only: the coordinator inode this listener bound under, so a test can
    /// prove every concurrent first initialization shared one gate.
    #[cfg(test)]
    pub(crate) fn gate_identity_for_test(&self) -> SocketIdentity {
        self.gate_identity
    }

    /// Test-only: a real duplicate of *this listener's* lease open file
    /// description, standing in for a descriptor inherited across `fork`. The
    /// returned `File` shares the flock with the listener, so releasing the
    /// listener must be observable while the duplicate stays open.
    #[cfg(test)]
    pub(crate) fn duplicate_lease_fd_for_test(&self) -> File {
        let lease = self
            .lease
            .as_ref()
            .expect("a bound listener always holds its lease")
            .file();
        lease.try_clone().expect("duplicating the lease descriptor")
    }
}

impl Drop for ManagedListener {
    fn drop(&mut self) {
        self.drop_bounded();
    }
}

/// Binds a managed-v2 endpoint under the fixed coordinator gate.
fn bind_managed(
    endpoint: &LocalEndpoint,
    deadline: Option<std::time::Instant>,
) -> io::Result<ManagedListener> {
    c2_config::ensure_owner_process().map_err(io::Error::other)?;
    let root = Path::new(endpoint.os_name()).parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "endpoint has no namespace directory",
        )
    })?;
    bind_at(endpoint, root, deadline)
}

#[cfg(test)]
pub(crate) fn bind_managed_at(
    endpoint: &LocalEndpoint,
    root: &Path,
) -> io::Result<ManagedListener> {
    bind_at(endpoint, root, None)
}

fn bind_at(
    endpoint: &LocalEndpoint,
    root: &Path,
    deadline: Option<std::time::Instant>,
) -> io::Result<ManagedListener> {
    if Path::new(endpoint.os_name()).parent() != Some(root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "endpoint context does not match namespace",
        ));
    }
    let (namespace, directory_lock) =
        ManagedNamespace::open_for_bind(root, deadline).map_err(namespace_bind_error)?;
    let gate_pin = namespace.gate.try_clone()?;
    // Declared before both rollback guards so rollback completes before
    // releasing the lease and directory flock.
    let directory_lock = directory_lock;
    let names = managed_names(endpoint)?;
    let (file, created) = match namespace.directories.records.open_file(
        &names.lock,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        0o600,
    ) {
        Ok(Some(file)) => (file, true),
        Ok(None) => unreachable!("O_CREAT openat must return a lease file"),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (
            open_lease(&namespace.directories.records, &names.lock)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "managed lease disappeared while opening",
                )
            })?,
            false,
        ),
        Err(error) => return Err(error),
    };
    let lease = Lease(Some(file));
    let mut lease_guard = BindLeaseGuard {
        namespace: &namespace,
        names: &names,
        lease: lease.file(),
        created,
        socket_bound: false,
    };
    if let Err(error) =
        verify_lease_entry(&namespace.directories.records, &names.lock, lease.file())
    {
        if created
            && namespace.gate_still_named().is_ok()
            && fstat(lease.file().as_raw_fd()).ok().is_some_and(|opened| {
                namespace
                    .directories
                    .records
                    .stat(&names.lock)
                    .ok()
                    .flatten()
                    .is_some_and(|current| same_file(&opened, &current))
            })
        {
            let _ = namespace.directories.records.unlink(&names.lock);
        }
        return Err(namespace_bind_error(error));
    }
    if let Err(error) = try_lock_lease(lease.file()) {
        return Err(if error.kind() == io::ErrorKind::WouldBlock {
            endpoint_in_use()
        } else {
            error
        });
    }
    #[cfg(test)]
    if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::LeaseAfterLock) {
        crate::unix_common::fault::retain_duplicate(lease.file());
        return Err(io::Error::other(
            "injected failure immediately after lease lock",
        ));
    }
    #[cfg(test)]
    for (failure, name) in [
        (
            crate::unix_common::fault::Failure::LeaseAfterReplacement,
            names.lock.clone(),
        ),
        (
            crate::unix_common::fault::Failure::LeaseAfterGateReplacement,
            gate_name(),
        ),
    ] {
        if crate::unix_common::fault::take_if(failure) {
            namespace
                .directories
                .records
                .replace_entry_with_file_for_test(&name)?;
            return Err(io::Error::other("injected replacement after lease lock"));
        }
    }
    remove_stale_managed_socket(&namespace, endpoint, &names, lease.file(), created)?;
    // The socket must be created in the directory this call verified. Re-check
    // the gate identity after the stale-socket work, then bind through the
    // verified descriptor: an absolute path could have been redirected to a
    // replacement directory by a concurrent rename in between.
    namespace.gate_still_named().map_err(namespace_bind_error)?;
    let socket = bind_in_verified_directory(&namespace, &names)?;
    lease_guard.socket_bound = true;
    // Everything after a successful bind either completes initialization or
    // withdraws the exact object this call created. The guard never trusts the
    // record it may have failed to write.
    let mut guard = BoundSocketGuard::capture(
        namespace.directory(),
        &namespace.directories.records,
        &names,
        lease.file(),
    )?;
    namespace.gate_still_named().map_err(namespace_bind_error)?;
    listen_verified_socket(&socket, namespace.directory(), &names, &guard)?;
    socket.set_nonblocking(true)?;
    let std_listener: std::os::unix::net::UnixListener = socket.into();
    let inner = tokio::net::UnixListener::from_std(std_listener)?;
    let socket_stat = verified_socket_stat(namespace.directories.socket_directory()?, &names)?;
    if !guard.matches(&socket_stat) {
        return Err(unverified_bind_error(
            EndpointUnverifiedReason::RecordMismatch,
        ));
    }
    let identity = identity_of(&socket_stat);
    let record = OwnerRecord {
        address: endpoint.address().to_owned(),
        incarnation: uuid::Uuid::new_v4().into_bytes(),
        identity,
    };
    #[cfg(test)]
    {
        use crate::unix_common::fault;
        if fault::take_if(fault::Failure::ManagedRecordWriteAfterReplacement) {
            // Simulate a foreign object taking the socket entry between bind and
            // record write. The record then cannot describe this bind's socket,
            // and rollback must leave the foreign object in place.
            namespace
                .directory()
                .replace_entry_with_file_for_test(&names.socket)?;
        }
    }
    write_record(lease.file(), &record)?;
    // The recorded identity must still name the entry this bind created. A
    // foreign replacement stays in place and is never withdrawn by rollback.
    match verified_socket_stat(namespace.directories.socket_directory()?, &names) {
        Ok(current) if guard.matches(&current) && identity_of(&current) == identity => {}
        Ok(_) => {
            return Err(unverified_bind_error(
                EndpointUnverifiedReason::RecordMismatch,
            ));
        }
        Err(error) => return Err(error),
    }
    #[cfg(test)]
    let gate_identity =
        SocketIdentity::from_stat(&fstat(namespace.gate.as_raw_fd()).map_err(|error| error)?);
    guard.disarm();
    drop(guard);
    lease_guard.created = false;
    drop(lease_guard);
    Ok(ManagedListener {
        inner: Some(inner),
        endpoint: endpoint.clone(),
        identity,
        record,
        root: root.to_owned(),
        lease: Some(lease),
        directory_lock: Some(directory_lock),
        _gate_pin: Some(gate_pin),
        directories_pin: namespace
            .directories
            .split()
            .then(|| namespace.directories.clone()),
        #[cfg(test)]
        gate_identity,
        #[cfg(test)]
        retry_observer: None,
        cleaned: false,
    })
}

fn slot_name(stem: &OsStr, suffix: &str) -> io::Result<CString> {
    let mut name = stem.as_bytes().to_vec();
    name.extend_from_slice(suffix.as_bytes());
    CString::new(name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "managed slot name contains NUL",
        )
    })
}

/// Reads the owner record from a lease entry without locking it.
pub(crate) fn read_lease_record(
    namespace: &ManagedNamespace,
    stem: &OsStr,
) -> Result<Option<OwnerRecord>, NamespaceError> {
    let mut lease = stem.as_bytes().to_vec();
    lease.extend_from_slice(LEASE_SUFFIX.as_bytes());
    let name = CString::new(lease)
        .map_err(|_| NamespaceError::Unverified(EndpointUnverifiedReason::InvalidRecord))?;
    let stat = namespace.directories.records.stat(&name);
    #[cfg(test)]
    let stat =
        if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::ReadLeaseStat) {
            Err(io::Error::from_raw_os_error(libc::EIO))
        } else {
            stat
        };
    let Some(stat) = stat? else {
        return Ok(None);
    };
    if let Some(reason) = lease_entry_unverified(&stat) {
        return Err(NamespaceError::Unverified(reason));
    }
    let file = open_lease(&namespace.directories.records, &name);
    #[cfg(test)]
    let file =
        if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::ReadLeaseOpen) {
            Err(io::Error::from_raw_os_error(libc::EIO))
        } else {
            file
        };
    let Some(file) = file? else {
        return Ok(None);
    };
    let _ = verify_lease_entry(&namespace.directories.records, &name, &file)?;
    let record = read_record(&file);
    #[cfg(test)]
    let record = if crate::unix_common::fault::take_if(
        crate::unix_common::fault::Failure::ReadLeaseRecord,
    ) {
        Err(io::Error::from_raw_os_error(libc::EIO))
    } else {
        record
    };
    let record = record?.ok_or(NamespaceError::Unverified(
        EndpointUnverifiedReason::InvalidRecord,
    ))?;
    Ok(Some(record))
}

/// Shared reap core. `expected` carries the credential proof for a public reap;
/// a sweep passes the proof read from the slot record itself.
fn reap_locked(
    namespace: &ManagedNamespace,
    endpoint: &LocalEndpoint,
    expected: (SocketIdentity, [u8; 16]),
) -> EndpointReapResult {
    let names = match managed_names(endpoint) {
        Ok(names) => names,
        Err(error) => return EndpointReapResult::IoError(error),
    };
    let socket_stat = match namespace.directories.socket_stat(&names.socket) {
        Ok(stat) => stat,
        Err(error) => return EndpointReapResult::IoError(error),
    };
    if let Some(stat) = &socket_stat {
        if let Some(reason) = socket_unverified(stat) {
            return EndpointReapResult::Unverified(reason);
        }
    }
    let lease_stat = match namespace.directories.records.stat(&names.lock) {
        Ok(stat) => stat,
        Err(error) => return EndpointReapResult::IoError(error),
    };
    let Some(lease_stat) = lease_stat else {
        return match socket_stat {
            None => match namespace.gate_still_named() {
                Ok(()) => EndpointReapResult::AlreadyAbsent,
                Err(error) => namespace_reap_error(error),
            },
            Some(_) => EndpointReapResult::Unverified(EndpointUnverifiedReason::MissingOwnership),
        };
    };
    if let Some(reason) = lease_entry_unverified(&lease_stat) {
        return EndpointReapResult::Unverified(reason);
    }
    let Some(lease) = (match open_lease(&namespace.directories.records, &names.lock) {
        Ok(lease) => lease,
        Err(error) => return EndpointReapResult::IoError(error),
    }) else {
        return EndpointReapResult::Unverified(EndpointUnverifiedReason::MissingOwnership);
    };
    let opened_lock = match verify_lease_entry(&namespace.directories.records, &names.lock, &lease)
    {
        Ok(stat) => stat,
        Err(error) => return namespace_reap_error(error),
    };
    let lease = match try_lock_lease(&lease) {
        Ok(()) => FlockGuard(lease),
        Err(error) => {
            return if error.kind() == io::ErrorKind::WouldBlock {
                EndpointReapResult::Busy
            } else {
                EndpointReapResult::IoError(error)
            };
        }
    };
    #[cfg(test)]
    if crate::unix_common::fault::take_if(crate::unix_common::fault::Failure::ReapAfterLeaseLock) {
        crate::unix_common::fault::retain_duplicate(&lease);
    }
    #[cfg(test)]
    if crate::unix_common::fault::take_if(
        crate::unix_common::fault::Failure::ReapAfterLeaseLockThenFinalStat,
    ) {
        crate::unix_common::fault::retain_duplicate(&lease);
        crate::unix_common::fault::inject(crate::unix_common::fault::Failure::FinalLeaseStat);
    }
    let record = match read_record(&lease) {
        Ok(Some(record)) => record,
        Ok(None) => return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidRecord),
        Err(error) => return EndpointReapResult::IoError(error),
    };
    if !record_matches_endpoint(&record, endpoint) {
        return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidRecord);
    }
    if (record.identity, record.incarnation) != expected {
        return EndpointReapResult::StaleTarget;
    }
    match socket_stat {
        None => {
            // A valid old record whose socket is already gone may still retire
            // its lease; there is no socket object to compare against.
            let current = match namespace.directories.records.stat(&names.lock) {
                Ok(Some(stat)) => stat,
                Ok(None) => {
                    return match namespace.gate_still_named() {
                        Ok(()) => EndpointReapResult::AlreadyAbsent,
                        Err(error) => namespace_reap_error(error),
                    };
                }
                Err(error) => return EndpointReapResult::IoError(error),
            };
            if let Err(error) = namespace.gate_still_named() {
                return namespace_reap_error(error);
            }
            if !same_file(&opened_lock, &current) {
                return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidOwnership);
            }
            match namespace.directories.records.unlink(&names.lock) {
                Ok(()) => EndpointReapResult::Reaped,
                Err(error) if error.kind() == io::ErrorKind::NotFound => EndpointReapResult::Reaped,
                Err(error) => EndpointReapResult::IoError(error),
            }
        }
        Some(socket_stat) => {
            if identity_of(&socket_stat) != record.identity {
                return EndpointReapResult::StaleTarget;
            }
            if let Err(error) = namespace.gate_still_named() {
                return namespace_reap_error(error);
            }
            match crate::unix_common::unlink_verified(
                namespace.directory(),
                &namespace.directories.records,
                &names,
                &opened_lock,
                &socket_stat,
            ) {
                EndpointReapResult::Reaped | EndpointReapResult::AlreadyAbsent => {}
                other => return other,
            }
            match namespace.directories.records.unlink(&names.lock) {
                Ok(()) => EndpointReapResult::Reaped,
                Err(error) if error.kind() == io::ErrorKind::NotFound => EndpointReapResult::Reaped,
                Err(error) => EndpointReapResult::IoError(error),
            }
        }
    }
}

/// Maintenance tries the gate without waiting so a busy slot cannot stall
/// the rest of a sweep. The public entry point has matched the address.
pub(crate) fn reap_managed(credential: &EndpointCredential) -> EndpointReapResult {
    let endpoint = credential.endpoint();
    let root = match Path::new(endpoint.os_name()).parent() {
        Some(root) => root,
        None => {
            return EndpointReapResult::IoError(io::Error::new(
                io::ErrorKind::InvalidData,
                "endpoint has no namespace directory",
            ));
        }
    };
    let namespace = match ManagedNamespace::open_root(root, false, false) {
        Ok(namespace) => namespace,
        Err(error) => return namespace_reap_error(error),
    };
    reap_locked(
        &namespace,
        endpoint,
        (credential.identity(), credential.incarnation()),
    )
}

/// Reaps one slot found by a sweep. The slot record itself is the proof. The
/// gate is only tried, never waited for, so a foreign holder cannot block the
/// round.
#[cfg(test)]
pub(crate) fn reap_slot(context: &LocalEndpointContext, stem: &OsStr) -> EndpointReapResult {
    reap_slot_with_directory(context, stem, None)
}

fn reap_slot_with_directory(
    context: &LocalEndpointContext,
    stem: &OsStr,
    expected_directory: Option<&NamespaceDirectories>,
) -> EndpointReapResult {
    let anchor = match context.endpoint("ipc://c2-endpoint-sweep") {
        Ok(endpoint) => endpoint,
        Err(error) => return EndpointReapResult::IoError(error),
    };
    let root = Path::new(anchor.os_name())
        .parent()
        .expect("derived Unix endpoint has a parent");
    let namespace = match ManagedNamespace::open_root(root, false, false) {
        Ok(namespace) => namespace,
        Err(error) => return namespace_reap_error(error),
    };
    // A sweep must stay attached to the directory it opened. If replacement
    // happens between its batch check and this gate open, do not adopt even a
    // complete record in the replacement namespace.
    if let Some(expected) = expected_directory {
        match expected.same_as(&namespace.directories) {
            Ok(true) => {}
            Ok(false) => {
                return EndpointReapResult::Unverified(EndpointUnverifiedReason::UnsafeDirectory);
            }
            Err(error) => return EndpointReapResult::IoError(error),
        }
    }
    let record = match read_lease_record(&namespace, stem) {
        Ok(Some(record)) => record,
        Ok(None) => {
            // A socket without any lease is an unregistered object, not proof
            // that the slot is already clean.
            let socket = slot_name(stem, "").and_then(|name| {
                let stat = namespace.directories.socket_stat(&name);
                #[cfg(test)]
                let stat = if crate::unix_common::fault::take_if(
                    crate::unix_common::fault::Failure::MissingLeaseSocketStat,
                ) {
                    Err(io::Error::from_raw_os_error(libc::EIO))
                } else {
                    stat
                };
                stat
            });
            return match socket {
                Ok(Some(_)) => {
                    EndpointReapResult::Unverified(EndpointUnverifiedReason::MissingOwnership)
                }
                Ok(None) => EndpointReapResult::AlreadyAbsent,
                Err(error) => EndpointReapResult::IoError(error),
            };
        }
        Err(error) => return namespace_reap_error(error),
    };
    let address = record.address.clone();
    let Ok(endpoint) = context.endpoint(&address) else {
        return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidRecord);
    };
    let Ok(stem_expected) = endpoint_stem(&endpoint) else {
        return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidRecord);
    };
    if stem_expected != stem {
        return EndpointReapResult::Unverified(EndpointUnverifiedReason::InvalidRecord);
    }
    reap_locked(&namespace, &endpoint, (record.identity, record.incarnation))
}

pub(crate) fn inspect_managed(endpoint: &LocalEndpoint) -> EndpointInspection {
    let root = match Path::new(endpoint.os_name()).parent() {
        Some(root) => root.to_owned(),
        None => {
            return EndpointInspection::IoError(io::Error::new(
                io::ErrorKind::InvalidData,
                "endpoint has no namespace directory",
            ));
        }
    };
    inspect_managed_at(endpoint, &root)
}

/// Read-only inspection against an explicit managed namespace root. Like the
/// reaper it only tries the gate, so a busy coordinator becomes an observable
/// `WouldBlock` inspection instead of an unbounded wait.
pub(crate) fn inspect_managed_at(endpoint: &LocalEndpoint, root: &Path) -> EndpointInspection {
    if Path::new(endpoint.os_name()).parent() != Some(root) {
        return EndpointInspection::Unverified(EndpointUnverifiedReason::RecordMismatch);
    }
    let namespace = match ManagedNamespace::open_root(root, false, false) {
        Ok(namespace) => namespace,
        Err(error) => return namespace_inspection_error(error),
    };
    let names = match managed_names(endpoint) {
        Ok(names) => names,
        Err(error) => return EndpointInspection::IoError(error),
    };
    let socket_stat = match namespace.directories.socket_stat(&names.socket) {
        Ok(Some(stat)) => stat,
        Ok(None) => {
            return match namespace.gate_still_named() {
                Ok(()) => EndpointInspection::Absent,
                Err(error) => namespace_inspection_error(error),
            };
        }
        Err(error) => return EndpointInspection::IoError(error),
    };
    if let Some(reason) = socket_unverified(&socket_stat) {
        return EndpointInspection::Unverified(reason);
    }
    let lease_stat = match namespace.directories.records.stat(&names.lock) {
        Ok(Some(stat)) => stat,
        Ok(None) => {
            return EndpointInspection::Unverified(EndpointUnverifiedReason::MissingOwnership);
        }
        Err(error) => return EndpointInspection::IoError(error),
    };
    if let Some(reason) = lease_entry_unverified(&lease_stat) {
        return EndpointInspection::Unverified(reason);
    }
    let Some(lease) = (match open_lease(&namespace.directories.records, &names.lock) {
        Ok(lease) => lease,
        Err(error) => return EndpointInspection::IoError(error),
    }) else {
        return EndpointInspection::Unverified(EndpointUnverifiedReason::MissingOwnership);
    };
    let opened_lock = match verify_lease_entry(&namespace.directories.records, &names.lock, &lease)
    {
        Ok(stat) => stat,
        Err(error) => return namespace_inspection_error(error),
    };
    let record = match read_record(&lease) {
        Ok(Some(record)) => record,
        Ok(None) => return EndpointInspection::Unverified(EndpointUnverifiedReason::InvalidRecord),
        Err(error) => return EndpointInspection::IoError(error),
    };
    if !record_matches_endpoint(&record, endpoint) || record.identity != identity_of(&socket_stat) {
        return EndpointInspection::Unverified(EndpointUnverifiedReason::RecordMismatch);
    }
    // Re-verify both entries after reading so a concurrent replacement cannot
    // be reported as a present endpoint.
    #[cfg(test)]
    if crate::unix_common::fault::take_if(
        crate::unix_common::fault::Failure::InspectSocketReplacementThenLeaseStat,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let path = namespace.directory().path().join(&names.socket_os);
        fs::remove_file(&path).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        crate::unix_common::fault::inject(
            crate::unix_common::fault::Failure::InspectFinalLeaseStat,
        );
    }
    let current_socket = match namespace.directories.socket_stat(&names.socket) {
        Ok(Some(stat)) => stat,
        Ok(None) => {
            return match namespace.gate_still_named() {
                Ok(()) => EndpointInspection::Absent,
                Err(error) => namespace_inspection_error(error),
            };
        }
        Err(error) => return EndpointInspection::IoError(error),
    };
    let current_lock = namespace.directories.records.stat(&names.lock);
    #[cfg(test)]
    let current_lock = if crate::unix_common::fault::take_if(
        crate::unix_common::fault::Failure::InspectFinalLeaseStat,
    ) {
        Err(io::Error::from_raw_os_error(libc::EIO))
    } else {
        current_lock
    };
    // A socket identity already known to be wrong takes precedence over a
    // concurrent error while re-reading the lease entry.
    if !same_file(&socket_stat, &current_socket) || identity_of(&current_socket) != record.identity
    {
        return EndpointInspection::Unverified(EndpointUnverifiedReason::RecordMismatch);
    }
    let current_lock = match current_lock {
        Ok(stat) => stat,
        Err(error) => return EndpointInspection::IoError(error),
    };
    if current_lock.is_none_or(|current| !same_file(&opened_lock, &current)) {
        return EndpointInspection::Unverified(EndpointUnverifiedReason::RecordMismatch);
    }
    if let Err(error) = namespace.gate_still_named() {
        return namespace_inspection_error(error);
    }
    EndpointInspection::Present(EndpointCredential::unix_managed(
        endpoint.clone(),
        record.identity,
        record.incarnation,
    ))
}

/// Bounded, explicitly driven maintenance over the managed-v2 namespace. The
/// gate is acquired per candidate and never held across the traversal.
pub(crate) struct ManagedSweep {
    context: LocalEndpointContext,
    directories: NamespaceDirectories,
    entries: Option<DirectoryEntries>,
    finished: bool,
    interrupted: bool,
    _lease: Option<SweepLease>,
    selected: Option<std::collections::HashSet<OsString>>,
}

impl ManagedSweep {
    pub(crate) fn for_endpoint(endpoint: &LocalEndpoint) -> io::Result<Self> {
        let root = Path::new(endpoint.os_name())
            .parent()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "endpoint has no namespace directory",
                )
            })?
            .to_owned();
        Self::open_root(&root, endpoint.context())
    }

    pub(crate) fn for_scope(
        endpoint: &LocalEndpoint,
        targets: &[LocalEndpoint],
    ) -> io::Result<Self> {
        if targets
            .iter()
            .any(|target| target.context() != endpoint.context())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "endpoint sweep target is outside its context",
            ));
        }
        let selected = Self::target_names(targets)?;
        let mut sweep = Self::for_endpoint(endpoint)?;
        sweep.selected = Some(selected);
        Ok(sweep)
    }

    fn target_names(targets: &[LocalEndpoint]) -> io::Result<std::collections::HashSet<OsString>> {
        let mut selected = std::collections::HashSet::new();
        for target in targets {
            let names = managed_names(target)?;
            selected.insert(names.socket_os);
            selected.insert(OsStr::from_bytes(names.lock.as_bytes()).to_owned());
        }
        Ok(selected)
    }

    fn open_root(root: &Path, context: &LocalEndpointContext) -> io::Result<Self> {
        let lease = SweepLease::acquire()?;
        let directories = NamespaceDirectories::open(root, false).map_err(namespace_bind_error)?;
        let entries = directories.entries()?;
        if !directory_is_current(directories.validate())? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed namespace changed while opening sweep",
            ));
        }
        Ok(Self {
            context: context.clone(),
            directories,
            entries: Some(entries),
            finished: false,
            interrupted: false,
            _lease: Some(lease),
            selected: None,
        })
    }

    fn finish(&mut self, interrupted: bool) {
        self.finished = true;
        self.interrupted = interrupted;
        self.entries.take();
        self._lease.take();
    }

    pub(crate) fn next_batch(&mut self, budget: SweepBudget) -> SweepBatch {
        if self.finished {
            return SweepBatch {
                round_complete: !self.interrupted,
                round_interrupted: self.interrupted,
                namespace_changed: self.interrupted,
                ..SweepBatch::default()
            };
        }
        let mut batch = SweepBatch::default();
        if !self.check_directory(&mut batch) {
            return batch;
        }
        let started = Instant::now();
        let limit = budget.max_entries.max(1);
        let mut reached_eof = false;
        while batch.entries_visited < limit
            && (batch.entries_visited == 0 || started.elapsed() < budget.max_duration)
        {
            let next = self
                .entries
                .as_mut()
                .expect("active sweep has an iterator")
                .next();
            match next {
                None => {
                    reached_eof = true;
                    break;
                }
                Some(Err(_error)) => {
                    batch.entries_visited += 1;
                    batch.io_errors += 1;
                    batch.last_io_error = Some(crate::EndpointIoError::from(&_error));
                }
                Some(Ok(entry)) => {
                    batch.entries_visited += 1;
                    self.inspect_entry(&entry, &mut batch);
                }
            }
        }
        #[cfg(test)]
        if crate::unix_common::fault::take_if(
            crate::unix_common::fault::Failure::SweepFinalDirectoryStat,
        ) {
            crate::unix_common::fault::inject(
                crate::unix_common::fault::Failure::DirectoryPathStat,
            );
        }
        if self.check_directory(&mut batch) && reached_eof {
            self.finish(false);
            batch.round_complete = true;
        }
        batch
    }

    fn check_directory(&mut self, batch: &mut SweepBatch) -> bool {
        match directory_is_current(self.directories.validate()) {
            Ok(true) => return true,
            Ok(false) => {
                self.finish(true);
                batch.namespace_changed = true;
                batch.round_interrupted = true;
            }
            Err(error) => self.count(batch, EndpointReapResult::IoError(error), false),
        }
        false
    }

    fn inspect_entry(&self, entry: &fs::DirEntry, batch: &mut SweepBatch) {
        let filename = entry.file_name();
        let filename = filename.as_os_str();
        if self
            .selected
            .as_ref()
            .is_some_and(|selected| !selected.contains(filename))
        {
            return;
        }
        let bytes = filename.as_bytes();
        if bytes == GATE_NAME.as_bytes() || bytes == MARKER_NAME.as_bytes() {
            return;
        }
        let in_records = entry.path().parent() == Some(self.directories.records.path());
        if is_endpoint_stem(bytes) {
            if self.directories.split() && in_records {
                return;
            }
            batch.endpoints_examined += 1;
            let stem = OsStr::from_bytes(bytes);
            self.count(
                batch,
                reap_slot_with_directory(&self.context, stem, Some(&self.directories)),
                false,
            );
        } else if let Some(stem) = bytes
            .strip_suffix(LEASE_SUFFIX.as_bytes())
            .filter(|stem| is_endpoint_stem(stem))
        {
            // A socket slot is handled through its short entry, which retires
            // both objects. Only a socket-less slot is a lease-only candidate.
            let socket = match CString::new(stem) {
                Ok(socket) => socket,
                Err(_) => {
                    batch.unverified += 1;
                    return;
                }
            };
            match self.directories.socket_stat(&socket) {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(error) => {
                    self.count(batch, EndpointReapResult::IoError(error), false);
                    return;
                }
            }
            batch.endpoints_examined += 1;
            let stem = OsStr::from_bytes(stem);
            self.count(
                batch,
                reap_slot_with_directory(&self.context, stem, Some(&self.directories)),
                true,
            );
        }
    }

    fn count(&self, batch: &mut SweepBatch, outcome: EndpointReapResult, lease_only: bool) {
        match outcome {
            EndpointReapResult::Reaped => {
                batch.reaped += 1;
                if lease_only {
                    batch.leases_retired += 1;
                }
            }
            EndpointReapResult::AlreadyAbsent => batch.already_absent += 1,
            EndpointReapResult::Busy => batch.busy += 1,
            EndpointReapResult::StaleTarget => batch.stale_target += 1,
            EndpointReapResult::Unverified(_) => batch.unverified += 1,
            EndpointReapResult::IoError(error) => {
                batch.io_errors += 1;
                batch.last_io_error = Some(crate::EndpointIoError::from(&error));
            }
            EndpointReapResult::NotApplicable => batch.not_applicable += 1,
        }
    }
}

/// Creates a fresh managed namespace root for tests without going through the
/// production UID path.
#[cfg(test)]
pub(crate) fn test_namespace_root(root: &Path) -> io::Result<()> {
    drop(EndpointDirectory::open(root, true)?);
    ManagedNamespace::open_root(root, true, true)
        .map(|namespace| drop(namespace))
        .map_err(|error| match error {
            NamespaceError::Io(error) => error,
            _ => io::Error::new(io::ErrorKind::InvalidData, "unverifiable test namespace"),
        })
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "macos"))]
mod split_tests;
