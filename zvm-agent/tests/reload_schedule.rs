// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! SIGHUP moves an idle export forward, keeps a retry delay, and the domain
//! filter covers the dispatch histogram.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::monitor::encode_processor;

/// Answer every POST with `status` and report when it arrived.
fn collector(status: &'static str) -> (String, Receiver<Instant>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, posts) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 2 {
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0_u8; length];
            reader.read_exact(&mut body).unwrap();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            if sender.send(Instant::now()).is_err() {
                break;
            }
        }
    });
    (format!("http://127.0.0.1:{port}/v1/metrics"), posts)
}

fn scratch(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("zvm-agent-{name}-{}", std::process::id()))
}

/// Start with a 60 second interval, wait for the first POST, then reload with
/// a 1 second interval. Returns how long the second POST took, if it came.
fn second_post_after_reload(name: &str, status: &'static str, wait: Duration) -> Option<Duration> {
    let (endpoint, posts) = collector(status);
    let config = scratch(name);
    let write = |millis: u32| {
        let text = format!("endpoint = {endpoint}\nflush_interval_ms = {millis}\n");
        std::fs::write(&config, text).unwrap();
    };
    write(60_000);
    let mut child = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--config")
        .arg(&config)
        .args(["--backoff-initial-ms", "4000", "--flush-timeout", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let first = posts.recv_timeout(Duration::from_secs(10));
    thread::sleep(Duration::from_millis(300));
    write(1_000);
    hang_up(&child);
    let second = posts.recv_timeout(wait);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&config);
    let first = first.expect("the first export did not arrive");
    second.ok().map(|at| at.duration_since(first))
}

fn hang_up(child: &Child) {
    let status = Command::new("sh")
        .args(["-c", &format!("kill -HUP {}", child.id())])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_shorter_interval_moves_an_idle_export_forward() {
    let gap = second_post_after_reload("idle", "200 OK", Duration::from_secs(8));
    assert!(gap.is_some(), "the export kept the old 60 second deadline");
}

#[test]
fn a_shorter_interval_keeps_the_retry_delay() {
    let gap = second_post_after_reload("retry", "503 Unavailable", Duration::from_secs(12))
        .expect("the retry did not happen");
    assert!(gap >= Duration::from_millis(3_800), "retried after {gap:?}");
}

#[test]
fn the_dispatch_histogram_follows_the_processor_domain() {
    let frames = scratch("dispatch");
    std::fs::write(&frames, encode_processor(0, 200_000, 800)).unwrap();
    let export = |domains: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
            .args(["--once", "--print", "--domains", domains])
            .arg("--monitor-frames")
            .arg(&frames)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let with = export("processor");
    let without = export("storage");
    let _ = std::fs::remove_file(&frames);
    assert!(with.contains("zvm.monitor.dispatch.latency"));
    assert!(!without.contains("zvm.monitor.dispatch.latency"));
    assert!(without.contains("zvm.agent.scrape.duration"));
}
