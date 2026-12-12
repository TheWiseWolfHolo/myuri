//! Only the source of the provider and credential is synthetic. The request
//! builder, live authorization checks, WinHTTP worker and decoder are real.
use super::*;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
const KEYS: &str = "memory-only-first,memory-only-second";

fn endpoint() -> (TcpListener, Provider) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let source = format!(
        "[[provider]]\nid='test'\nbase_url='http://{}/v1'\n",
        listener.local_addr().unwrap()
    );
    let provider = myuri_core::config::parse_providers(&source).unwrap().remove(0);
    (listener, provider)
}

fn route(provider: &Provider) -> Route {
    let model = ModelRef {
        provider: provider.id.clone(),
        model: "offline".into(),
    };
    Route::bind(std::slice::from_ref(provider), &model, |_| Some(KEYS.to_owned()))
        .unwrap()
        .for_request()
        .unwrap()
}

fn submit(
    route: &Route,
    marker: &str,
    state: impl Fn() -> (Provider, &'static str) + Send + Sync + 'static,
) -> Receiver<Event> {
    let (tx, rx) = mpsc::channel();
    let _request = route.send_using(
        "",
        &[Turn::user(marker)],
        None,
        None,
        None,
        &[],
        move |_| {
            let (provider, secret) = state();
            Ok((vec![provider], secret.to_owned()))
        },
        move |event| {
            let _ = tx.send(event);
        },
    );
    rx
}

fn receive(listener: &TcpListener, marker: &str, reply: &str) {
    let until = Instant::now() + WAIT;
    let socket = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("expected a local POST: {e}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.set_write_timeout(Some(WAIT)).unwrap();
    let mut stream = BufReader::new(socket);
    let mut start = String::new();
    stream.read_line(&mut start).unwrap();
    assert_eq!(start, "POST /v1/chat/completions HTTP/1.1\r\n");
    let mut length = None;
    let mut authorized = false;
    loop {
        let mut header = String::new();
        assert!(stream.read_line(&mut header).unwrap() > 0);
        if header == "\r\n" {
            break;
        }
        if let Some((field, value)) = header.split_once(':') {
            if field.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
            if field.eq_ignore_ascii_case("authorization") {
                authorized = value.trim() == "Bearer memory-only-first";
            }
        }
    }
    assert!(authorized);
    let mut bytes = vec![0; length.unwrap()];
    stream.read_exact(&mut bytes).unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["messages"], serde_json::json!([{"role":"user","content":marker}]));
    stream.get_mut().write_all(reply.as_bytes()).unwrap();
}

fn events(rx: Receiver<Event>) -> Vec<Event> {
    let mut items = Vec::new();
    loop {
        match rx.recv_timeout(WAIT) {
            Ok(next) => items.push(next),
            Err(RecvTimeoutError::Disconnected) => return items,
            Err(RecvTimeoutError::Timeout) => panic!("stream worker did not finish"),
        }
    }
}

fn untouched(listener: &TcpListener) {
    // Both listeners remain open until the sender has exited, so even an
    // attempted redirect or replay would have a queued TCP connection.
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn changing_or_revoking_a_route_before_dispatch_reaches_neither_receiver() {
    let (a, source) = endpoint();
    let (b, other) = endpoint();
    let mut off = source.clone();
    off.enabled = false;
    for (new, keys) in [(other, KEYS), (off, KEYS), (source.clone(), "memory-only-replaced")] {
        let selected = source.clone();
        let cycle = AtomicUsize::new(0);
        let result = events(submit(&route(&source), "never-send", move || {
            if cycle.fetch_add(1, Ordering::SeqCst) == 0 {
                (selected.clone(), KEYS)
            } else {
                (new.clone(), keys)
            }
        }));
        assert!(matches!(result.as_slice(),[Event::Error(message)] if message.contains("变化")));
        untouched(&a);
        untouched(&b);
    }
}

#[test]
fn redirect_never_forwards_a_selection_or_credential_to_a_second_receiver() {
    let (a, source) = endpoint();
    let (b, other) = endpoint();
    let first = route(&source);
    let second = route(&other);
    assert_ne!(first.destination_id(), second.destination_id());
    assert_eq!(first.origin(), format!("http://{}", a.local_addr().unwrap()));
    let rx = submit(&first, "only-for-a", move || (source.clone(), KEYS));
    receive(
        &a,
        "only-for-a",
        &format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {}/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            other.base_url
        ),
    );
    assert!(matches!(events(rx).as_slice(), [Event::Dispatch(_), Event::Error(_)]));
    untouched(&a);
    untouched(&b);

    // Positive control: B becomes reachable only on a separate explicit send.
    let rx = submit(&second, "only-for-b", move || (other.clone(), KEYS));
    let data = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    receive(
        &b,
        "only-for-b",
        &format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
            data.len()
        ),
    );
    let received = events(rx);
    assert!(received.iter().any(|e| matches!(e,Event::Text(t) if t=="ok")));
    assert!(matches!(received.last(), Some(Event::Done)));
    untouched(&a);
    untouched(&b);
}

#[test]
fn provider_mapping_takes_priority_over_nearest_and_unknown_models_do_not_fall_through() {
    let (_listener, mut provider) = endpoint();
    provider.plugin = Some("moonshot-native".into());
    let build = |model: &str| {
        let reference = ModelRef {
            provider: provider.id.clone(),
            model: model.into(),
        };
        Route::bind(std::slice::from_ref(&provider), &reference, |_| Some(KEYS.into())).unwrap()
    };
    let route = build("kimi-k3.1-pro").for_request().unwrap();
    let catalog = myuri_core::catalog::Catalog::default();
    let info = route.model_info(&catalog).unwrap();
    assert_eq!(route.capabilities(&catalog), (None, None));
    assert_eq!(
        route.requested_level(Some(Reasoning::Medium), Some(&info)),
        Some(Reasoning::Medium)
    );
    assert_eq!(route.display_level(Reasoning::Medium, &info.levels()), Reasoning::High);
    assert!(build("no-such-mapping").for_request().is_err());
    let adapter = route.adapter.as_ref().unwrap();
    let list = crate::models::Upstream::mapped(adapter, &["existing-only".to_owned()]);
    assert!(list.offline && !list.complete && list.added.contains(&route.model));
}

#[test]
fn accepted_post_then_real_disconnect_never_replays_with_the_second_key() {
    let (a, source) = endpoint();
    let (b, _) = endpoint();
    let rx = submit(&route(&source), "submit-exactly-once", move || (source.clone(), KEYS));
    // Accept the entire POST, then close the stream before sending any SSE
    // event. The second key remains available throughout the failure.
    receive(
        &a,
        "submit-exactly-once",
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n: started\n\n",
    );
    let received = events(rx);
    assert!(matches!(received.as_slice(), [Event::Dispatch(_), Event::Error(_)]));
    untouched(&a);
    untouched(&b);
}
