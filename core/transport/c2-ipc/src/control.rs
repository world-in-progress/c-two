use std::future::Future;
use std::io;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;

use crate::client::IpcError;
use c2_config::LocalEndpointContext;
use c2_local::{LocalEndpoint, LocalStream};
use c2_wire::flags::{FLAG_RESPONSE, FLAG_SIGNAL};
use c2_wire::frame::{self, HEADER_SIZE};
use c2_wire::msg_type::{PING_BYTES, PONG_BYTES};
use c2_wire::shutdown_control::{decode_shutdown_ack, encode_shutdown_initiate};

/// Result of a direct IPC shutdown probe.
/// Only an acknowledged request establishes initiation; completion is observed
/// through the original Host shutdown receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectIpcShutdownOutcome {
    /// A valid shutdown acknowledgement was received.
    Initiated,
    /// The operating system reported that this endpoint has no listener.
    Absent,
    /// No request was sent within the deadline, the reply was not an
    /// acknowledgement, or a possibly delivered request was not confirmed.
    Unconfirmed,
}

/// Derive the automatic platform native endpoint for a logical IPC address.
pub fn local_endpoint_from_ipc_address(address: &str) -> Result<LocalEndpoint, IpcError> {
    LocalEndpoint::from_address(address).map_err(endpoint_error)
}

pub(crate) fn endpoint_error(error: io::Error) -> IpcError {
    if matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    ) {
        IpcError::Config(error.to_string())
    } else {
        IpcError::Io(error)
    }
}

enum Exchange {
    Absent,
    NotSent,
    DispatchUncertain,
    Reply(u32, Vec<u8>),
}

async fn read_reply(stream: &mut LocalStream) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0_u8; HEADER_SIZE];
    stream.read_exact(&mut header).await?;
    let (total_len, body) = frame::decode_total_len(&header)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("{error:?}")))?;
    let (header, prefix) = frame::decode_frame_body(body, total_len)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("{error:?}")))?;
    // Administrative acknowledgements contain a control document, never a CRM
    // payload. Reject hostile lengths before reserving a buffer.
    if header.payload_len() > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local control reply exceeds 1 MiB",
        ));
    }
    let mut payload = prefix.to_vec();
    let prefix_len = payload.len();
    payload.resize(header.payload_len(), 0);
    stream.read_exact(&mut payload[prefix_len..]).await?;
    Ok((header.flags, payload))
}

async fn exchange(
    endpoint: &LocalEndpoint,
    timeout: Duration,
    signal: &[u8],
) -> Result<Exchange, IpcError> {
    let mut write_started = false;
    let operation = async {
        let connection = LocalStream::connect(endpoint, timeout);
        #[cfg(test)]
        let connection = async {
            if test_seam::take_connect_refusal(endpoint.address()) {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
            }
            connection.await
        };
        let mut stream = match connection.await {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Exchange::Absent);
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(IpcError::Io(error));
            }
            // On macOS, ConnectionRefused can mean a live listener's backlog
            // is full. It cannot prove that a server has stopped.
            Err(_) => return Ok(Exchange::NotSent),
        };
        let frame = frame::encode_frame(0, FLAG_SIGNAL, signal);
        // A failed or cancelled write can already have delivered the request.
        write_started = true;
        if stream
            .write_all_with_timeout(&frame, timeout)
            .await
            .is_err()
        {
            return Ok(Exchange::DispatchUncertain);
        }
        Ok(match read_reply(&mut stream).await {
            Ok((flags, payload)) => Exchange::Reply(flags, payload),
            Err(_) => Exchange::DispatchUncertain,
        })
    };
    tokio::time::timeout(timeout, operation)
        .await
        .unwrap_or_else(|_| {
            Ok(if write_started {
                Exchange::DispatchUncertain
            } else {
                Exchange::NotSent
            })
        })
}

// Synchronous probes can run on a thread that already has a Tokio runtime.
// Their bounded I/O uses a separate runtime, never nested block_on or a second
// implementation of the operating-system transport.
fn blocking<T: Send + 'static>(
    future: impl Future<Output = Result<T, IpcError>> + Send + 'static,
) -> Result<T, IpcError> {
    c2_config::ensure_owner_process()?;
    std::thread::Builder::new()
        .name("c2-local-control".into())
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(IpcError::Io)?
                .block_on(future)
        })
        .map_err(IpcError::Io)?
        .join()
        .map_err(|_| IpcError::Io(io::Error::other("local control worker panicked")))?
}

/// Test-only seams for the control probes.
///
/// These seams are keyed by the exact logical address, so a watcher or a
/// fault-injection entry only affects the probe that registered it. There is no
/// unattributed global hook: other tests in this binary, and their endpoints,
/// are never observed or changed.
#[cfg(test)]
mod test_seam {
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::sync::{Mutex, OnceLock};

    static ABSENT_WATCHERS: OnceLock<Mutex<Vec<(String, mpsc::Sender<()>)>>> = OnceLock::new();
    static ABSENT_RETRY_DISABLED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    static CONNECT_REFUSALS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

    /// Exercise the connect-error branch before any control write is attempted.
    pub(super) fn refuse_connect_once(address: &str) {
        CONNECT_REFUSALS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap()
            .insert(address.to_owned());
    }

    pub(super) fn take_connect_refusal(address: &str) -> bool {
        CONNECT_REFUSALS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap()
            .remove(address)
    }

    /// Reports the next `Exchange::Absent` for `address` exactly once.
    pub(super) fn watch_first_absent(address: &str) -> mpsc::Receiver<()> {
        let (sender, receiver) = mpsc::channel();
        ABSENT_WATCHERS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("absence watcher registry poisoned")
            .push((address.to_owned(), sender));
        receiver
    }

    /// Called by `ping` every time an exchange classifies the endpoint as absent.
    pub(super) fn note_absent(address: &str) {
        ABSENT_WATCHERS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .expect("absence watcher registry poisoned")
            .retain(|(watched, sender)| {
                if watched == address {
                    let _ = sender.send(());
                    false
                } else {
                    true
                }
            });
    }

    /// Test-only fault injection: `ping` treats its first `Absent` as final.
    pub(super) fn disable_absent_retry(address: &str) {
        ABSENT_RETRY_DISABLED
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .expect("absent-retry registry poisoned")
            .insert(address.to_owned());
    }

    pub(super) fn absent_retry_disabled(address: &str) -> bool {
        ABSENT_RETRY_DISABLED
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .expect("absent-retry registry poisoned")
            .contains(address)
    }
}

/// Ping the platform native endpoint for this logical address.
pub fn ping(address: &str, timeout: Duration) -> Result<bool, IpcError> {
    ping_with_endpoint(&local_endpoint_from_ipc_address(address)?, timeout)
}

/// Ping in a caller-resolved context; derive only once for the whole operation.
pub fn ping_with_context(
    address: &str,
    context: &LocalEndpointContext,
    timeout: Duration,
) -> Result<bool, IpcError> {
    ping_with_endpoint(&context.endpoint(address).map_err(endpoint_error)?, timeout)
}

/// Ping the exact endpoint, retaining one snapshot through all retries.
pub fn ping_with_endpoint(endpoint: &LocalEndpoint, timeout: Duration) -> Result<bool, IpcError> {
    let endpoint = endpoint.clone();
    #[cfg(test)]
    let address = endpoint.address().to_owned();
    blocking(async move {
        let started = Instant::now();
        while let Some(remaining) = timeout.checked_sub(started.elapsed()) {
            if remaining.is_zero() {
                break;
            }
            match exchange(
                &endpoint,
                remaining.min(Duration::from_millis(100)),
                &PING_BYTES,
            )
            .await?
            {
                Exchange::Reply(flags, payload) => {
                    return Ok(flags & FLAG_SIGNAL != 0
                        && flags & FLAG_RESPONSE != 0
                        && payload == PONG_BYTES);
                }
                Exchange::Absent => {
                    #[cfg(test)]
                    {
                        test_seam::note_absent(&address);
                        if test_seam::absent_retry_disabled(&address) {
                            return Ok(false);
                        }
                    }
                    tokio::time::sleep(remaining.min(Duration::from_millis(10))).await
                }
                Exchange::NotSent | Exchange::DispatchUncertain => {
                    tokio::time::sleep(remaining.min(Duration::from_millis(10))).await
                }
            }
        }
        Ok(false)
    })
}

/// Initiate shutdown at exactly this endpoint, distinguishing acknowledgement,
/// endpoint absence and an unconfirmed request. Completion uses the Host receipt.
pub fn shutdown(address: &str, timeout: Duration) -> Result<DirectIpcShutdownOutcome, IpcError> {
    shutdown_with_endpoint(&local_endpoint_from_ipc_address(address)?, timeout)
}

/// Initiate shutdown in a caller-resolved context, with one endpoint snapshot.
pub fn shutdown_with_context(
    address: &str,
    context: &LocalEndpointContext,
    timeout: Duration,
) -> Result<DirectIpcShutdownOutcome, IpcError> {
    shutdown_with_endpoint(&context.endpoint(address).map_err(endpoint_error)?, timeout)
}

/// Initiate shutdown of exactly this endpoint. The acknowledgement still proves
/// initiation only; completion is observed through the server's native barrier.
/// After a write attempt, a lost acknowledgement returns unconfirmed without
/// resending; the original server may already have accepted the request.
pub fn shutdown_with_endpoint(
    endpoint: &LocalEndpoint,
    timeout: Duration,
) -> Result<DirectIpcShutdownOutcome, IpcError> {
    let endpoint = endpoint.clone();
    blocking(async move {
        let started = Instant::now();
        let request = encode_shutdown_initiate();
        while let Some(remaining) = timeout.checked_sub(started.elapsed()) {
            if remaining.is_zero() {
                break;
            }
            match exchange(
                &endpoint,
                remaining.min(Duration::from_millis(500)),
                &request,
            )
            .await?
            {
                Exchange::Absent => {
                    return Ok(DirectIpcShutdownOutcome::Absent);
                }
                Exchange::Reply(flags, payload) => {
                    if flags & FLAG_SIGNAL == 0 || flags & FLAG_RESPONSE == 0 {
                        return Ok(DirectIpcShutdownOutcome::Unconfirmed);
                    }
                    return decode_shutdown_ack(&payload)
                        .map(|()| DirectIpcShutdownOutcome::Initiated)
                        .map_err(IpcError::Protocol);
                }
                Exchange::DispatchUncertain => return Ok(DirectIpcShutdownOutcome::Unconfirmed),
                Exchange::NotSent => {
                    tokio::time::sleep(remaining.min(Duration::from_millis(10))).await
                }
            }
        }
        Ok(DirectIpcShutdownOutcome::Unconfirmed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use c2_local::LocalListener;
    use c2_wire::shutdown_control::encode_shutdown_ack;
    use std::sync::mpsc;

    /// Fixture-only bound: responder readiness, bind completion, and the
    /// first-absence event. It never bounds a probe under test.
    const FIXTURE_BUDGET: Duration = Duration::from_secs(10);

    /// The probe budget under test, unchanged from the CI assertion.
    const PROBE_BUDGET: Duration = Duration::from_secs(1);

    /// Retain a mock server stream until the one-exchange control client reads
    /// the reply and closes its end. On Windows Named Pipes, dropping the
    /// server handle immediately after `write_all` can tear down the pipe
    /// instance before the peer's `ReadFile`, discarding unread reply bytes
    /// and surfacing `Exchange::DispatchUncertain` (`Unconfirmed`).
    async fn wait_for_peer_close(stream: &mut LocalStream, budget: Duration) {
        let mut byte = [0_u8; 1];
        let _ = tokio::time::timeout(budget, stream.read(&mut byte)).await;
    }

    fn address(label: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("ipc://control-{label}-{}-{sequence}", std::process::id())
    }

    /// True when the endpoint does not exist at this instant.
    ///
    /// A live endpoint can also be busy or unresponsive, so absence is proven
    /// by the operating-system connect result, not by a missing reply.
    fn endpoint_is_absent(endpoint: &LocalEndpoint) -> bool {
        let endpoint = endpoint.clone();
        blocking(async move {
            match LocalStream::connect(&endpoint, Duration::from_millis(100)).await {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
                Ok(stream) => {
                    drop(stream);
                    Ok(false)
                }
                Err(_) => Ok(false),
            }
        })
        .expect("local absence probe")
    }

    /// A responder that is already running behind a gate.
    ///
    /// Readiness and binding are separate events: `ready` fires only after the
    /// responder's thread, runtime, and endpoint naming are initialized, so no
    /// fixture setup cost can be mistaken for probe time. The endpoint cannot
    /// exist before the gate opens, so the caller decides exactly when it
    /// appears. One abandoned exchange cannot strand the fixture: every
    /// connection gets its own attempt.
    struct Responder {
        gate: mpsc::Sender<()>,
        ready: mpsc::Receiver<()>,
        bound: mpsc::Receiver<()>,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Responder {
        /// Waits until the responder thread, runtime, and endpoint naming are
        /// initialized and it is parked on the gate.
        fn wait_ready(&self) {
            self.ready
                .recv_timeout(FIXTURE_BUDGET)
                .expect("the responder never became ready");
        }

        /// Opens the gate and waits until the endpoint exists.
        fn bind(&self) {
            self.gate.send(()).expect("responder gate receiver dropped");
            self.bound
                .recv_timeout(FIXTURE_BUDGET)
                .expect("the responder never bound the endpoint");
        }

        /// Stops serving, then reports a fixture that failed on its own terms.
        fn stop(mut self) {
            let stop = self.stop.take().expect("responder is already stopped");
            let _ = stop.send(());
            self.thread.join().expect("responder thread panicked");
        }
    }

    fn responder(
        address: String,
        discard_first: bool,
        expected: Vec<u8>,
        reply: Vec<u8>,
    ) -> Responder {
        let (gate, gate_rx) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let (bound_tx, bound) = mpsc::channel();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    // Naming an endpoint costs token and hashing work on
                    // Windows, so it happens before readiness: opening the gate
                    // must only have to create the operating-system endpoint.
                    let endpoint = LocalEndpoint::from_address(&address).unwrap();
                    ready_tx.send(()).unwrap();
                    gate_rx.recv().expect("responder gate sender dropped");
                    let mut listener = LocalListener::bind(&endpoint).unwrap();
                    bound_tx.send(()).unwrap();
                    let mut dropped = discard_first;
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            accepted = listener.accept() => {
                                let mut stream = accepted.unwrap();
                                if dropped {
                                    // Closing this connection is the dropped
                                    // exchange. An attempt the probe abandoned
                                    // before its frame landed is already a
                                    // non-reply, so the read result is moot.
                                    dropped = false;
                                    let _ = read_reply(&mut stream).await;
                                    continue;
                                }
                                let payload = match read_reply(&mut stream).await {
                                    Ok((_, payload)) => payload,
                                    // An exchange the probe abandoned is another
                                    // attempt to answer, not a fixture failure.
                                    Err(_) => continue,
                                };
                                assert_eq!(payload, expected);
                                // A reply the probe never read costs one more
                                // attempt, so writing it is best effort; write
                                // raw bytes without `LocalStream::write_all`'s
                                // Windows zero-byte flush probe (which can
                                // race a fast client's close) and retain the
                                // pipe until the client closes after reading.
                                if tokio::io::AsyncWriteExt::write_all(
                                    &mut stream,
                                    &frame::encode_frame(0, FLAG_SIGNAL | FLAG_RESPONSE, &reply),
                                )
                                .await
                                .is_ok()
                                {
                                    tokio::select! {
                                        _ = &mut stop_rx => break,
                                        _ = wait_for_peer_close(&mut stream, FIXTURE_BUDGET) => {}
                                    }
                                }
                            }
                        }
                    }
                    crate::tests::close_listener(listener).await;
                });
        });
        Responder {
            gate,
            ready,
            bound,
            stop: Some(stop_tx),
            thread,
        }
    }

    #[test]
    fn invalid_addresses_are_configuration_errors() {
        for address in [
            "tcp://host",
            "ipc://",
            "ipc://..",
            "ipc://bad/name",
            "ipc://bad\\name",
        ] {
            assert!(matches!(
                ping(address, Duration::from_millis(10)),
                Err(IpcError::Config(_))
            ));
            assert!(matches!(
                shutdown(address, Duration::from_millis(10)),
                Err(IpcError::Config(_))
            ));
        }
    }

    #[test]
    fn absent_endpoint_has_no_ping_and_reports_absent() {
        let address = address("absent");
        assert!(!ping(&address, Duration::from_millis(20)).unwrap());
        let result = shutdown(&address, Duration::from_millis(20)).unwrap();
        assert_eq!(result, DirectIpcShutdownOutcome::Absent);
    }

    #[cfg(unix)]
    #[test]
    fn refused_socket_does_not_prove_shutdown_completed() {
        let address = address("refused");
        let endpoint = local_endpoint_from_ipc_address(&address).unwrap();
        let path = std::path::Path::new(endpoint.os_name());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An unowned socket produces ConnectionRefused. The same error can
        // come from a live macOS listener whose queue is full.
        drop(std::os::unix::net::UnixListener::bind(path).unwrap());
        let result = shutdown(&address, Duration::from_millis(20));
        std::fs::remove_file(path).unwrap();
        let result = result.unwrap();
        assert_eq!(result, DirectIpcShutdownOutcome::Unconfirmed);
    }

    /// Drives one probe through the absent-to-ready sequence and returns its
    /// outcome.
    ///
    /// The probe's own first `Exchange::Absent`, reported through the
    /// address-keyed seam, is the event that opens the responder gate. The
    /// endpoint therefore appears strictly after this probe observed it
    /// missing, and a successful probe can only be explained by retrying after
    /// that event. The probe keeps `PROBE_BUDGET`; the fixture waits use
    /// `FIXTURE_BUDGET`.
    fn probe_absent_to_ready(address: &str) -> Result<bool, IpcError> {
        let endpoint = local_endpoint_from_ipc_address(address).expect("fixture address");
        let first_absent = test_seam::watch_first_absent(address);
        let responder = responder(
            address.to_owned(),
            false,
            PING_BYTES.to_vec(),
            PONG_BYTES.to_vec(),
        );
        responder.wait_ready();
        // Sanity check on the fixture, not the retry evidence: the seam event
        // below is what proves this probe saw the endpoint missing.
        assert!(
            endpoint_is_absent(&endpoint),
            "the fixture endpoint existed before the probe started"
        );
        let probe = std::thread::spawn({
            let address = address.to_owned();
            move || ping(&address, PROBE_BUDGET)
        });
        first_absent
            .recv_timeout(FIXTURE_BUDGET)
            .expect("the probe never observed the endpoint as absent");
        // The endpoint appears only after this probe's first absence event.
        responder.bind();
        let outcome = probe.join().expect("probe thread panicked");
        responder.stop();
        outcome
    }

    /// The probe starts while the endpoint does not exist and must keep retrying
    /// until the endpoint appears and answers.
    #[test]
    fn ping_retries_until_endpoint_appears() {
        let address = address("late");
        let outcome = probe_absent_to_ready(&address);
        let probed = outcome.expect("ping must report absence, not a retry error");
        assert!(probed, "ping must succeed once the endpoint appears");
    }

    /// Deterministic counterexample for the retry evidence above: with the same
    /// fixture, the same events, and the same one-second budget, a probe that
    /// treats its first `Absent` as final never reaches the endpoint that binds
    /// right after that event. This is the negation of the positive test's
    /// assertion, so disabling the absent retry makes that test fail.
    #[test]
    fn ping_without_absent_retry_never_reaches_a_late_endpoint() {
        let address = address("no-retry");
        test_seam::disable_absent_retry(&address);
        let outcome = probe_absent_to_ready(&address);
        assert!(
            !matches!(outcome, Ok(true)),
            "without an absent retry the probe cannot succeed"
        );
    }

    #[test]
    fn shutdown_ack_only_proves_initiation_and_retries_before_sending() {
        for refuse_first in [false, true] {
            let address = address(if refuse_first { "retry" } else { "initiate" });
            if refuse_first {
                test_seam::refuse_connect_once(&address);
            }
            let responder = responder(
                address.clone(),
                false,
                encode_shutdown_initiate().to_vec(),
                encode_shutdown_ack().to_vec(),
            );
            responder.wait_ready();
            responder.bind();
            let result = shutdown(&address, PROBE_BUDGET).unwrap();
            responder.stop();
            assert!(!test_seam::take_connect_refusal(&address));
            assert_eq!(result, DirectIpcShutdownOutcome::Initiated);
        }
    }

    async fn shutdown_reply(
        flags: u32,
        reply: &[u8],
    ) -> Result<DirectIpcShutdownOutcome, IpcError> {
        #[cfg(unix)]
        let root = tempfile::Builder::new()
            .prefix("c2m2")
            .tempdir_in("/tmp")
            .unwrap();
        #[cfg(unix)]
        let context = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            LocalEndpointContext::with_unix_root(root.path()).unwrap()
        };
        #[cfg(windows)]
        let context = LocalEndpointContext::default_for_platform().unwrap();
        let endpoint = context.endpoint(&address("shutdown-reply")).unwrap();
        let mut listener = LocalListener::bind(&endpoint).unwrap();
        let shutdown =
            tokio::task::spawn_blocking(move || shutdown_with_endpoint(&endpoint, PROBE_BUDGET));
        let mut stream = listener.accept().await.unwrap();
        let (_, request) = read_reply(&mut stream).await.unwrap();
        assert_eq!(request, encode_shutdown_initiate());
        // Write the reply bytes directly without `LocalStream::write_all`'s
        // Windows zero-byte flush probe: the client can consume the frame and
        // close its pipe before that flush runs, and `wait_for_peer_close`
        // below already synchronizes with the peer's post-read close.
        tokio::io::AsyncWriteExt::write_all(&mut stream, &frame::encode_frame(0, flags, reply))
            .await
            .unwrap();
        wait_for_peer_close(&mut stream, FIXTURE_BUDGET).await;
        drop(stream);
        let result = shutdown.await.unwrap();
        crate::tests::close_listener(listener).await;
        result
    }

    #[tokio::test]
    async fn malformed_shutdown_ack_is_protocol_error() {
        let result = shutdown_reply(
            FLAG_SIGNAL | FLAG_RESPONSE,
            b"malformed shutdown acknowledgement",
        )
        .await;
        assert!(
            matches!(result, Err(IpcError::Protocol(_))),
            "malformed shutdown ACK must fail parsing: {result:?}"
        );
    }

    #[tokio::test]
    async fn non_acknowledgement_reply_is_unconfirmed() {
        for flags in [FLAG_SIGNAL, FLAG_RESPONSE] {
            assert_eq!(
                shutdown_reply(flags, &encode_shutdown_ack()).await.unwrap(),
                DirectIpcShutdownOutcome::Unconfirmed,
            );
        }
    }

    #[test]
    fn shutdown_without_budget_is_unconfirmed() {
        assert_eq!(
            shutdown(&address("zero-budget"), Duration::ZERO).unwrap(),
            DirectIpcShutdownOutcome::Unconfirmed,
        );
    }

    #[test]
    fn ping_retries_after_a_dropped_reply() {
        let address = address("ping-dropped");
        let responder = responder(
            address.clone(),
            true,
            PING_BYTES.to_vec(),
            PONG_BYTES.to_vec(),
        );
        responder.wait_ready();
        responder.bind();
        let result = ping(&address, PROBE_BUDGET);
        responder.stop();
        assert!(result.unwrap());
    }

    async fn shutdown_does_not_replay_to_replacement(hold_reply: bool) {
        let address = address(if hold_reply {
            "shutdown-timeout"
        } else {
            "shutdown-eof"
        });
        let endpoint = local_endpoint_from_ipc_address(&address).unwrap();
        let mut first = LocalListener::bind(&endpoint).unwrap();
        let mut probe = tokio::task::spawn_blocking(move || shutdown(&address, PROBE_BUDGET));
        let mut original = first.accept().await.unwrap();
        assert_eq!(
            read_reply(&mut original).await.unwrap().1,
            encode_shutdown_initiate()
        );
        crate::tests::close_listener(first).await;
        let mut replacement = LocalListener::bind(&endpoint).unwrap();
        let original = hold_reply.then_some(original);
        let (resent, result) = tokio::select! {
            biased;
            accepted = replacement.accept() => {
                let mut stream = accepted.unwrap();
                assert_eq!(read_reply(&mut stream).await.unwrap().1, encode_shutdown_initiate());
                stream.write_all(&frame::encode_frame(0, FLAG_SIGNAL | FLAG_RESPONSE,
                    &encode_shutdown_ack())).await.unwrap();
                (true, probe.await.unwrap())
            }
            result = &mut probe => (false, result.unwrap()),
        };
        drop(original);
        crate::tests::close_listener(replacement).await;
        assert!(
            !resent,
            "a replacement listener received the shutdown replay"
        );
        let result = result.unwrap();
        assert_eq!(result, DirectIpcShutdownOutcome::Unconfirmed);
    }

    #[tokio::test]
    async fn shutdown_ack_eof_does_not_replay_to_replacement() {
        shutdown_does_not_replay_to_replacement(false).await;
    }

    #[tokio::test]
    async fn shutdown_outer_timeout_does_not_replay_to_replacement() {
        shutdown_does_not_replay_to_replacement(true).await;
    }
}
