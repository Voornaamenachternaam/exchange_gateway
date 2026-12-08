//! Tests for the last-resort panic guard: the `CatchPanicLayer` that turns an
//! escaped handler panic into a 500, and the panic hook that logs the message.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use exchange_gateway::Config;
use exchange_gateway::models::AppState;
use exchange_gateway::storage::Storage;

use super::{build_router, install_panic_hook, panic_payload_message};

/// `MakeWriter` sink that appends every tracing event to a shared buffer.
struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("buffer lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn panic_payload_message_extracts_static_str_and_string() {
    let static_payload = std::panic::catch_unwind(|| panic!("static-probe")).unwrap_err();
    assert_eq!(
        panic_payload_message(static_payload.as_ref()),
        "static-probe"
    );

    let owned_payload =
        std::panic::catch_unwind(|| panic!("{}", String::from("owned-probe"))).unwrap_err();
    assert_eq!(panic_payload_message(owned_payload.as_ref()), "owned-probe");
}

#[test]
fn panic_hook_logs_the_payload_message() {
    let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer_buffer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || BufferWriter(writer_buffer.clone()))
        .with_ansi(false)
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        install_panic_hook();
        // The hook runs on this thread before unwinding, so it sees the
        // thread-local subscriber installed by `with_default`.
        let result = std::panic::catch_unwind(|| panic!("hook-log-probe"));
        assert!(result.is_err(), "probe panic must unwind");
    });

    let logged =
        String::from_utf8(buffer.lock().expect("buffer lock").clone()).expect("panic log is UTF-8");
    assert!(
        logged.contains("hook-log-probe"),
        "panic message missing from log: {logged}"
    );
    assert!(
        logged.contains("panic_guard_tests.rs"),
        "panic location missing from log: {logged}"
    );
}

#[tokio::test]
async fn catch_panic_layer_turns_handler_panic_into_500() {
    let storage = Arc::new(Storage::new("sqlite::memory:").await.expect("storage"));
    storage.init_schema().await.expect("schema");
    let state = Arc::new(AppState::new(
        Config {
            email_enabled: false,
            hmac_secret: secrecy::SecretString::from("a".repeat(32)),
            ..Config::default()
        },
        storage,
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let address = listener.local_addr().expect("listener address");
    let router = build_router(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve router");
    });

    let response = reqwest::get(format!("http://{address}/__panic_probe"))
        .await
        .expect("panic probe request");
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "CatchPanicLayer must answer an escaped panic with 500"
    );

    server.abort();
}
