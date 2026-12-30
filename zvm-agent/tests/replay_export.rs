// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Replay a multi-domain capture, including a corrupt frame, through the agent.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::monitor;

#[test]
fn replay_exports_every_domain_after_a_corrupt_frame() {
    let scratch = Scratch::new("export");
    let dir = &scratch.0;
    let mut raw = monitor::synthetic_capture(1);
    let guest = monitor::encode_frame("LINUX1", 2_000_000).unwrap();
    let at = raw.len() - guest.len();
    raw.splice(at..at, b"\xff\xfe junk".iter().copied());
    let capture = dir.join("capture.bin");
    std::fs::write(&capture, &raw).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut socket, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        panic!("replay client did not connect");
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("replay collector accept failed: {err}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let got = read_http(&mut socket);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        got
    });

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let child = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .env("ZVM_AGENT_OTLP_TOKEN", "unit-test-token")
        .arg("--replay")
        .arg(&capture)
        .arg("--once")
        .arg("--otlp-endpoint")
        .arg(format!("http://127.0.0.1:{port}/v1/metrics"))
        .arg("--otlp-header")
        .arg("Authorization=bearer-env:ZVM_AGENT_OTLP_TOKEN")
        .arg("--otlp-timeout")
        .arg("5")
        .arg("--proc-root")
        .arg(manifest.join("fixtures/proc"))
        .arg("--sysinfo")
        .arg(dir.join("no-sysinfo"))
        .arg("--hypfs")
        .arg(dir.join("no-hypfs"))
        .arg("--host-name")
        .arg("LPAR01")
        .arg("--system-name")
        .arg("ZVMTEST")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let status = wait_or_kill(child, Duration::from_secs(15));
    assert!(status.expect("the replay did not end").success());
    let body = handle.join().unwrap();
    assert!(body.contains("Authorization: Bearer unit-test-token\r\n"));
    assert!(!body.contains("bearer-env:"));
    for name in [
        "zvm.monitor.system.cpu.count",
        "zvm.monitor.system.cpu.utilization",
        "zvm.monitor.processor.utilization",
        "zvm.processor.id",
        "zvm.monitor.paging.allocated",
        "zvm.monitor.paging.used",
        "zvm.monitor.paging.rate",
        "zvm.monitor.paging.utilization",
        "zvm.monitor.scheduler.queue.depth",
        "zvm.scheduler.queue",
        "zvm.monitor.user.queue.depth",
        "zvm.monitor.dasd.io",
        "zvm.monitor.dasd.throughput",
        "zvm.device.id",
        "0190",
        "zvm.monitor.guest.cpu.time",
        "LINUX1",
        "zvm.monitor.dispatch.latency",
        "zvm.agent.scrape.duration",
        "explicitBounds",
        "zvm.monitor.decode",
        "skipped",
    ] {
        assert!(body.contains(name), "{name} missing from replay export");
    }
    let skipped = body
        .split("\"stringValue\":\"skipped\"")
        .nth(1)
        .unwrap_or("");
    let value = skipped.split("\"asDouble\":").nth(1).unwrap_or("");
    assert!(
        value.starts_with("1.0") || value.starts_with("2.0") || value.starts_with("3.0"),
        "corrupt frame was not counted: {value}"
    );
}

/// The config a service uses sets an interval. A replay still ends.
#[test]
fn replay_with_a_service_config_runs_once() {
    let scratch = Scratch::new("once");
    let dir = &scratch.0;
    let capture = dir.join("capture.bin");
    std::fs::write(&capture, monitor::synthetic_capture(1)).unwrap();
    let config = dir.join("agent.conf");
    std::fs::write(&config, "flush_interval_ms = 50\n").unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--replay")
        .arg(&capture)
        .arg("--config")
        .arg(&config)
        .arg("--hypfs")
        .arg(dir.join("no-hypfs"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let status = wait_or_kill(child, Duration::from_secs(5));
    assert!(status.expect("the replay did not end").success());
}

/// The exit status, or `None` when the child had to be killed.
fn wait_or_kill(mut child: Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A new directory that is removed even when the test panics.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("zvm-replay-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn tracked_files_have_no_local_identifiers() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let listed = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(listed.status.success());
    let needles = [
        needle(&["/home/", "manuel"]),
        needle(&["ms", "02"]),
        needle(&["192.168.", "1."]),
    ];
    for path in listed.stdout.split(|byte| *byte == 0) {
        if path.is_empty() {
            continue;
        }
        let path = root.join(String::from_utf8_lossy(path).as_ref());
        let text = if path.is_symlink() {
            path.read_link().unwrap().to_string_lossy().into_owned()
        } else {
            String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned()
        };
        for item in &needles {
            assert!(
                !text.contains(item),
                "{} contains a local-only identifier",
                path.display()
            );
        }
    }
}

fn needle(parts: &[&str]) -> String {
    parts.concat()
}

fn read_http(socket: &mut std::net::TcpStream) -> String {
    let mut got = Vec::new();
    let mut buf = [0_u8; 8192];
    let mut header_end = None;
    let mut content_length = 0_usize;
    loop {
        match socket.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                got.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(offset) = got.windows(4).position(|window| window == b"\r\n\r\n") {
                        header_end = Some(offset + 4);
                        content_length = content_length_of(&got[..offset]);
                    }
                }
                if let Some(end) = header_end {
                    if got.len() >= end + content_length {
                        break;
                    }
                }
            }
        }
        if got.len() > 2_000_000 {
            break;
        }
    }
    String::from_utf8_lossy(&got).into_owned()
}

fn content_length_of(headers: &[u8]) -> usize {
    let text = String::from_utf8_lossy(headers);
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return value.trim().parse().unwrap_or(0);
        }
    }
    0
}
