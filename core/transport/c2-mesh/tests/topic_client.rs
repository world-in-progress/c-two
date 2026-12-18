#[path = "support/http.rs"]
mod test_http;

use axum::{Router, body::Body, response::IntoResponse, routing::get};
use c2_error::{C2Error, ErrorCode};
use c2_http::client::{HttpError, HttpStreamCancellation, HttpTopicSubscription};
use c2_http::topic_wire::{self, RecordKind, Status, Terminal};
use c2_mem::DomainBudget;
use c2_wire::rpc::WireLagPolicy;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

struct Completion(Arc<AtomicBool>);
impl Drop for Completion {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn ready_sequence_payload_and_terminal_are_observed_in_order() {
    let mut body = topic_wire::ready(1).unwrap();
    body.extend(topic_wire::item_begin(3, 3).unwrap());
    body.extend(topic_wire::header(RecordKind::ItemData, 3));
    body.extend(b"abc");
    body.extend(topic_wire::terminal(&Terminal {
        status: Status::Failed,
        complete_items: 1,
        error: C2Error::new(ErrorCode::CallCancelled, "route unregistered"),
    }));
    let app = Router::new().route(
        "/",
        get(move || {
            let body = body.clone();
            async move { Body::from(body).into_response() }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let response = test_http::client_builder()
        .build()
        .unwrap()
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    let completed = Arc::new(AtomicBool::new(false));
    let limits = c2_config::DomainLimits {
        memory_budget_bytes: 1024,
        ..Default::default()
    };
    let mut sub = HttpTopicSubscription::start(
        response,
        test_http::client_builder().build().unwrap(),
        format!("http://{address}"),
        "00000000000000000000000000000000".into(),
        DomainBudget::from_limits(&limits),
        WireLagPolicy::Skip,
        Box::new(Completion(completed.clone())),
        HttpStreamCancellation::new(),
    )
    .await
    .unwrap();
    assert_eq!(sub.start_seq(), 1);
    let delivery = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (delivery.seq, delivery.dropped, delivery.bytes.as_ref()),
        (3, 2, b"abc".as_slice())
    );
    let terminal = tokio::time::timeout(Duration::from_secs(2), sub.completion_after_cancel())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(terminal.error.code, ErrorCode::CallCancelled);
    assert!(completed.load(Ordering::SeqCst));
    server.abort();
}

#[tokio::test]
async fn interrupted_http_body_reports_transport_failure_without_partial_delivery() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut body = topic_wire::ready(1).unwrap();
    body.extend(topic_wire::item_begin(1, 3).unwrap());
    body.extend(topic_wire::header(RecordKind::ItemData, 3));
    body.extend(b"one");
    body.extend(topic_wire::item_begin(2, 6).unwrap());
    body.extend(topic_wire::header(RecordKind::ItemData, 6));
    body.extend(b"two");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        socket
            .write_all(format!("{:x}\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(&body).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        socket.flush().await.unwrap();
        let _ = released.await;
        // Drop without the terminating HTTP chunk, just as a relay closes
        // the blocked connection while an item is incomplete.
    });
    let client = test_http::client_builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    let completed = Arc::new(AtomicBool::new(false));
    let budget = DomainBudget::from_limits(&c2_config::DomainLimits::default());
    let mut sub = HttpTopicSubscription::start(
        response,
        client,
        format!("http://{address}"),
        "00000000000000000000000000000000".into(),
        budget.clone(),
        WireLagPolicy::Skip,
        Box::new(Completion(completed.clone())),
        HttpStreamCancellation::new(),
    )
    .await
    .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((first.seq, first.bytes.as_ref()), (1, &b"one"[..]));
    drop(first);
    let mut next = Box::pin(sub.recv());
    assert!(futures::poll!(next.as_mut()).is_pending());
    assert!(!completed.load(Ordering::SeqCst));
    release.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), next)
        .await
        .unwrap();
    assert!(matches!(error, Err(HttpError::Transport(_))));
    assert!(completed.load(Ordering::SeqCst));
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    assert!(matches!(
        sub.completion_after_cancel().await,
        Err(HttpError::Transport(_))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn topic_reader_rejects_a_terminal_length_above_the_inline_limit() {
    let mut body = topic_wire::ready(1).unwrap();
    body.extend(topic_wire::header(
        RecordKind::Terminal,
        topic_wire::MAX_TERMINAL_PAYLOAD_BYTES + 1,
    ));
    let app = Router::new().route("/", get(move || async { Body::from(body).into_response() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = test_http::client_builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    let budget = DomainBudget::from_limits(&c2_config::DomainLimits::default());
    let mut sub = HttpTopicSubscription::start(
        response,
        client,
        format!("http://{address}"),
        "00000000000000000000000000000000".into(),
        budget.clone(),
        WireLagPolicy::Skip,
        Box::new(()),
        HttpStreamCancellation::new(),
    )
    .await
    .unwrap();
    let error = sub.recv().await.err().expect("terminal header is rejected");
    assert!(
        matches!(error, HttpError::LocalCallRejected(error) if error.code == ErrorCode::ProtocolViolation)
    );
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    server.abort();
}

#[tokio::test]
async fn final_u64_sequence_is_delivered_before_terminal() {
    let mut body = topic_wire::ready(u64::MAX).unwrap();
    body.extend(topic_wire::item_begin(u64::MAX, 0).unwrap());
    body.extend(topic_wire::terminal(&Terminal {
        status: Status::Failed,
        complete_items: 1,
        error: C2Error::new(ErrorCode::CallCancelled, "closed"),
    }));
    let app = Router::new().route(
        "/",
        get(move || {
            let body = body.clone();
            async move { Body::from(body).into_response() }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let response = test_http::client_builder()
        .build()
        .unwrap()
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    let mut sub = HttpTopicSubscription::start(
        response,
        test_http::client_builder().build().unwrap(),
        format!("http://{address}"),
        "00000000000000000000000000000000".into(),
        DomainBudget::from_limits(&c2_config::DomainLimits::default()),
        WireLagPolicy::Skip,
        Box::new(()),
        HttpStreamCancellation::new(),
    )
    .await
    .unwrap();
    assert_eq!(sub.recv().await.unwrap().seq, u64::MAX);
    assert_eq!(
        sub.completion_after_cancel().await.unwrap().complete_items,
        1
    );
    server.abort();
}
