// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! In-process OTLP receivers for replay, header case, token files, and reload.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::grpc;
use zvm_agent::monitor;
use zvm_agent::otlp::{self, CaBundle, ExportTarget, Header, Protocol};

#[test]
fn grpc_rotates_a_bearer_file_and_lowercases_the_header() {
    let dir = std::env::temp_dir().join(format!("zvm-grpc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let token = dir.join("token");
    std::fs::write(&token, "alpha-token\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || grpc::collect(listener, None, 2, Duration::from_secs(8)));
    let header = format!("bearer-file:{}", token.display());
    let body = sample_json();
    for value in ["alpha-token", "beta-token"] {
        if value == "beta-token" {
            std::fs::write(&token, "beta-token\n").unwrap();
        }
        otlp::post_export(
            &ExportTarget {
                endpoint: format!("http://127.0.0.1:{port}"),
                timeout: Duration::from_secs(4),
                headers: vec![Header::parse("Authorization", &header).unwrap()],
                ca: None,
                protocol: Protocol::Grpc,
            },
            &body,
        )
        .unwrap();
    }
    let captured = handle.join().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer alpha-token")
    );
    assert_eq!(
        captured[1].header("authorization"),
        Some("Bearer beta-token")
    );
    assert!(captured[0]
        .headers
        .iter()
        .any(|(name, _)| name == "authorization"));
    assert!(!captured[0]
        .headers
        .iter()
        .any(|(name, _)| name == "Authorization"));
    let decoded = grpc::decode_export_request(&captured[0].body).unwrap();
    assert!(decoded.metrics.iter().any(|m| {
        m.name == "zvm.monitor.system.cpu.count"
            && matches!(&m.kind, grpc::DecodedKind::Gauge(pts) if pts.first().map(|p| p.value) == Some(2.0))
    }));
    assert!(decoded.metrics.iter().any(|m| {
        m.name == "zvm.monitor.dispatch.latency"
            && matches!(&m.kind, grpc::DecodedKind::Histogram { points, .. }
                if points.first().map(|p| p.explicit_bounds.as_slice()) == Some(&[0.005][..])
                    && points[0].attributes.iter().any(|(_, v)| v == "LINUX1"))
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn grpc_tls_uses_the_test_ca() {
    let dir = std::env::temp_dir().join(format!("zvm-grpc-tls-{}-{}", std::process::id(), salt()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    let pfx = dir.join("identity.p12");
    assert!(Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            cert.to_str().unwrap(),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("openssl")
        .args([
            "pkcs12",
            "-export",
            "-out",
            pfx.to_str().unwrap(),
            "-inkey",
            key.to_str().unwrap(),
            "-in",
            cert.to_str().unwrap(),
            "-passout",
            "pass:changeit",
        ])
        .status()
        .unwrap()
        .success());
    let identity =
        native_tls::Identity::from_pkcs12(&std::fs::read(&pfx).unwrap(), "changeit").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle =
        thread::spawn(move || grpc::collect(listener, Some(identity), 1, Duration::from_secs(8)));
    let token = dir.join("token");
    std::fs::write(&token, "unit-test-token\n").unwrap();
    otlp::post_export(
        &ExportTarget {
            endpoint: format!("https://localhost:{port}"),
            timeout: Duration::from_secs(5),
            headers: vec![Header::parse(
                "Authorization",
                &format!("bearer-file:{}", token.display()),
            )
            .unwrap()],
            ca: Some(CaBundle::load(&cert.to_string_lossy()).unwrap()),
            protocol: Protocol::Grpc,
        },
        &sample_json(),
    )
    .unwrap();
    let captured = handle.join().unwrap();
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer unit-test-token")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replay_over_grpc_keeps_metrics_after_a_corrupt_frame() {
    let dir = std::env::temp_dir().join(format!("zvm-replay-grpc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut raw = monitor::synthetic_capture(1);
    let guest = monitor::encode_frame("LINUX1", 2_000_000).unwrap();
    let at = raw.len() - guest.len();
    raw.splice(at..at, b"\xff\xfe junk".iter().copied());
    let capture = dir.join("capture.bin");
    std::fs::write(&capture, raw).unwrap();
    let token = dir.join("token");
    std::fs::write(&token, "unit-test-token\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || grpc::collect(listener, None, 1, Duration::from_secs(8)));
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let status = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--replay")
        .arg(&capture)
        .arg("--once")
        .arg("--otlp-protocol")
        .arg("grpc")
        .arg("--otlp-endpoint")
        .arg(format!("http://127.0.0.1:{port}"))
        .arg("--otlp-header")
        .arg(format!("Authorization=bearer-file:{}", token.display()))
        .arg("--otlp-timeout")
        .arg("5")
        .arg("--proc-root")
        .arg(manifest.join("fixtures/proc"))
        .arg("--sysinfo")
        .arg(dir.join("no-sysinfo"))
        .arg("--hypfs")
        .arg(dir.join("no-hypfs"))
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    let captured = handle.join().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer unit-test-token")
    );
    let decoded = grpc::decode_export_request(&captured[0].body).unwrap();
    for name in [
        "zvm.monitor.system.cpu.count",
        "zvm.monitor.processor.utilization",
        "zvm.monitor.paging.allocated",
        "zvm.monitor.scheduler.queue.depth",
        "zvm.monitor.user.queue.depth",
        "zvm.monitor.dasd.io",
        "zvm.monitor.guest.cpu.time",
        "zvm.monitor.dispatch.latency",
        "zvm.agent.scrape.duration",
    ] {
        assert!(
            decoded.metrics.iter().any(|m| m.name == name),
            "{name} missing from grpc replay"
        );
    }
    assert!(decoded.metrics.iter().any(|m| {
        m.name == "zvm.monitor.dispatch.latency"
            && matches!(&m.kind, grpc::DecodedKind::Histogram { points, .. }
                if points.first().map(|p| !p.explicit_bounds.is_empty()).unwrap_or(false))
    }));
    let payload = String::from_utf8_lossy(&captured[0].body);
    for attr in ["LINUX1", "0190", "skipped"] {
        assert!(payload.contains(attr), "{attr} missing from grpc replay");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_reload_preserves_the_exporter() {
    let dir = std::env::temp_dir().join(format!("zvm-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let token = dir.join("token");
    std::fs::write(&token, "alpha-token\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let auths = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let recorded = Arc::clone(&auths);
    let flag = Arc::clone(&stop);
    let server = thread::spawn(move || collect_http(listener, recorded, flag));
    let config = dir.join("agent.conf");
    std::fs::write(
        &config,
        format!(
            "endpoint = http://127.0.0.1:{port}/v1/metrics\nflush_interval_ms = 300\ntimeout_ms = 2000\nheader.Authorization = bearer-file:{}\n",
            token.display()
        ),
    )
    .unwrap();
    let capture = dir.join("capture.bin");
    std::fs::write(&capture, monitor::synthetic_capture(1)).unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let agent = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--config")
        .arg(&config)
        .arg("--replay")
        .arg(&capture)
        .arg("--interval")
        .arg("1")
        .arg("--proc-root")
        .arg(manifest.join("fixtures/proc"))
        .arg("--sysinfo")
        .arg(dir.join("no-sysinfo"))
        .arg("--hypfs")
        .arg(dir.join("no-hypfs"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut agent = Agent(Some(agent));
    wait_for(&auths, "Bearer alpha-token");
    let missing_ca = format!(
        "ca_file = {}\nheader.Authorization = bearer-file:{}\n",
        dir.join("missing-ca.pem").display(),
        token.display()
    );
    let missing_token = format!(
        "header.Authorization = bearer-file:{}\n",
        dir.join("missing-token").display()
    );
    for (settings, next) in [(missing_ca, "beta-token"), (missing_token, "gamma-token")] {
        let endpoint = format!("endpoint = http://127.0.0.1:{port}/v1/metrics\n");
        std::fs::write(&config, endpoint + &settings).unwrap();
        assert!(
            Command::new("kill")
                .args(["-HUP", &agent.id().to_string()])
                .status()
                .expect("kill -HUP must run")
                .success(),
            "kill -HUP failed"
        );
        thread::sleep(Duration::from_millis(400));
        std::fs::write(&token, format!("{next}\n")).unwrap();
        wait_for(&auths, &format!("Bearer {next}"));
    }
    assert!(
        Command::new("kill")
            .args(["-TERM", &agent.id().to_string()])
            .status()
            .expect("kill -TERM must run")
            .success(),
        "kill -TERM failed"
    );
    let output = agent.output();
    stop.store(true, Ordering::SeqCst);
    let _ = TcpListener::bind("127.0.0.1:0");
    let _ = server.join();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("config reload failed").count(),
        2,
        "stderr was {stderr}"
    );
    let seen = auths.lock().unwrap().clone();
    assert!(seen.iter().any(|item| item == "Bearer alpha-token"));
    assert!(seen.iter().any(|item| item == "Bearer beta-token"));
    assert!(!seen.iter().any(|item| item.contains("missing-token")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_config_and_dump_schema() {
    let dir = std::env::temp_dir().join(format!("zvm-validate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dumped = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--dump-schema")
        .output()
        .unwrap();
    assert!(dumped.status.success());
    let text = String::from_utf8_lossy(&dumped.stdout);
    assert!(text.contains("\"name\":\"zvm.monitor.dasd.io\""));
    assert!(text.contains("\"origin\":\"monitor-fixture\""));
    assert!(!text.contains("bearer"));

    let token = dir.join("token");
    std::fs::write(&token, "unit-test-token\n").unwrap();
    let cert = dir.join("ca.pem");
    let key = dir.join("ca.key");
    assert!(Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            cert.to_str().unwrap(),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=test-ca",
        ])
        .status()
        .unwrap()
        .success());
    let config = dir.join("agent.conf");
    std::fs::write(
        &config,
        format!(
            "ca_file = {}\nheader.Authorization = bearer-file:{}\n",
            cert.display(),
            token.display()
        ),
    )
    .unwrap();
    let ok = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--config")
        .arg(&config)
        .arg("--validate-config")
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stderr).contains("configuration ok"));
    assert!(!String::from_utf8_lossy(&ok.stderr).contains("unit-test-token"));

    std::fs::write(
        &config,
        format!(
            "header.Authorization = bearer-file:{}\n",
            dir.join("missing-token").display()
        ),
    )
    .unwrap();
    let bad = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--config")
        .arg(&config)
        .arg("--validate-config")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(err.contains("bearer token file"));
    assert!(!err.contains("unit-test-token"));

    let fifo = dir.join("fifo");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    for (header, expected) in [
        (
            "bearer-env:ZVM_AGENT_TEST_UNSET".to_string(),
            "ZVM_AGENT_TEST_UNSET",
        ),
        (
            format!("bearer-file:{}", fifo.display()),
            "not a regular file",
        ),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
            .env_remove("ZVM_AGENT_TEST_UNSET")
            .arg("--otlp-header")
            .arg(format!("Authorization={header}"))
            .arg("--validate-config")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                panic!("validation of {header} did not end");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(expected), "{err}");
    }
    // Printing a snapshot sends nothing, so it does not need the token.
    let printed = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .env_remove("ZVM_AGENT_TEST_UNSET")
        .args(["--once", "--otlp-header"])
        .arg("Authorization=bearer-env:ZVM_AGENT_TEST_UNSET")
        .output()
        .unwrap();
    assert!(printed.status.success());
    assert!(printed.stdout.starts_with(b"{"));

    let bad_endpoint = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--otlp-endpoint")
        .arg("nonsense")
        .arg("--validate-config")
        .output()
        .unwrap();
    assert!(!bad_endpoint.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn series_cap_drops_and_metrics_reload_toggle_update_health_endpoint() {
    let dir = std::env::temp_dir().join(format!("zvm-metrics-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let health_probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let health_port = health_probe.local_addr().unwrap().port();
    drop(health_probe);
    let config = dir.join("agent.conf");
    std::fs::write(&config, "max_series = 1\nmetrics = false\n").unwrap();
    let capture = dir.join("capture.bin");
    std::fs::write(&capture, monitor::synthetic_capture(1)).unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let agent = Command::new(env!("CARGO_BIN_EXE_zvm-agent"))
        .arg("--config")
        .arg(&config)
        .arg("--replay")
        .arg(&capture)
        .arg("--interval")
        .arg("1")
        .arg("--health-addr")
        .arg(format!("127.0.0.1:{health_port}"))
        .arg("--proc-root")
        .arg(manifest.join("fixtures/proc"))
        .arg("--sysinfo")
        .arg(dir.join("no-sysinfo"))
        .arg("--hypfs")
        .arg(dir.join("no-hypfs"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut agent = Agent(Some(agent));
    let addr: std::net::SocketAddr = format!("127.0.0.1:{health_port}").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(mut stream) = TcpStream::connect(addr) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.write_all(
                b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            );
            let resp = read_http(&mut stream);
            if resp.contains("200 OK") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "/healthz did not start");
        thread::sleep(Duration::from_millis(50));
    }
    let mut stream = TcpStream::connect(addr).unwrap();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ =
        stream.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let before = read_http(&mut stream);
    assert!(before.contains("404 Not Found"), "before was {before}");

    std::fs::write(&config, "max_series = 1\nmetrics = true\n").unwrap();
    assert!(
        Command::new("kill")
            .args(["-HUP", &agent.id().to_string()])
            .status()
            .expect("kill -HUP must run")
            .success(),
        "kill -HUP failed"
    );
    let reload_deadline = Instant::now() + Duration::from_secs(5);
    let mut after = String::new();
    while Instant::now() < reload_deadline {
        if let Ok(mut stream) = TcpStream::connect(addr) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.write_all(
                b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            );
            after = read_http(&mut stream);
            if after.contains("200 OK") && dropped_samples(&after) > Some(0) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        Command::new("kill")
            .args(["-TERM", &agent.id().to_string()])
            .status()
            .expect("kill -TERM must run")
            .success(),
        "kill -TERM failed"
    );
    let _ = agent.output();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(after.contains("200 OK"), "after was {after}");
    assert!(
        dropped_samples(&after) > Some(0),
        "expected dropped samples > 0 under max_series=1, got:\n{after}"
    );
}

/// A running agent that ends with the test, also when the test panics.
struct Agent(Option<Child>);

impl Agent {
    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn output(&mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn sample_json() -> String {
    "{\"resourceMetrics\":[{\"scopeMetrics\":[{\"metrics\":[\
{\"name\":\"zvm.monitor.system.cpu.count\",\"gauge\":{\"dataPoints\":[{\"asDouble\":2.0}]}},
{\"name\":\"zvm.monitor.dispatch.latency\",\"histogram\":{\"dataPoints\":[{\"explicitBounds\":[0.005],\"attributes\":[{\"value\":{\"stringValue\":\"LINUX1\"}}]}]}}]}]}]}"
        .to_string()
}

fn wait_for(auths: &Mutex<Vec<String>>, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if auths.lock().unwrap().iter().any(|item| item == want) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("did not observe {want}: {:?}", auths.lock().unwrap());
}

fn collect_http(listener: TcpListener, auths: Arc<Mutex<Vec<String>>>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    let deadline = Instant::now() + Duration::from_secs(12);
    while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut socket, _)) => {
                let _ = socket.set_nonblocking(false);
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let text = read_http(&mut socket);
                if let Some(line) = text
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                {
                    let value = line.trim_start_matches("Authorization:").trim().to_string();
                    auths.lock().unwrap().push(value);
                }
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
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

/// The dropped-sample counter of a complete OpenMetrics reply.
fn dropped_samples(reply: &str) -> Option<u64> {
    if !reply.ends_with("# EOF\n") {
        return None;
    }
    reply
        .lines()
        .find_map(|line| line.strip_prefix("zvm_exporter_samples_dropped_total "))?
        .parse()
        .ok()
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

fn salt() -> u16 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u16)
        .unwrap_or(1)
}
