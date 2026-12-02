#![cfg(feature = "logmon-test")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing_init::{logmon_test, logmon_test_runtime};
use tracing_subscriber::Layer;

#[logmon_test]
fn sync_child() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("LOGMON_CHILD_UNCONFIGURED").is_some() {
        // A local cargo test must be free to install its own collector.
        tracing::subscriber::set_global_default(tracing_subscriber::registry())?;
    }
    if std::env::var_os("LOGMON_CHILD_PANIC").is_some() {
        tracing::info!("before panic");
        panic!("intentional fixture failure");
    }
    Ok(())
}

#[logmon_test(flavor = "multi_thread", worker_threads = 2)]
async fn async_child() {
    std::thread::spawn(|| {
        tracing::info!(test_attempt_id = "incorrect", "thread without parent");
        let _span = tracing::info_span!(parent: None, "detached-thread").entered();
    })
    .join()
    .unwrap();
    tokio::spawn(async {
        tracing::info!("task without parent");
        let _span = tracing::info_span!(parent: None, "detached-task").entered();
    })
    .await
    .unwrap();
}

#[logmon_test]
#[ignore = "attribute preservation fixture"]
#[should_panic(expected = "fixture")]
fn preserves_libtest_attributes() {
    panic!("fixture");
}

const ID: &str = "0123456789abcdeffedcba9876543210";

struct AssertionLayer(Arc<AtomicBool>);

impl<S: tracing::Subscriber> Layer<S> for AssertionLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "logmon_assertion_layer_fixture" {
            self.0.store(true, Ordering::Release);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawned in its own process to install the global subscriber"]
async fn assertion_layer_child() {
    let seen = Arc::new(AtomicBool::new(false));
    let attempt = logmon_test_runtime::begin_with_layer(
        "assertion_layer_child",
        AssertionLayer(seen.clone()),
    )
    .unwrap();
    assert_eq!(
        attempt.is_some(),
        std::env::var("LOGMON_TEST_TRACE_ID").as_deref() == Ok(ID)
    );
    logmon_test_runtime::instrument(
        async {
            tokio::spawn(async {
                let _span = tracing::info_span!("assertion-layer-task").entered();
                tracing::info!(target: "logmon_assertion_layer_fixture", "observed by both layers");
            })
            .await
            .unwrap();
            assert!(
                seen.load(Ordering::Acquire),
                "the assertion layer saw the spawned task's event"
            );
            if std::env::var_os("LOGMON_CHILD_PANIC").is_some() {
                panic!("intentional fixture failure");
            }
        },
        &attempt,
    )
    .await;
}

fn child(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test])
        .env_remove("LOGMON_CHILD_PANIC");
    command
}

fn capture(mut command: Command, panic: bool) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", tcp.local_addr().unwrap());
    tcp.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let collector = std::thread::spawn(move || {
        let mut spans = Vec::new();
        loop {
            let mut stream = match tcp.accept() {
                Ok((socket, _)) => socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            for rs in payload["resourceSpans"].as_array().unwrap() {
                for scope in rs["scopeSpans"].as_array().unwrap() {
                    spans.extend(scope["spans"].as_array().unwrap().iter().cloned());
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        }
        spans
    });
    command
        .env("LOGMON_TEST_TRACE_ID", ID)
        .env("LOGMON_TEST_OTLP_ENDPOINT", endpoint)
        .env(
            "LOGMON_TEST_GELF_ADDR",
            udp.local_addr().unwrap().to_string(),
        )
        .env_remove("LOGMON_CHILD_UNCONFIGURED")
        .env_remove("RUST_LOG");
    if panic {
        command.env("LOGMON_CHILD_PANIC", "1");
    }
    let output = command.output().unwrap();
    done.store(true, Ordering::Release);
    let spans = collector.join().unwrap();
    assert_eq!(output.status.success(), !panic, "{output:?}");
    if panic {
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("intentional fixture failure"),
            "{output:?}"
        );
    }
    let mut logs = Vec::new();
    let mut buf = [0; 65536];
    udp.set_nonblocking(true).unwrap();
    while let Ok(len) = udp.recv(&mut buf) {
        logs.push(serde_json::from_slice(&buf[..len]).unwrap());
    }
    (logs, spans)
}

fn assert_telemetry(
    logs: &[serde_json::Value],
    spans: &[serde_json::Value],
    messages: &[&str],
    names: &[&str],
) {
    for msg in messages {
        let row = logs
            .iter()
            .find(|row| row["short_message"] == *msg)
            .unwrap_or_else(|| panic!("missing {msg}: {logs:?}"));
        assert_eq!(row["_test_attempt_id"], ID);
        assert_eq!(row["_trace_id"], ID);
    }
    for name in names {
        let span = spans
            .iter()
            .find(|s| s["name"] == *name)
            .unwrap_or_else(|| panic!("missing {name}: {spans:?}"));
        assert_eq!(span["traceId"].as_str().unwrap().to_ascii_lowercase(), ID);
        assert!(span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["key"] == "test_attempt_id" && a["value"]["stringValue"] == ID));
    }
}

#[test]
fn nextest_context_survives_detached_threads_async_tasks_and_unwind() {
    for (test, panics, messages, names) in [
        (
            "async_child",
            false,
            &["thread without parent", "task without parent"][..],
            &["rust.test", "detached-thread", "detached-task"][..],
        ),
        (
            "sync_child",
            true,
            &["before panic"][..],
            &["rust.test"][..],
        ),
    ] {
        let (logs, spans) = capture(child(test), panics);
        assert_telemetry(&logs, &spans, messages, names);
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sync_child"])
        .env_remove("LOGMON_TEST_TRACE_ID")
        .env_remove("LOGMON_CHILD_PANIC")
        .env("LOGMON_CHILD_UNCONFIGURED", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn assertion_layer_shares_exporters_and_falls_back_when_telemetry_is_unavailable() {
    for trace in [None, Some("invalid")] {
        let mut command = child("assertion_layer_child");
        command.arg("--ignored").env_remove("LOGMON_TEST_TRACE_ID");
        if let Some(trace) = trace {
            command.env("LOGMON_TEST_TRACE_ID", trace);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    for panics in [false, true] {
        let mut command = child("assertion_layer_child");
        command.arg("--ignored");
        let (logs, spans) = capture(command, panics);
        assert_telemetry(
            &logs,
            &spans,
            &["observed by both layers"],
            &["rust.test", "assertion-layer-task"],
        );
    }
}
