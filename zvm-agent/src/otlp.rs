// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! OTLP/HTTP JSON metrics. Cumulative sums and gauges, no trace or log payload.
//!
//! `http://` is plain TCP. `https://` uses the system TLS stack. A `ca_file`
//! adds those certificates to the trust set. Header values are either literals
//! or references to environment variables, resolved when the request is sent.
//! The token is not written into the config file and is not included in error text.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::histogram::{HistogramSeries, Temporality};
use crate::snapshot::{Kind, Point, Snapshot};

/// `http` posts OTLP JSON. `grpc` posts one unary MetricsService call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Http,
    Grpc,
}

impl Protocol {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "http" => Some(Self::Http),
            "grpc" => Some(Self::Grpc),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Grpc => "grpc",
        }
    }
}

/// One header. `env:NAME` and `bearer-env:NAME` are read from the environment
/// on each export. `bearer-file:PATH` is read from that file on each export
/// so a token rotated on disk is used by the next request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    source: HeaderSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HeaderSource {
    Literal(String),
    Env(String),
    BearerEnv(String),
    BearerFile(String),
}

impl Header {
    pub fn parse(name: &str, value: &str) -> Result<Self> {
        let name = name.trim();
        if !valid_header_name(name) {
            return Err(Error::new("OTLP header name is invalid"));
        }
        let value = value.trim();
        let source = if let Some(path) = value.strip_prefix("bearer-file:") {
            check_bearer_path(path)?;
            HeaderSource::BearerFile(path.to_string())
        } else if let Some(var) = value.strip_prefix("bearer-env:") {
            check_env_name(var)?;
            HeaderSource::BearerEnv(var.to_string())
        } else if let Some(var) = value.strip_prefix("env:") {
            check_env_name(var)?;
            HeaderSource::Env(var.to_string())
        } else if value_bytes_ok(value) {
            HeaderSource::Literal(value.to_string())
        } else {
            return Err(Error::new("OTLP header value is invalid"));
        };
        Ok(Self {
            name: name.to_string(),
            source,
        })
    }

    fn resolve(&self) -> Result<(String, String)> {
        let value = match &self.source {
            HeaderSource::Literal(value) => value.clone(),
            HeaderSource::Env(var) => env_value(var)?,
            HeaderSource::BearerEnv(var) => format!("Bearer {}", env_value(var)?),
            HeaderSource::BearerFile(path) => format!("Bearer {}", read_token_file(path)?),
        };
        if !value_bytes_ok(&value) {
            return Err(Error::new(format!(
                "OTLP header {} resolved to an invalid value",
                self.name
            )));
        }
        Ok((self.name.clone(), value))
    }

    /// Read a `bearer-file` token once. A missing or empty file fails the
    /// reload, and the previous settings stay in place.
    pub fn validate_source(&self) -> Result<()> {
        if let HeaderSource::BearerFile(path) = &self.source {
            let _token = read_token_file(path)?;
        }
        Ok(())
    }
}

fn valid_header_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !name.eq_ignore_ascii_case("host")
        && !name.eq_ignore_ascii_case("content-length")
        && !name.eq_ignore_ascii_case("content-type")
        && !name.eq_ignore_ascii_case("connection")
        && !name.eq_ignore_ascii_case("transfer-encoding")
}

fn check_bearer_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > 4096 || path.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(Error::new("OTLP bearer token path is invalid"));
    }
    Ok(())
}

fn read_token_file(path: &str) -> Result<String> {
    let file = std::fs::File::open(path)
        .map_err(|_| Error::new(format!("OTLP bearer token file could not be read: {path}")))?;
    let mut bytes = Vec::new();
    std::io::Read::take(file, 4097)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::new(format!("OTLP bearer token file could not be read: {path}")))?;
    if bytes.len() > 4096 {
        return Err(Error::new(format!(
            "OTLP bearer token file is invalid: {path}"
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::new(format!("OTLP bearer token file is invalid: {path}")))?;
    let token = text.trim().to_string();
    if !value_bytes_ok(&token) {
        return Err(Error::new(format!(
            "OTLP bearer token file is invalid: {path}"
        )));
    }
    Ok(token)
}

fn check_env_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(Error::new("OTLP header environment variable name is empty"));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        || name.len() > 128
    {
        return Err(Error::new(
            "OTLP header environment variable name is invalid",
        ));
    }
    Ok(())
}

fn value_bytes_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && !value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
}

fn env_value(name: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(Error::new(format!(
            "OTLP header requires {name} in the environment"
        ))),
    }
}

fn resolve_headers(headers: &[Header]) -> Result<Vec<(String, String)>> {
    let mut resolved: Vec<(String, String)> = Vec::with_capacity(headers.len());
    for header in headers {
        let (name, value) = header.resolve()?;
        if resolved
            .iter()
            .any(|(seen, _)| seen.eq_ignore_ascii_case(&name))
        {
            return Err(Error::new(format!("OTLP header {name} is repeated")));
        }
        resolved.push((name, value));
    }
    Ok(resolved)
}

/// Settings for one POST. Clone this before a request so a later reload cannot
/// change the headers or the timeout of a call that has already started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportTarget {
    pub endpoint: String,
    pub timeout: Duration,
    pub headers: Vec<Header>,
    pub ca_file: Option<String>,
    pub protocol: Protocol,
}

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
    post_export(
        &ExportTarget {
            endpoint: endpoint.to_string(),
            timeout,
            headers: Vec::new(),
            ca_file: None,
            protocol: Protocol::Http,
        },
        body,
    )
}

pub fn post_export(target: &ExportTarget, body: &str) -> Result<()> {
    let deadline = Instant::now() + target.timeout;
    if target.timeout.is_zero() {
        return Err(Error::new("OTLP export timed out"));
    }
    let headers = resolve_headers(&target.headers)?;
    let url = parse_http(&target.endpoint)?;
    if target.protocol == Protocol::Grpc {
        let message = crate::grpc::message_from_json(body.as_bytes());
        let authority = format!("{}:{}", url.host, url.port);
        let scheme = if url.https { "https" } else { "http" };
        let lowered: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect();
        let mut stream = connect_timeout(
            &url.host,
            url.port,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if url.https {
            let mut tls = tls_wrap(&url.host, stream, target.ca_file.as_deref())?;
            arm_timeout(tls.get_mut(), deadline)?;
            return crate::grpc::exchange(&mut tls, &authority, scheme, &lowered, &message);
        }
        arm_timeout(&stream, deadline)?;
        return crate::grpc::exchange(&mut stream, &authority, scheme, &lowered, &message);
    }
    let mut stream = connect_timeout(
        &url.host,
        url.port,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let request = request_bytes(&url, body, &headers);
    if url.https {
        let mut tls = tls_wrap(&url.host, stream, target.ca_file.as_deref())?;
        arm_timeout(tls.get_mut(), deadline)?;
        tls.write_all(&request).map_err(map_write_error(true))?;
        arm_timeout(tls.get_mut(), deadline)?;
        let response = read_response(&mut tls, deadline)?;
        return accept_response(&response);
    }
    arm_timeout(&stream, deadline)?;
    stream.write_all(&request).map_err(map_write_error(false))?;
    arm_timeout(&stream, deadline)?;
    let response = read_response(&mut stream, deadline)?;
    accept_response(&response)
}

fn arm_timeout(stream: &TcpStream, deadline: Instant) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Error::new("OTLP export timed out"));
    }
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|_| Error::new("cannot set read timeout"))?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|_| Error::new("cannot set write timeout"))?;
    Ok(())
}

pub fn validate_ca_bundle(path: &str) -> Result<()> {
    let pem = std::fs::read_to_string(path)
        .map_err(|_| Error::new(format!("cannot read CA bundle {path}")))?;
    if pem.len() > 1024 * 1024 {
        return Err(Error::new(format!("CA bundle {path} is too large")));
    }
    let certs = pem_certificates(&pem);
    if certs.is_empty() {
        return Err(Error::new(format!("CA bundle {path} is not valid PEM")));
    }
    for cert in certs {
        native_tls::Certificate::from_pem(cert.as_bytes())
            .map_err(|_| Error::new(format!("CA bundle {path} is not valid PEM")))?;
    }
    Ok(())
}

fn map_write_error(https: bool) -> impl Fn(std::io::Error) -> Error {
    move |err| {
        if err.kind() == ErrorKind::TimedOut || err.kind() == ErrorKind::WouldBlock {
            Error::new("OTLP export timed out")
        } else if https {
            Error::new("OTLP TLS handshake failed")
        } else {
            Error::new("cannot write OTLP request")
        }
    }
}

fn accept_response(response: &[u8]) -> Result<()> {
    let truncated = response.len() == RESPONSE_CAP as usize;
    let response = String::from_utf8_lossy(response);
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

fn request_bytes(url: &HttpUrl, body: &str, headers: &[(String, String)]) -> Vec<u8> {
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n",
        path = url.path,
        host = url.host,
        port = url.port,
        len = body.len(),
    );
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn tls_wrap(
    host: &str,
    tcp: TcpStream,
    ca_file: Option<&str>,
) -> Result<native_tls::TlsStream<TcpStream>> {
    let mut builder = native_tls::TlsConnector::builder();
    if let Some(path) = ca_file {
        let pem = std::fs::read_to_string(path)
            .map_err(|_| Error::new(format!("cannot read CA bundle {path}")))?;
        let mut added = 0_usize;
        for block in pem_certificates(&pem) {
            let cert = native_tls::Certificate::from_pem(block.as_bytes())
                .map_err(|_| Error::new(format!("CA bundle {path} is not valid PEM")))?;
            builder.add_root_certificate(cert);
            added += 1;
            if added > 64 {
                return Err(Error::new(format!(
                    "CA bundle {path} has too many certificates"
                )));
            }
        }
        if added == 0 {
            return Err(Error::new(format!("CA bundle {path} has no certificates")));
        }
    }
    let connector = builder
        .build()
        .map_err(|_| Error::new("OTLP TLS configuration is invalid"))?;
    connector
        .connect(host, tcp)
        .map_err(|_| Error::new("OTLP TLS handshake failed"))
}

fn pem_certificates(pem: &str) -> Vec<String> {
    let mut certs = Vec::new();
    let mut current = String::new();
    let mut inside = false;
    for line in pem.lines() {
        if line.contains("BEGIN CERTIFICATE") {
            inside = true;
            current = String::new();
            current.push_str(line);
            current.push('\n');
            continue;
        }
        if inside {
            current.push_str(line);
            current.push('\n');
            if line.contains("END CERTIFICATE") {
                certs.push(std::mem::take(&mut current));
                inside = false;
            }
        }
    }
    certs
}

fn read_response(stream: &mut dyn Read, deadline: Instant) -> Result<Vec<u8>> {
    let mut response = Vec::new();
    let mut buf = [0_u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::new("OTLP export timed out"));
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = (RESPONSE_CAP as usize).saturating_sub(response.len());
                if room == 0 {
                    break;
                }
                let take = n.min(room);
                response.extend_from_slice(&buf[..take]);
                if response.len() == RESPONSE_CAP as usize {
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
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

fn connect_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|_| Error::new(format!("cannot resolve {host}:{port}")))?;
    let deadline = Instant::now() + timeout;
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
    https: bool,
}

pub fn check_endpoint(endpoint: &str) -> Result<()> {
    let _ = parse_http(endpoint)?;
    Ok(())
}

fn parse_http(endpoint: &str) -> Result<HttpUrl> {
    let (https, rest) = if let Some(rest) = endpoint.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = endpoint.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(Error::new("OTLP endpoint must be http:// or https://"));
    };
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
        (authority.to_string(), if https { 443 } else { 4318 })
    };
    if host.is_empty() || host.contains('/') {
        return Err(Error::new("OTLP endpoint is missing a host"));
    }
    Ok(HttpUrl {
        host,
        port,
        path,
        https,
    })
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
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    use crate::histogram::{Histogram, Temporality};
    use crate::snapshot::{Kind, Point, Snapshot};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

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
    fn partial_success_reports_rejected_points_and_does_not_invent_zero() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 48\r\n\r\n{\"partialSuccess\":{\"rejectedDataPoints\":3}}";
        assert_eq!(rejected_data_points(body, false).unwrap(), 3);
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
        assert!(check_endpoint("https://127.0.0.1:4318/v1/metrics").is_ok());
        assert!(check_endpoint("http://user:pass@127.0.0.1:4318").is_err());
    }

    #[test]
    fn bearer_header_is_read_from_the_environment_at_export() {
        let _guard = ENV_LOCK.lock().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut got = Vec::new();
            let mut buf = [0_u8; 2048];
            loop {
                match socket.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
                if got.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            String::from_utf8_lossy(&got).into_owned()
        });
        std::env::set_var("ZVM_AGENT_OTLP_TOKEN", "unit-test-token");
        let header = Header::parse("Authorization", "bearer-env:ZVM_AGENT_OTLP_TOKEN").unwrap();
        post_export(
            &ExportTarget {
                endpoint: format!("http://127.0.0.1:{port}/v1/metrics"),
                timeout: Duration::from_secs(2),
                headers: vec![header],
                ca_file: None,
                protocol: Protocol::Http,
            },
            "{}",
        )
        .unwrap();
        std::env::remove_var("ZVM_AGENT_OTLP_TOKEN");
        let text = handle.join().unwrap();
        assert!(text.contains("Authorization: Bearer unit-test-token\r\n"));
        assert!(!text.contains("bearer-env:"));
    }

    #[test]
    fn a_missing_token_does_not_open_a_connection() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("ZVM_AGENT_OTLP_TOKEN");
        let err = post_export(
            &ExportTarget {
                endpoint: "http://127.0.0.1:1/v1/metrics".to_string(),
                timeout: Duration::from_secs(2),
                headers: vec![
                    Header::parse("Authorization", "bearer-env:ZVM_AGENT_OTLP_TOKEN").unwrap(),
                ],
                ca_file: None,
                protocol: Protocol::Http,
            },
            "{}",
        )
        .unwrap_err();
        assert!(err.to_string().contains("ZVM_AGENT_OTLP_TOKEN"));
        assert!(!err.to_string().contains("Bearer"));
    }

    #[test]
    fn https_uses_the_configured_ca_bundle() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "zvm-agent-ca-{}-{}",
            std::process::id(),
            port_salt()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        let pfx = dir.join("identity.p12");
        let status = std::process::Command::new("openssl")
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
            .unwrap();
        assert!(status.success());
        let status = std::process::Command::new("openssl")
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
            .unwrap();
        assert!(status.success());
        let identity =
            native_tls::Identity::from_pkcs12(&std::fs::read(&pfx).unwrap(), "changeit").unwrap();
        let acceptor = native_tls::TlsAcceptor::new(identity).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for _ in 0..2 {
                let Ok((tcp, _)) = listener.accept() else {
                    break;
                };
                tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                tcp.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                let Ok(mut stream) = acceptor.accept(tcp) else {
                    let _ = tx.send(String::new());
                    continue;
                };
                let mut got = Vec::new();
                let mut buf = [0_u8; 2048];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                    if got.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.shutdown();
                let _ = tx.send(String::from_utf8_lossy(&got).into_owned());
            }
        });

        std::env::set_var("ZVM_AGENT_OTLP_TOKEN", "unit-test-token");
        post_export(
            &ExportTarget {
                endpoint: format!("https://localhost:{port}/v1/metrics"),
                timeout: Duration::from_secs(3),
                headers: vec![
                    Header::parse("Authorization", "bearer-env:ZVM_AGENT_OTLP_TOKEN").unwrap(),
                ],
                ca_file: Some(cert.to_string_lossy().into_owned()),
                protocol: Protocol::Http,
            },
            "{}",
        )
        .unwrap();
        std::env::remove_var("ZVM_AGENT_OTLP_TOKEN");
        let text = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(text.contains("Authorization: Bearer unit-test-token"));
        let wrong = post_export(
            &ExportTarget {
                endpoint: format!("https://localhost:{port}/v1/metrics"),
                timeout: Duration::from_secs(3),
                headers: Vec::new(),
                ca_file: None,
                protocol: Protocol::Http,
            },
            "{}",
        );
        assert!(wrong.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn port_salt() -> u16 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as u16)
            .unwrap_or(1)
    }
}
