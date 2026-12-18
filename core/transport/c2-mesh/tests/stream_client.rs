mod support;
#[path = "support/http.rs"]
mod test_http;

use axum::{
    Router,
    body::Body,
    routing::{delete, post},
};
use bytes::Bytes;
use c2_http::client::{HttpError, HttpResponseStream, HttpStreamCancellation};
use c2_http::stream_wire::{self, HttpStreamRecordKind, HttpStreamStatus, HttpStreamTerminal};
use c2_http::stream_wire::{encode_header, encode_terminal};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}"), task)
}

fn item_prefix(total: u64) -> Vec<u8> {
    let mut bytes = stream_wire::encode_item_begin(total).to_vec();
    if total != 0 {
        bytes.extend_from_slice(&encode_header(HttpStreamRecordKind::ItemData, total));
    }
    bytes
}

fn terminal(status: HttpStreamStatus, count: u64) -> Vec<u8> {
    encode_terminal(&HttpStreamTerminal {
        status,
        complete_items: Some(count),
        error: None,
    })
    .unwrap()
}

#[tokio::test]
async fn failure_records_are_uncertain_for_receive_and_close() {
    for transport_phase in [None, Some("dispatch_uncertain"), Some("pre_dispatch")] {
        let mut error =
            c2_error::C2Error::new(c2_error::ErrorCode::ClientCallingResource, "failed");
        error
            .details
            .insert("dispatch_phase".into(), "dispatch_uncertain".into());
        if let Some(phase) = transport_phase {
            error.details.insert("transport_phase".into(), phase.into());
        }
        let payload = error.to_wire_bytes();
        let mut body = encode_header(HttpStreamRecordKind::Failure, payload.len() as u64).to_vec();
        body.extend_from_slice(&payload);
        let router = Router::new().route(
            "/call",
            post(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let (base, server) = serve(router).await;
        let client = test_http::client_builder().build().unwrap();
        let response = client.post(format!("{base}/call")).send().await.unwrap();
        let mut stream = HttpResponseStream::start(
            response,
            client,
            base,
            "token".into(),
            support::memory_only_budget(4096),
            4096,
            Box::new(()),
            HttpStreamCancellation::new(),
        );
        for result in [
            stream.recv().await.map(|_| ()),
            stream.completion_after_cancel().await.map(|_| ()),
        ] {
            let Err(HttpError::LocalCallRejected(error)) = result else {
                panic!("expected failure")
            };
            assert_eq!(error.details["dispatch_phase"], "dispatch_uncertain");
            assert_eq!(error.details["transport_phase"], "dispatch_uncertain");
            assert_eq!(
                error.code,
                if transport_phase == Some("pre_dispatch") {
                    c2_error::ErrorCode::ProtocolViolation
                } else {
                    c2_error::ErrorCode::ClientCallingResource
                }
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn shared_sequences_preserve_partial_failure_and_reject_malformed_items() {
    #[derive(serde::Deserialize)]
    struct Sequence {
        name: String,
        body_hex: String,
        items_hex: Vec<String>,
        error_code: Option<u16>,
        complete_items: Option<u64>,
        protocol_error: bool,
    }
    fn bytes(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks_exact(2)
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    }
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../c2-http/tests/fixtures/stream-format-v1.json"
    ))
    .unwrap();
    let sequences: Vec<Sequence> = serde_json::from_value(fixture["sequences"].clone()).unwrap();
    for sequence in sequences {
        let body = bytes(&sequence.body_hex);
        let router = Router::new().route(
            "/call",
            post(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let (base, server) = serve(router).await;
        let client = test_http::client_builder().build().unwrap();
        let response = client.post(format!("{base}/call")).send().await.unwrap();
        let budget = support::memory_only_budget(32);
        let mut stream = HttpResponseStream::start(
            response,
            client,
            base,
            "0123456789abcdef0123456789abcdef".into(),
            budget.clone(),
            32,
            Box::new(()),
            HttpStreamCancellation::new(),
        );
        let mut held = Vec::new();
        for expected in &sequence.items_hex {
            let item = stream.recv().await.unwrap().unwrap();
            assert_eq!(item.as_ref(), bytes(expected), "{}", sequence.name);
            held.push(item);
        }
        let result = stream.recv().await;
        if sequence.protocol_error {
            assert!(
                matches!(result, Err(HttpError::LocalCallRejected(error))
                if error.code == c2_error::ErrorCode::ProtocolViolation),
                "{}",
                sequence.name
            );
            assert!(stream.completion().await.is_err());
        } else {
            match sequence.error_code {
                Some(code) => assert!(
                    matches!(result, Err(HttpError::LocalCallRejected(error))
                    if error.code as u16 == code),
                    "{}",
                    sequence.name
                ),
                None => assert!(matches!(result, Ok(None)), "{}", sequence.name),
            }
            assert_eq!(
                stream.completion().await.unwrap().complete_items,
                sequence.complete_items,
                "{}",
                sequence.name
            );
        }
        assert_eq!(
            budget.snapshot().memory.used_bytes,
            held.iter()
                .map(|item| item.as_ref().len() as u64)
                .sum::<u64>(),
            "{}",
            sequence.name
        );
        drop(held);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
        server.abort();
    }
}

#[tokio::test]
async fn oversized_terminal_header_is_rejected_before_allocation_or_body_read() {
    for kind in [HttpStreamRecordKind::CallEnd, HttpStreamRecordKind::Failure] {
        let length = stream_wire::MAX_TERMINAL_PAYLOAD_BYTES + 1;
        let header = encode_header(kind, length).to_vec();
        let router = Router::new().route(
            "/call",
            post(move || {
                let header = header.clone();
                async move { header }
            }),
        );
        let (base, server) = serve(router).await;
        let client = test_http::client_builder().build().unwrap();
        let response = client.post(format!("{base}/call")).send().await.unwrap();
        let budget = support::memory_only_budget(0);
        let stream = HttpResponseStream::start(
            response,
            client,
            base,
            "0123456789abcdef0123456789abcdef".into(),
            budget.clone(),
            1,
            Box::new(()),
            HttpStreamCancellation::new(),
        );
        let error = match stream.completion().await {
            Err(HttpError::LocalCallRejected(error)) => error,
            _ => panic!("expected a structured protocol failure"),
        };
        assert_eq!(error.code, c2_error::ErrorCode::ProtocolViolation);
        assert!(
            error
                .message
                .contains("terminal payload exceeds the inline terminal limit")
        );
        assert_eq!(error.details["transport_phase"], "dispatch_uncertain");
        assert_eq!(error.details["dispatch_phase"], "dispatch_uncertain");
        assert_eq!(budget.snapshot().memory.rejected_allocations, 0);
        server.abort();
    }
}

#[tokio::test]
async fn terminal_count_mismatch_keeps_previous_item_but_refuses_success_or_failure() {
    for status in [HttpStreamStatus::Success, HttpStreamStatus::Failed] {
        let mut body = item_prefix(1);
        body.push(42);
        body.extend_from_slice(
            &encode_terminal(&HttpStreamTerminal {
                status,
                complete_items: Some(0),
                error: (status == HttpStreamStatus::Failed)
                    .then(|| c2_error::C2Error::unknown("resource failed")),
            })
            .unwrap(),
        );
        let router = Router::new().route(
            "/call",
            post(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let (base, server) = serve(router).await;
        let client = test_http::client_builder().build().unwrap();
        let response = client.post(format!("{base}/call")).send().await.unwrap();
        let mut stream = HttpResponseStream::start(
            response,
            client,
            base,
            "0123456789abcdef0123456789abcdef".into(),
            support::memory_only_budget(4096),
            4096,
            Box::new(()),
            HttpStreamCancellation::new(),
        );
        let item = stream.recv().await.unwrap().unwrap();
        assert_eq!(item.as_ref(), &[42]);
        assert!(
            matches!(stream.recv().await, Err(HttpError::Transport(message)) if message.contains("count mismatch"))
        );
        assert!(
            matches!(stream.completion().await, Err(HttpError::Transport(message)) if message.contains("count mismatch"))
        );
        assert_eq!(item.as_ref(), &[42]);
        server.abort();
    }
}

#[tokio::test]
async fn not_executed_terminal_projects_pre_dispatch_for_receive_and_receipt() {
    let body = encode_terminal(&HttpStreamTerminal {
        status: HttpStreamStatus::NotExecuted,
        complete_items: None,
        error: Some(c2_error::C2Error::new(
            c2_error::ErrorCode::CallCancelled,
            "cancelled before resource entry",
        )),
    })
    .unwrap();
    let router = Router::new().route(
        "/call",
        post(move || {
            let body = body.clone();
            async move { body }
        }),
    );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        support::memory_only_budget(4096),
        4096,
        Box::new(()),
        HttpStreamCancellation::new(),
    );
    let error = match stream.recv().await {
        Err(HttpError::LocalCallRejected(error)) => error,
        _ => panic!("expected structured refusal"),
    };
    assert_eq!(error.details["transport_phase"], "pre_dispatch");
    assert_eq!(error.details["dispatch_phase"], "pre_dispatch");
    let terminal = stream.completion().await.unwrap();
    assert_eq!(terminal.status, HttpStreamStatus::NotExecuted);
    assert_eq!(
        terminal.error.unwrap().details["transport_phase"],
        "pre_dispatch"
    );
    server.abort();
}

#[tokio::test]
async fn complete_items_hold_budget_until_each_owner_drops() {
    let mut body = Vec::new();
    body.extend_from_slice(&item_prefix(3));
    body.extend_from_slice(b"one");
    body.extend_from_slice(&item_prefix(3));
    body.extend_from_slice(b"two");
    body.extend_from_slice(&terminal(HttpStreamStatus::Success, 2));
    let router = Router::new().route(
        "/call",
        post(move || async move {
            (
                [
                    ("content-type", c2_http::stream_wire::MEDIA_TYPE),
                    ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                ],
                body.clone(),
            )
        }),
    );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let budget = support::memory_only_budget(12);
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        budget.clone(),
        128,
        Box::new(()),
        HttpStreamCancellation::new(),
    );
    let first = stream.recv().await.unwrap().unwrap();
    assert_eq!(first.as_ref(), b"one");
    let second = stream.recv().await.unwrap().unwrap();
    assert_eq!(second.as_ref(), b"two");
    assert_eq!(budget.snapshot().memory.used_bytes, 6);
    drop(first);
    drop(second);
    assert!(stream.recv().await.unwrap().is_none());
    assert_eq!(stream.completion().await.unwrap().complete_items, Some(2));
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    server.abort();
}

#[tokio::test]
async fn empty_stream_finishes_with_one_byte_payload_budget() {
    let body = terminal(HttpStreamStatus::Success, 0);
    let router = Router::new().route(
        "/call",
        post(move || async move {
            (
                [
                    ("content-type", c2_http::stream_wire::MEDIA_TYPE),
                    ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                ],
                body.clone(),
            )
        }),
    );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let budget = support::memory_only_budget(1);
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        budget.clone(),
        128,
        Box::new(()),
        HttpStreamCancellation::new(),
    );
    assert!(stream.recv().await.unwrap().is_none());
    assert_eq!(stream.completion().await.unwrap().complete_items, Some(0));
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    server.abort();
}

#[tokio::test]
async fn incomplete_item_is_not_published_and_earlier_item_remains_owned() {
    let mut body = Vec::new();
    body.extend_from_slice(&item_prefix(3));
    body.extend_from_slice(b"one");
    body.extend_from_slice(&item_prefix(4));
    body.extend_from_slice(b"tw");
    let router = Router::new().route(
        "/call",
        post(move || async move {
            (
                [
                    ("content-type", c2_http::stream_wire::MEDIA_TYPE),
                    ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                ],
                body.clone(),
            )
        }),
    );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let budget = support::memory_only_budget(16);
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        budget.clone(),
        128,
        Box::new(()),
        HttpStreamCancellation::new(),
    );
    let first = stream.recv().await.unwrap().unwrap();
    assert_eq!(first.as_ref(), b"one");
    assert!(matches!(stream.recv().await, Err(HttpError::Transport(_))));
    assert_eq!(first.as_ref(), b"one");
    assert_eq!(budget.snapshot().memory.used_bytes, 3);
    drop(first);
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    server.abort();
}

#[tokio::test]
async fn oversized_item_refuses_local_delivery_but_keeps_post_terminal() {
    let mut body = Vec::new();
    body.extend_from_slice(&item_prefix(2));
    body.extend_from_slice(b"ab");
    body.extend_from_slice(&terminal(HttpStreamStatus::Success, 1));
    let router = Router::new().route(
        "/call",
        post(move || async move {
            (
                [
                    ("content-type", c2_http::stream_wire::MEDIA_TYPE),
                    ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                ],
                body.clone(),
            )
        }),
    );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        support::memory_only_budget(1),
        128,
        Box::new(()),
        HttpStreamCancellation::new(),
    );
    let error = stream.recv().await.expect_err("item exceeds B");
    assert!(matches!(error, HttpError::LocalCallRejected(error)
        if error.code == c2_error::ErrorCode::CallCapacityExceeded));
    assert_eq!(stream.completion().await.unwrap().complete_items, Some(1));
    server.abort();
}

#[tokio::test]
async fn delete_submits_intent_and_original_post_reports_terminal() {
    let changed = Arc::new(Notify::new());
    let deletes = Arc::new(AtomicUsize::new(0));
    let post_changed = changed.clone();
    let delete_changed = changed.clone();
    let delete_count = deletes.clone();
    let router = Router::new()
        .route(
            "/call",
            post(move || {
                let changed = post_changed.clone();
                async move {
                    let body = Body::from_stream(futures::stream::unfold(
                        Some(changed),
                        |state| async move {
                            let changed = state?;
                            changed.notified().await;
                            Some((
                                Ok::<_, std::io::Error>(bytes::Bytes::from(terminal(
                                    HttpStreamStatus::Success,
                                    0,
                                ))),
                                None,
                            ))
                        },
                    ));
                    (
                        [
                            ("content-type", c2_http::stream_wire::MEDIA_TYPE),
                            ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                        ],
                        body,
                    )
                }
            }),
        )
        .route(
            "/_calls/{token}",
            delete(move || {
                let changed = delete_changed.clone();
                let count = delete_count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    changed.notify_one();
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let cancellation = HttpStreamCancellation::new();
    let stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        support::memory_only_budget(128),
        128,
        Box::new(()),
        cancellation.clone(),
    );
    cancellation.cancel();
    cancellation.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), stream.completion())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.complete_items, Some(0));
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn cancellation_mid_item_discards_remainder_then_reads_call_end() {
    let first_sent = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let post_first = first_sent.clone();
    let post_resume = resume.clone();
    let delete_resume = resume.clone();
    let router = Router::new()
        .route(
            "/call",
            post(move || {
                let first_sent = post_first.clone();
                let resume = post_resume.clone();
                async move {
                    let body = Body::from_stream(futures::stream::unfold(
                        (0u8, first_sent, resume),
                        |(stage, first_sent, resume)| async move {
                            match stage {
                                0 => {
                                    let mut bytes = item_prefix(2);
                                    bytes.push(b'a');
                                    first_sent.notify_one();
                                    Some((
                                        Ok::<_, std::io::Error>(Bytes::from(bytes)),
                                        (1, first_sent, resume),
                                    ))
                                }
                                1 => {
                                    resume.notified().await;
                                    let mut bytes = vec![b'b'];
                                    bytes
                                        .extend_from_slice(&terminal(HttpStreamStatus::Success, 1));
                                    Some((
                                        Ok::<_, std::io::Error>(Bytes::from(bytes)),
                                        (2, first_sent, resume),
                                    ))
                                }
                                _ => None,
                            }
                        },
                    ));
                    (
                        [
                            ("content-type", c2_http::stream_wire::MEDIA_TYPE),
                            ("x-c2-call-token", "0123456789abcdef0123456789abcdef"),
                        ],
                        body,
                    )
                }
            }),
        )
        .route(
            "/_calls/{token}",
            delete(move || {
                let resume = delete_resume.clone();
                async move {
                    resume.notify_one();
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let cancellation = HttpStreamCancellation::new();
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        support::memory_only_budget(8),
        128,
        Box::new(()),
        cancellation.clone(),
    );
    first_sent.notified().await;
    cancellation.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), stream.completion())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.complete_items, Some(1));
    assert!(stream.recv().await.unwrap().is_none());
    server.abort();
}

#[tokio::test]
async fn close_discards_queued_items_while_delivered_holds_remain_charged() {
    let mut body = Vec::new();
    for byte in [7, 8] {
        body.extend_from_slice(&item_prefix(8));
        body.extend_from_slice(&[byte; 8]);
    }
    body.extend_from_slice(
        &encode_terminal(&HttpStreamTerminal {
            status: HttpStreamStatus::Failed,
            complete_items: Some(2),
            error: Some(c2_error::C2Error::new(
                c2_error::ErrorCode::CallCancelled,
                "consumer cancelled the stream",
            )),
        })
        .unwrap(),
    );
    let router = Router::new().route(
        "/call",
        post(move || {
            let body = body.clone();
            async move { body }
        }),
    );
    let (base, server) = serve(router).await;
    let client = test_http::client_builder().build().unwrap();
    let response = client.post(format!("{base}/call")).send().await.unwrap();
    let budget = support::memory_only_budget(16);
    let mut stream = HttpResponseStream::start(
        response,
        client,
        base,
        "0123456789abcdef0123456789abcdef".into(),
        budget.clone(),
        8,
        Box::new(()),
        HttpStreamCancellation::new(),
    );
    let held = stream.recv().await.unwrap().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while budget.snapshot().memory.used_bytes != 16 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(budget.snapshot().memory.used_bytes, 16);
    stream.cancel();
    let terminal = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        stream.completion_after_cancel(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(terminal.complete_items, Some(2));
    assert_eq!(
        terminal.error.unwrap().code,
        c2_error::ErrorCode::CallCancelled
    );
    assert_eq!(held.as_ref(), &[7; 8]);
    assert_eq!(budget.snapshot().memory.used_bytes, 8);
    drop(held);
    assert_eq!(budget.snapshot().memory.used_bytes, 0);
    server.abort();
}
