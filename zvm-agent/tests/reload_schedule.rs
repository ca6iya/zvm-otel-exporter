// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! SIGHUP moves an idle export forward, keeps a retry delay and the collector,
//! and changes the domains. The domain filter covers the dispatch histogram.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::monitor::encode_processor;

/// Answer every POST with `status` and report when it arrived and its body.
fn collector(status: &'static str) -> (String, Receiver<(Instant, String)>) {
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
            let body = String::from_utf8(body).unwrap();
            if sender.send((Instant::now(), body)).is_err() {
                break;
            }
        }
    });
    (format!("http://127.0.0.1:{port}/v1/metrics"), posts)
}

fn scratch(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("zvm-agent-{name}-{}", std::process::id()))
}

struct Agent {
    child: Child,
    config: PathBuf,
}

impl Agent {
    fn start(name: &str, config_text: &str, args: &[&str]) -> Self {
        let config = scratch(name);
        std::fs::write(&config, config_text).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
            .arg("--config")
            .arg(&config)
            .args(["--flush-timeout", "1"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { child, config }
    }

    fn reload(&self, config_text: &str) {
        std::fs::write(&self.config, config_text).unwrap();
        hang_up(&self.child);
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.config);
    }
}

/// Start with a 60 second interval, wait for the first POST, then reload with
/// a 1 second interval. Returns how long the second POST took, if it came.
fn second_post_after_reload(
    name: &str,
    status: &'static str,
    pause: Duration,
    wait: Duration,
) -> Option<Duration> {
    let (endpoint, posts) = collector(status);
    let text = |millis: u32| format!("endpoint = {endpoint}\nflush_interval_ms = {millis}\n");
    let agent = Agent::start(name, &text(60_000), &["--backoff-initial-ms", "4000"]);
    let (first, _) = posts
        .recv_timeout(Duration::from_secs(10))
        .expect("the first export did not arrive");
    thread::sleep(pause);
    agent.reload(&text(1_000));
    let second = posts.recv_timeout(wait);
    second.ok().map(|(at, _)| at.duration_since(first))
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
    let gap = second_post_after_reload(
        "idle",
        "200 OK",
        Duration::from_millis(300),
        Duration::from_secs(8),
    );
    assert!(gap.is_some(), "the export kept the old 60 second deadline");
}

#[test]
fn a_shorter_interval_keeps_the_retry_delay() {
    // A delay that starts again at the reload ends 6 seconds after the first POST.
    let gap = second_post_after_reload(
        "retry",
        "503 Unavailable",
        Duration::from_secs(2),
        Duration::from_secs(12),
    )
    .expect("the retry did not happen");
    assert!(gap >= Duration::from_millis(3_800), "retried after {gap:?}");
    assert!(gap < Duration::from_millis(5_500), "retried after {gap:?}");
}

#[test]
fn a_reload_does_not_move_batches_to_another_collector() {
    let (first, first_posts) = collector("503 Unavailable");
    let (second, second_posts) = collector("200 OK");
    let text = |endpoint: &str| format!("endpoint = {endpoint}\nflush_interval_ms = 1000\n");
    let agent = Agent::start("move", &text(&first), &["--backoff-initial-ms", "1000"]);
    let wait = Duration::from_secs(10);
    first_posts.recv_timeout(wait).expect("no first export");
    agent.reload(&text(&second));
    for _ in 0..2 {
        first_posts.recv_timeout(wait).expect("the retry stopped");
    }
    assert!(second_posts.try_recv().is_err());
}

#[test]
fn a_refused_endpoint_leaves_the_other_settings_alone() {
    let frames = scratch("refused-frames");
    std::fs::write(&frames, encode_processor(0, 200_000, 800)).unwrap();
    let (first, first_posts) = collector("200 OK");
    let (second, second_posts) = collector("200 OK");
    let text = |endpoint: &str, domains: &str| {
        format!("endpoint = {endpoint}\nflush_interval_ms = 1000\ndomains = {domains}\n")
    };
    let agent = Agent::start(
        "refused",
        &text(&first, "storage"),
        &["--monitor-frames", frames.to_str().unwrap()],
    );
    let next = || first_posts.recv_timeout(Duration::from_secs(10)).unwrap().1;
    next();
    agent.reload(&text(&second, "processor"));
    // The first of these may have started before the reload.
    let changed = (0..3).any(|_| next().contains("zvm.monitor.dispatch.latency"));
    let _ = std::fs::remove_file(&frames);
    assert!(!changed);
    assert!(second_posts.try_recv().is_err());
}

#[test]
fn a_reload_changes_the_exported_domains() {
    let frames = scratch("domain-frames");
    std::fs::write(&frames, encode_processor(0, 200_000, 800)).unwrap();
    let (endpoint, posts) = collector("200 OK");
    let text = |domains: &str| {
        format!("endpoint = {endpoint}\nflush_interval_ms = 1000\ndomains = {domains}\n")
    };
    let agent = Agent::start(
        "domains",
        &text("storage"),
        &["--monitor-frames", frames.to_str().unwrap()],
    );
    let next = || posts.recv_timeout(Duration::from_secs(10)).unwrap().1;
    assert!(!next().contains("zvm.monitor.dispatch.latency"));
    agent.reload(&text("processor"));
    // One export may have started before the reload.
    let changed = (0..3).any(|_| next().contains("zvm.monitor.dispatch.latency"));
    let _ = std::fs::remove_file(&frames);
    assert!(changed);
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
