// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! A batch the collector refuses for good is reported, not dropped silently.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const PARTIAL: &str = r#"{"partialSuccess":{"rejectedDataPoints":"1"}}"#;

/// Answer every POST with `status` and `body`. Returns the endpoint.
fn collector(status: &'static str, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            answer(stream.unwrap(), status, body);
        }
    });
    format!("http://127.0.0.1:{port}/v1/metrics")
}

fn answer(mut stream: TcpStream, status: &str, body: &str) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end().to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line.is_empty() {
            break;
        }
    }
    let mut request = vec![0_u8; length];
    reader.read_exact(&mut request).unwrap();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn agent(endpoint: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zvm-agent"));
    command
        .args(["--otlp-endpoint", endpoint])
        .args(["--otlp-timeout", "5", "--flush-timeout", "5"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn run_once(status: &'static str, body: &'static str) -> (Option<i32>, String) {
    let output = agent(&collector(status, body))
        .arg("--once")
        .output()
        .unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn one_shot_run_fails_when_the_collector_refuses_the_batch() {
    let (code, stderr) = run_once("401 Unauthorized", "secret-response-body");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("OTLP export returned HTTP 401; not retrying"),
        "{stderr}"
    );
    assert!(stderr.contains("samples were not delivered"), "{stderr}");
    assert!(!stderr.contains("secret-response-body"), "{stderr}");
}

#[test]
fn one_shot_run_fails_when_some_points_are_rejected() {
    let (code, stderr) = run_once("200 OK", PARTIAL);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("rejected 1 data points"), "{stderr}");
    assert!(
        stderr.contains("OTLP export failed; 1 samples were not delivered"),
        "{stderr}"
    );
}

#[test]
fn one_shot_run_succeeds_quietly_when_everything_is_stored() {
    let (code, stderr) = run_once("200 OK", "{}");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stderr, "");
}

#[test]
fn a_collection_error_still_flushes_the_queue() {
    let frames = std::env::temp_dir().join(format!("zvm-agent-gone-{}", std::process::id()));
    std::fs::write(&frames, "LINUX1 5\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let child = agent(&endpoint)
        .args(["--interval", "1", "--backoff-initial-ms", "3000"])
        .arg("--monitor-file")
        .arg(&frames)
        .spawn()
        .unwrap();
    // The first export fails, so its batch waits while the next scrape breaks.
    answer(listener.accept().unwrap().0, "503 Unavailable", "");
    std::fs::remove_file(&frames).unwrap();
    let (sender, delivered) = mpsc::channel();
    thread::spawn(move || {
        answer(listener.accept().unwrap().0, "200 OK", "{}");
        let _ = sender.send(Instant::now());
    });
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        delivered.recv_timeout(Duration::from_secs(1)).is_ok(),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cannot read"), "{stderr}");
}

#[test]
fn continuous_run_reports_the_refusal_and_keeps_going() {
    let endpoint = collector("401 Unauthorized", "");
    let mut child = agent(&endpoint).args(["--interval", "1"]).spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("HTTP 401; not retrying") && sender.send(()).is_err() {
                break;
            }
        }
    });
    let reported = (0..2).all(|_| lines.recv_timeout(Duration::from_secs(10)).is_ok());
    let running = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(reported, "refusals were not reported");
    assert!(running, "the agent exited after a refusal");
}
