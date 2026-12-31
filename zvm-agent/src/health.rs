// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Small HTTP listener for `/healthz` and the process metrics.
//!
//! The listener is optional. It does not scrape and it does not export.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

#[derive(Debug, Default)]
pub struct Stats {
    scrape_ns: AtomicU64,
    exported: AtomicU64,
    dropped: AtomicU64,
    depth: AtomicU64,
    serve_metrics: AtomicBool,
}

impl Stats {
    pub fn set_serve_metrics(&self, enabled: bool) {
        self.serve_metrics.store(enabled, Ordering::Relaxed);
    }

    pub fn serve_metrics(&self) -> bool {
        self.serve_metrics.load(Ordering::Relaxed)
    }

    pub fn set_scrape_ns(&self, nanos: u64) {
        self.scrape_ns.store(nanos, Ordering::Relaxed);
    }

    pub fn add_exported(&self, samples: u64) {
        self.exported.fetch_add(samples, Ordering::Relaxed);
    }

    pub fn add_dropped(&self, samples: u64) {
        self.dropped.fetch_add(samples, Ordering::Relaxed);
    }

    pub fn set_depth(&self, depth: u64) {
        self.depth.store(depth, Ordering::Relaxed);
    }

    pub fn scrape_seconds(&self) -> f64 {
        self.scrape_ns.load(Ordering::Relaxed) as f64 / 1_000_000_000.0
    }

    pub fn exported(&self) -> u64 {
        self.exported.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn depth(&self) -> u64 {
        self.depth.load(Ordering::Relaxed)
    }
}

const OPENMETRICS: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

pub fn render_metrics(stats: &Stats) -> String {
    format!(
        "\
# HELP zvm_exporter_scrape_duration_seconds Seconds spent collecting the latest guest sample.\n\
# TYPE zvm_exporter_scrape_duration_seconds gauge\n\
zvm_exporter_scrape_duration_seconds {duration:.6}\n\
# HELP zvm_exporter_samples_exported Samples the OTLP collector accepted.\n\
# TYPE zvm_exporter_samples_exported counter\n\
zvm_exporter_samples_exported_total {exported}\n\
# HELP zvm_exporter_samples_dropped Samples dropped because the queue was full, the series cap was reached, or shutdown ran out of time.\n\
# TYPE zvm_exporter_samples_dropped counter\n\
zvm_exporter_samples_dropped_total {dropped}\n\
# HELP zvm_exporter_buffer_depth Queued OTLP batches waiting for the collector.\n\
# TYPE zvm_exporter_buffer_depth gauge\n\
zvm_exporter_buffer_depth {depth}\n\
# EOF\n",
        duration = stats.scrape_seconds(),
        exported = stats.exported(),
        dropped = stats.dropped(),
        depth = stats.depth(),
    )
}

pub struct HealthServer {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub addr: SocketAddr,
}

impl HealthServer {
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HealthServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn spawn(addr: &str, stats: Arc<Stats>, metrics: bool) -> Result<HealthServer> {
    if addr.contains('@') || addr.contains("://") {
        return Err(Error::new("health address must be host:port"));
    }
    let listener =
        TcpListener::bind(addr).map_err(|_| Error::new(format!("cannot listen on {addr}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|_| Error::new("cannot set the health listener nonblocking"))?;
    let bound = listener
        .local_addr()
        .map_err(|_| Error::new("cannot read the health listen address"))?;
    stats.set_serve_metrics(metrics);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("health".to_string())
        .spawn(move || serve_loop(listener, stats, flag))
        .map_err(|_| Error::new("cannot start the health server"))?;
    Ok(HealthServer {
        stop,
        thread: Some(thread),
        addr: bound,
    })
}

fn serve_loop(listener: TcpListener, stats: Arc<Stats>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle(stream, &stats, stats.serve_metrics()),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

fn handle(mut stream: TcpStream, stats: &Stats, metrics: bool) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let Some(text) = read_request_line(&mut stream) else {
        return;
    };
    let path = text
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    match path {
        "/healthz" => respond(&mut stream, "200 OK", "text/plain; charset=utf-8", "ok\n"),
        "/metrics" if metrics => {
            respond(&mut stream, "200 OK", OPENMETRICS, &render_metrics(stats))
        }
        _ => respond(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found\n",
        ),
    }
}

fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 256];
    while buf.len() < 1024 && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                let room = 1024 - buf.len();
                buf.extend_from_slice(&tmp[..n.min(room)]);
                if buf.windows(2).any(|window| window == b"\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if !buf.windows(2).any(|window| window == b"\r\n") {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        len = body.len(),
    );
    let _ = stream.write_all(response.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn http_get(addr: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut body = String::new();
        stream.read_to_string(&mut body).unwrap();
        body
    }

    #[test]
    fn healthz_and_metrics_follow_the_stats() {
        let stats = Arc::new(Stats::default());
        stats.set_scrape_ns(250_000_000);
        stats.add_exported(3);
        stats.add_dropped(1);
        stats.set_depth(2);
        let server = spawn("127.0.0.1:0", Arc::clone(&stats), true).unwrap();
        let health = http_get(server.addr, "/healthz");
        assert!(health.contains("200 OK"));
        assert!(health.ends_with("ok\n"));
        let metrics = http_get(server.addr, "/metrics");
        assert!(metrics.contains("application/openmetrics-text"));
        assert!(metrics.contains("zvm_exporter_scrape_duration_seconds 0.250000"));
        assert!(metrics.contains("# HELP zvm_exporter_samples_exported "));
        assert!(metrics.contains("# TYPE zvm_exporter_samples_exported counter\n"));
        assert!(metrics.contains("zvm_exporter_samples_exported_total 3\n"));
        assert!(metrics.contains("# HELP zvm_exporter_samples_dropped "));
        assert!(metrics.contains("# TYPE zvm_exporter_samples_dropped counter\n"));
        assert!(metrics.contains("zvm_exporter_samples_dropped_total 1\n"));
        assert!(metrics.contains("zvm_exporter_buffer_depth 2\n"));
        assert!(metrics.contains("# EOF\n"));
        let missing = http_get(server.addr, "/other");
        assert!(missing.contains("404"));
        drop(server);
        let hidden = spawn("127.0.0.1:0", Arc::clone(&stats), false).unwrap();
        let closed = http_get(hidden.addr, "/metrics");
        assert!(closed.contains("404"));
        assert!(http_get(hidden.addr, "/healthz").contains("200 OK"));
    }
}
