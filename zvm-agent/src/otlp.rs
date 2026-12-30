// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! OTLP/HTTP JSON metrics. Cumulative sums and gauges, no trace or log payload.
//! HTTPS is left to a local collector. This client speaks plain HTTP so the
//! process has no TLS stack and no token handling.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::histogram::{HistogramSeries, Temporality};
use crate::snapshot::{Kind, Point, Snapshot};

pub fn metrics_json(snapshot: &Snapshot, now_ns: u64, temporality: Temporality) -> String {
    let mut metrics = String::new();
    let mut index = 0;
    while index < snapshot.points.len() {
        let name = snapshot.points[index].name;
        let end = snapshot.points[index..]
            .iter()
            .position(|point| point.name != name)
            .map(|offset| index + offset)
            .unwrap_or(snapshot.points.len());
        if !metrics.is_empty() {
            metrics.push(',');
        }
        metrics.push_str(&metric_json(
            &snapshot.points[index..end],
            now_ns,
            temporality,
        ));
        index = end;
    }
    for series in &snapshot.histograms {
        if !metrics.is_empty() {
            metrics.push(',');
        }
        metrics.push_str(&histogram_json(series, now_ns));
    }
    format!(
        "{{\"resourceMetrics\":[{{\"resource\":{{\"attributes\":[{attrs}]}},\"scopeMetrics\":[{{\"scope\":{{\"name\":\"zvm-agent\",\"version\":\"{version}\"}},\"metrics\":[{metrics}]}}]}}]}}",
        attrs = attributes_json(&snapshot.resource),
        version = env!("CARGO_PKG_VERSION"),
        metrics = metrics,
    )
}

pub fn post_metrics(endpoint: &str, body: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    if timeout.is_zero() {
        return Err(Error::new("OTLP export timed out"));
    }
    let url = parse_http(endpoint)?;
    let raw = connect_timeout(
        &url.host,
        url.port,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let mut stream = DeadlineStream::new(raw, deadline);
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        path = url.path,
        host = url.host,
        port = url.port,
        len = body.len(),
        body = body,
    );
    stream.write_all(request.as_bytes()).map_err(|err| {
        if err.kind() == ErrorKind::TimedOut || err.kind() == ErrorKind::WouldBlock {
            Error::new("OTLP export timed out")
        } else {
            Error::new("cannot write OTLP request")
        }
    })?;
    let response = read_response(&mut stream)?;
    let truncated = is_truncated(&response);
    let response = String::from_utf8_lossy(&response);
    let status = response.split_whitespace().nth(1).unwrap_or("0");
    if !status.starts_with('2') {
        let message = format!("OTLP export returned HTTP {status}");
        if status == "429" || status.starts_with('5') || status == "0" {
            return Err(Error::new(message));
        }
        return Err(Error::terminal(message));
    }
    let rejected = rejected_data_points(&response, truncated)?;
    if rejected > 0 {
        return Err(Error::partial(rejected));
    }
    Ok(())
}

pub(crate) struct DeadlineStream {
    inner: TcpStream,
    deadline: Instant,
}

impl DeadlineStream {
    pub(crate) fn new(inner: TcpStream, deadline: Instant) -> Self {
        Self { inner, deadline }
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "OTLP export timed out",
            ));
        }
        Ok(remaining)
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.remaining()?;
        self.inner.set_read_timeout(Some(remaining))?;
        self.inner.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = self.remaining()?;
        self.inner.set_write_timeout(Some(remaining))?;
        let chunk = buf.len().min(WRITE_CHUNK);
        self.inner.write(&buf[..chunk])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let remaining = self.remaining()?;
        self.inner.set_write_timeout(Some(remaining))?;
        self.inner.flush()
    }
}

const WRITE_CHUNK: usize = 16 * 1024;

fn read_response(stream: &mut dyn Read) -> Result<Vec<u8>> {
    let mut response = Vec::new();
    let mut buf = [0_u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = (RESPONSE_CAP as usize).saturating_sub(response.len());
                if room == 0 {
                    break;
                }
                let take = n.min(room);
                response.extend_from_slice(&buf[..take]);
                if response.len() == RESPONSE_CAP as usize || response_complete(&response) {
                    break;
                }
            }
            Err(err)
                if err.kind() == ErrorKind::TimedOut || err.kind() == ErrorKind::WouldBlock =>
            {
                return Err(Error::new("OTLP export timed out"));
            }
            Err(_) => return Err(Error::new("cannot read OTLP response")),
        }
    }
    Ok(response)
}

const RESPONSE_CAP: u64 = 8192;

/// Whether the read stopped at the cap before the end of the response.
fn is_truncated(response: &[u8]) -> bool {
    response.len() == RESPONSE_CAP as usize && !response_complete(response)
}

/// Whether the whole response has arrived, by its own framing. A collector
/// that answers and then resets the connection has still answered.
fn response_complete(response: &[u8]) -> bool {
    let Some(split) = response.windows(4).position(|part| part == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    let body = &response[split + 4..];
    let field = |name: &str| {
        head.lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim().to_string())
    };
    if let Some(coding) = field("transfer-encoding") {
        return coding.ends_with("chunked") && chunks_complete(body);
    }
    match field("content-length").map(|value| value.parse::<usize>()) {
        Some(Ok(length)) => body.len() >= length,
        _ => false,
    }
}

fn chunks_complete(mut body: &[u8]) -> bool {
    loop {
        let Some(end) = body.windows(2).position(|part| part == b"\r\n") else {
            return false;
        };
        let line = String::from_utf8_lossy(&body[..end]);
        let digits = line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(digits, 16) else {
            return false;
        };
        if size == 0 {
            return true;
        }
        let Some(rest) = size.checked_add(end + 4).and_then(|used| body.get(used..)) else {
            return false;
        };
        body = rest;
    }
}

type Addresses = Option<Vec<SocketAddr>>;

/// A lookup that outlived the export that started it, with its `host:port`.
type Stalled = Mutex<Option<(String, Receiver<Addresses>)>>;

static STALLED_LOOKUP: Stalled = Mutex::new(None);

/// Runs a name lookup for at most `timeout`. The system call has no deadline
/// of its own, so a stalled lookup stays on its thread. The next export for
/// the same target waits for that one instead of starting another.
fn resolve_within<F>(stalled: &Stalled, target: &str, timeout: Duration, lookup: F) -> Addresses
where
    F: FnOnce() -> Addresses + Send + 'static,
{
    let left = stalled.lock().ok()?.take_if(|(name, _)| name == target);
    let receiver = match left {
        Some((_, receiver)) => receiver,
        None => {
            let (sender, receiver) = mpsc::channel();
            thread::Builder::new()
                .name("otlp-resolve".to_string())
                .spawn(move || {
                    let _ = sender.send(lookup());
                })
                .ok()?;
            receiver
        }
    };
    match receiver.recv_timeout(timeout) {
        Ok(found) => found,
        Err(RecvTimeoutError::Timeout) => {
            *stalled.lock().ok()? = Some((target.to_string(), receiver));
            None
        }
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

fn connect_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let deadline = Instant::now() + timeout;
    let addrs = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            let name = host.to_string();
            let target = format!("{host}:{port}");
            resolve_within(&STALLED_LOOKUP, &target, timeout, move || {
                Some((name.as_str(), port).to_socket_addrs().ok()?.collect())
            })
            .ok_or_else(|| Error::new(format!("cannot resolve {host}:{port}")))?
        }
    };
    let mut saw_address = false;
    for addr in addrs {
        saw_address = true;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&addr, remaining) {
            return Ok(stream);
        }
    }
    if !saw_address {
        return Err(Error::new(format!("cannot resolve {host}:{port}")));
    }
    Err(Error::new(format!("cannot connect to {host}:{port}")))
}

fn rejected_data_points(response: &str, truncated: bool) -> Result<u64> {
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("");
    match rejected_count(body) {
        Some(count) => Ok(count),
        None if truncated => Err(Error::terminal(
            "OTLP response was truncated before rejectedDataPoints could be read",
        )),
        None => Ok(0),
    }
}

fn rejected_count(body: &str) -> Option<u64> {
    const KEY: &str = "\"rejectedDataPoints\"";
    let rest = body.split_once(KEY)?.1.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    // OTLP/JSON writes a 64-bit integer as a string; a bare number is also valid.
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    let digits = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() || digits.len() == rest.len() {
        return None;
    }
    digits.parse().ok()
}

struct HttpUrl {
    host: String,
    port: u16,
    path: String,
}

pub fn check_endpoint(endpoint: &str) -> Result<()> {
    let _ = parse_http(endpoint)?;
    Ok(())
}

fn parse_http(endpoint: &str) -> Result<HttpUrl> {
    let rest = endpoint
        .strip_prefix("http://")
        .ok_or_else(|| Error::new("OTLP endpoint must be http://host:port"))?;
    if rest.contains('@') {
        return Err(Error::new("OTLP endpoint must not include user info"));
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = if path.is_empty() {
        "/v1/metrics".to_string()
    } else {
        format!("/{path}")
    };
    let (host, port) = if let Some((host, port)) = authority.rsplit_once(':') {
        let port: u16 = port
            .parse()
            .map_err(|_| Error::new("OTLP port is not a number"))?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), 4318)
    };
    if host.is_empty() || host.contains('/') {
        return Err(Error::new("OTLP endpoint is missing a host"));
    }
    Ok(HttpUrl { host, port, path })
}

fn metric_json(points: &[Point], now_ns: u64, temporality: Temporality) -> String {
    let first = &points[0];
    let data_points: Vec<String> = points
        .iter()
        .map(|point| data_point(point, now_ns))
        .collect();
    let body = match first.kind {
        Kind::Counter => format!(
            "\"sum\":{{\"aggregationTemporality\":{},\"isMonotonic\":true,\"dataPoints\":[{}]}}",
            temporality.code(),
            data_points.join(",")
        ),
        Kind::Gauge => format!("\"gauge\":{{\"dataPoints\":[{}]}}", data_points.join(",")),
    };
    format!(
        "{{\"name\":\"{}\",\"description\":\"{}\",\"unit\":\"{}\",{}}}",
        escape(first.name),
        escape(first.description),
        escape(first.unit),
        body
    )
}

fn data_point(point: &Point, now_ns: u64) -> String {
    let start = if point.kind == Kind::Counter {
        format!(",\"startTimeUnixNano\":\"{}\"", point.start_unix_nano)
    } else {
        String::new()
    };
    format!(
        "{{\"attributes\":[{}],\"timeUnixNano\":\"{now}\",\"asDouble\":{value}{start}}}",
        attributes_json(&point.attributes),
        now = now_ns,
        value = format_double(point.value),
        start = start,
    )
}

fn histogram_json(series: &HistogramSeries, now_ns: u64) -> String {
    let counts = series
        .bucket_counts
        .iter()
        .map(|count| format!("\"{count}\""))
        .collect::<Vec<_>>()
        .join(",");
    let bounds = series
        .bounds
        .iter()
        .map(|bound| format_double(*bound))
        .collect::<Vec<_>>()
        .join(",");
    let mut extra = String::new();
    if let Some(min) = series.min {
        extra.push_str(&format!(",\"min\":{}", format_double(min)));
    }
    if let Some(max) = series.max {
        extra.push_str(&format!(",\"max\":{}", format_double(max)));
    }
    format!(
        "{{\"name\":\"{name}\",\"description\":\"{description}\",\"unit\":\"{unit}\",\"histogram\":{{\"aggregationTemporality\":{temporality},\"dataPoints\":[{{\"attributes\":[],\"startTimeUnixNano\":\"{start}\",\"timeUnixNano\":\"{now}\",\"count\":\"{count}\",\"sum\":{sum},\"bucketCounts\":[{counts}],\"explicitBounds\":[{bounds}]{extra}}}]}}}}",
        name = escape(series.name),
        description = escape(series.description),
        unit = escape(series.unit),
        temporality = series.temporality.code(),
        start = series.start_unix_nano,
        now = now_ns,
        count = series.count,
        sum = format_double(series.sum),
    )
}

fn attributes_json(attributes: &[(String, String)]) -> String {
    attributes
        .iter()
        .map(|(key, value)| {
            format!(
                "{{\"key\":\"{}\",\"value\":{{\"stringValue\":\"{}\"}}}}",
                escape(key),
                escape(value)
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

fn format_double(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{LINUX_CPU_TIME, MONITOR_GUEST_CPU_TIME};
    use crate::histogram::{Histogram, Temporality};
    use crate::snapshot::{Kind, Point, Snapshot};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn a_stalled_name_lookup_ends_at_the_deadline() {
        let (release, stalled) = mpsc::channel::<()>();
        let began = Instant::now();
        let slot = Stalled::default();
        let address: SocketAddr = "127.0.0.1:4318".parse().unwrap();
        let found = resolve_within(&slot, "a:1", Duration::from_millis(50), move || {
            let _ = stalled.recv();
            Some(vec![address])
        });
        assert!(found.is_none());
        assert!(began.elapsed() < Duration::from_secs(2));
        // The next export takes over the same lookup and starts no other one.
        let again = || -> Addresses { panic!("a second lookup was started") };
        assert!(resolve_within(&slot, "a:1", Duration::from_millis(50), again).is_none());
        drop(release);
        let found = resolve_within(&slot, "a:1", Duration::from_secs(5), again);
        assert_eq!(found, Some(vec![address]));
        // It has answered, so the export after that looks the name up again.
        let fresh = resolve_within(&slot, "a:1", Duration::from_secs(5), || Some(Vec::new()));
        assert_eq!(fresh, Some(Vec::new()));
    }

    #[test]
    fn a_complete_response_that_fills_the_buffer_is_not_truncated() {
        let head = "HTTP/1.1 200 OK\r\nContent-Length: ";
        let length = RESPONSE_CAP as usize - head.len() - "8000\r\n\r\n".len();
        let full = format!("{head}{length}\r\n\r\n{}", " ".repeat(length));
        assert_eq!(full.len(), RESPONSE_CAP as usize);
        assert!(!is_truncated(full.as_bytes()));
        let longer = full.replace(&length.to_string(), "9000");
        assert_eq!(longer.len(), RESPONSE_CAP as usize);
        assert!(is_truncated(longer.as_bytes()));
    }

    #[test]
    fn json_names_both_cpu_seconds_and_the_lpar() {
        let snapshot = Snapshot {
            resource: vec![("zvm.lpar.name".to_string(), "ZVMLPAR1".to_string())],
            histograms: Vec::new(),
            dispatch_seconds: Vec::new(),
            points: vec![
                Point {
                    name: LINUX_CPU_TIME,
                    description: "proc",
                    unit: "s",
                    kind: Kind::Counter,
                    attributes: vec![("cpu.state".to_string(), "steal".to_string())],
                    value: 0.25,
                    start_unix_nano: 1_700_000_000_000_000_000,
                },
                Point {
                    name: MONITOR_GUEST_CPU_TIME,
                    description: "fixture",
                    unit: "s",
                    kind: Kind::Counter,
                    attributes: vec![("zvm.guest.id".to_string(), "LINUX1".to_string())],
                    value: 2.0,
                    start_unix_nano: 20,
                },
            ],
        };
        let json = metrics_json(&snapshot, 30, Temporality::Cumulative);
        assert!(json.contains("\"name\":\"zvm.linux.cpu.time\""));
        assert!(json.contains("\"startTimeUnixNano\":\"1700000000000000000\""));
        assert!(json.contains("\"name\":\"zvm.monitor.guest.cpu.time\""));
        assert!(json.contains("\"startTimeUnixNano\":\"20\""));
        assert!(json.contains("ZVMLPAR1"));
        assert!(json.contains("\"aggregationTemporality\":2"));
        assert!(!json.contains("zvm.guest.cpu.time"));
    }

    #[test]
    fn post_reaches_a_local_collector() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 1024];
            let n = socket.read(&mut buf).unwrap();
            let text = String::from_utf8_lossy(&buf[..n]);
            assert!(text.contains("POST /v1/metrics"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        post_metrics(
            &format!("http://127.0.0.1:{port}"),
            "{}",
            Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn a_response_is_complete_by_its_own_framing() {
        let sized = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd";
        assert!(response_complete(sized));
        assert!(!response_complete(&sized[..sized.len() - 1]));
        assert!(!response_complete(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n"
        ));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        assert!(response_complete(chunked));
        assert!(!response_complete(&chunked[..chunked.len() - 6]));
        let huge = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n";
        assert!(!response_complete(huge));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\n\r\nabc"));
    }

    #[test]
    fn partial_success_reports_rejected_points_and_does_not_invent_zero() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 48\r\n\r\n{\"partialSuccess\":{\"rejectedDataPoints\":3}}";
        assert_eq!(rejected_data_points(body, false).unwrap(), 3);
        let quoted = "HTTP/1.1 200 OK\r\n\r\n{\"partialSuccess\":{\"rejectedDataPoints\":\"12\"}}";
        assert_eq!(rejected_data_points(quoted, false).unwrap(), 12);
        let cut = "HTTP/1.1 200 OK\r\n\r\n{\"partialSuccess\":{\"rejectedDataPoints\":\"12";
        assert!(rejected_data_points(cut, true).is_err());
        let zero = "HTTP/1.1 200 OK\r\n\r\n{\"partialSuccess\":{\"rejectedDataPoints\":0}}";
        assert_eq!(rejected_data_points(zero, false).unwrap(), 0);
        let empty = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(rejected_data_points(empty, false).unwrap(), 0);
        assert!(rejected_data_points(empty, true).is_err());
    }

    #[test]
    fn histograms_use_explicit_buckets_and_the_selected_temporality() {
        let mut histogram = Histogram::dispatch();
        histogram.observe(0.25, 10);
        let series = histogram.view(Temporality::Cumulative, 30);
        let snapshot = Snapshot {
            resource: Vec::new(),
            points: vec![Point {
                name: MONITOR_GUEST_CPU_TIME,
                description: "fixture",
                unit: "s",
                kind: Kind::Counter,
                attributes: Vec::new(),
                value: 1.0,
                start_unix_nano: 10,
            }],
            histograms: vec![series],
            dispatch_seconds: Vec::new(),
        };
        let cumulative = metrics_json(&snapshot, 30, Temporality::Cumulative);
        assert!(cumulative.contains("\"aggregationTemporality\":2"));
        assert!(cumulative.contains("\"name\":\"zvm.monitor.dispatch.latency\""));
        assert!(cumulative.contains("\"count\":\"1\""));
        assert!(cumulative.contains("\"sum\":0.25"));
        assert!(cumulative.contains("\"explicitBounds\":["));
        assert!(cumulative.contains("0.25"));
        let counts = cumulative
            .split("\"bucketCounts\":[")
            .nth(1)
            .unwrap()
            .split(']')
            .next()
            .unwrap();
        let buckets: Vec<&str> = counts.split(',').collect();
        assert_eq!(buckets.len(), 14);
        assert_eq!(buckets[8], "\"1\"");

        let delta = metrics_json(&snapshot, 30, Temporality::Delta);
        assert!(delta.contains("\"sum\":{\"aggregationTemporality\":1"));
        assert!(delta.contains("\"histogram\":{\"aggregationTemporality\":2"));
        assert!(check_endpoint("http://127.0.0.1:4318/v1/metrics").is_ok());
        assert!(check_endpoint("http://user:pass@127.0.0.1:4318").is_err());
    }
}
