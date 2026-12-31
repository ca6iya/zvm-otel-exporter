// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! OTLP/HTTP JSON metrics. Cumulative sums and gauges, no trace or log payload.
//!
//! `http://` is plain TCP. `https://` uses the system TLS stack. A `ca_file`
//! adds those certificates to the trust set. Header values are either literals
//! or references to environment variables, resolved when the request is sent.
//! The token is not written into the config file and is not included in error text.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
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

/// Check that every header value can be read now: the variables are set and
/// the token files are readable. Error text names the source, not the value.
pub fn check_headers(headers: &[Header]) -> Result<()> {
    resolve_headers(headers).map(|_| ())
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
    // Opening a FIFO blocks until a writer appears, past any deadline.
    if !std::path::Path::new(path).is_file() {
        return Err(Error::new(format!(
            "OTLP bearer token file could not be read: {path} is not a regular file"
        )));
    }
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
    if !value_bytes_ok(&token) || !value_bytes_ok(&format!("Bearer {token}")) {
        return Err(Error::new(format!(
            "OTLP bearer token file {path} is invalid"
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
    !value.trim().is_empty()
        && value.len() <= 4096
        && !value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
}

fn env_value(name: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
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
    pub ca: Option<CaBundle>,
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
            ca: None,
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
    check_route(&target.endpoint, target.protocol)?;
    let headers = resolve_headers(&target.headers)?;
    let url = parse_http(&target.endpoint)?;
    if target.protocol == Protocol::Grpc {
        let message = crate::grpc::message_from_json(body.as_bytes());
        let authority = if url.host.contains(':') {
            format!("[{}]:{}", url.host, url.port)
        } else {
            format!("{}:{}", url.host, url.port)
        };
        let scheme = if url.https { "https" } else { "http" };
        let lowered: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect();
        let raw = connect_timeout(
            &url.host,
            url.port,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        let mut stream = DeadlineStream::new(raw, deadline);
        if url.https {
            let mut tls = tls_wrap_alpn(&url.host, stream, target.ca.as_ref(), &["h2"])?;
            return crate::grpc::exchange_until(
                &mut tls, &authority, scheme, &lowered, &message, deadline,
            );
        }
        return crate::grpc::exchange_until(
            &mut stream,
            &authority,
            scheme,
            &lowered,
            &message,
            deadline,
        );
    }
    let raw = connect_timeout(
        &url.host,
        url.port,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let mut stream = DeadlineStream::new(raw, deadline);
    let request = request_bytes(&url, body, &headers);
    if url.https {
        let mut tls = tls_wrap(&url.host, stream, target.ca.as_ref())?;
        tls.write_all(&request).map_err(map_write_error(true))?;
        let response = read_response(&mut tls)?;
        return accept_response(&response);
    }
    stream.write_all(&request).map_err(map_write_error(false))?;
    let response = read_response(&mut stream)?;
    accept_response(&response)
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

const CA_CAP: u64 = 1024 * 1024;
const CA_MAX_CERTS: usize = 64;

/// The certificates of a CA file, read and checked once. Exports use this
/// copy, so replacing the file has no effect until a reload accepts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaBundle {
    pub path: String,
    certs: Arc<Vec<String>>,
}

impl CaBundle {
    pub fn load(path: &str) -> Result<Self> {
        let unreadable = || Error::new(format!("cannot read CA bundle {path}"));
        // Opening a FIFO would block, so only a regular file is opened.
        if !std::path::Path::new(path).is_file() {
            return Err(Error::new(format!("CA bundle not found: {path}")));
        }
        let file = std::fs::File::open(path).map_err(|_| unreadable())?;
        let mut pem = Vec::new();
        file.take(CA_CAP + 1)
            .read_to_end(&mut pem)
            .map_err(|_| unreadable())?;
        if pem.len() as u64 > CA_CAP {
            return Err(Error::new(format!("CA bundle {path} is too large")));
        }
        let certs = pem_certificates(&String::from_utf8_lossy(&pem));
        if certs.len() > CA_MAX_CERTS {
            return Err(Error::new(format!(
                "CA bundle {path} has too many certificates"
            )));
        }
        let bundle = Self {
            path: path.to_string(),
            certs: Arc::new(certs),
        };
        if bundle.certs.is_empty() || bundle.certificates().is_err() {
            return Err(Error::new(format!("CA bundle {path} is not valid PEM")));
        }
        Ok(bundle)
    }

    fn certificates(&self) -> Result<Vec<native_tls::Certificate>> {
        self.certs
            .iter()
            .map(|cert| {
                native_tls::Certificate::from_pem(cert.as_bytes())
                    .map_err(|_| Error::new("CA bundle is not valid PEM"))
            })
            .collect()
    }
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
    let truncated = is_truncated(response);
    let cut_off = !truncated && framed_end(response) == Some(false);
    let response = without_chunks(response);
    let response = String::from_utf8_lossy(&response);
    let status = response.split_whitespace().nth(1).unwrap_or("0");
    let code = if status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit()) {
        status.parse::<u16>().unwrap_or(0)
    } else {
        0
    };
    if !(200..300).contains(&code) {
        let message = format!("OTLP export returned HTTP {status}");
        if code == 429 || (500..600).contains(&code) || code == 0 {
            return Err(Error::new(message));
        }
        return Err(Error::terminal(message));
    }
    let rejected = rejected_data_points(&response, truncated)?;
    if rejected > 0 {
        return Err(Error::partial(rejected));
    }
    if cut_off {
        // The missing part may hold a rejected count.
        return Err(Error::new("OTLP response ended early"));
    }
    Ok(())
}

fn request_bytes(url: &HttpUrl, body: &str, headers: &[(String, String)]) -> Vec<u8> {
    let host_header = if url.host.contains(':') {
        format!("[{}]:{}", url.host, url.port)
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n",
        path = url.path,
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

fn tls_wrap<S: Read + Write>(
    host: &str,
    stream: S,
    ca: Option<&CaBundle>,
) -> Result<native_tls::TlsStream<S>> {
    tls_wrap_alpn(host, stream, ca, &[])
}

fn tls_wrap_alpn<S: Read + Write>(
    host: &str,
    stream: S,
    ca: Option<&CaBundle>,
    alpns: &[&str],
) -> Result<native_tls::TlsStream<S>> {
    let mut builder = native_tls::TlsConnector::builder();
    if !alpns.is_empty() {
        builder.request_alpns(alpns);
    }
    if let Some(ca) = ca {
        for cert in ca.certificates()? {
            builder.add_root_certificate(cert);
        }
    }
    let connector = builder
        .build()
        .map_err(|_| Error::new("OTLP TLS configuration is invalid"))?;
    connector
        .connect(host, stream)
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

/// Whether the read stopped at the cap before the end of the response.
fn is_truncated(response: &[u8]) -> bool {
    response.len() == RESPONSE_CAP as usize && !response_complete(response)
}

/// Whether the whole response has arrived, by its own framing. A collector
/// that answers and then resets the connection has still answered.
fn response_complete(response: &[u8]) -> bool {
    framed_end(response) == Some(true)
}

/// Whether the body reaches the end its headers declare, or `None` when they
/// declare none and the body lasts until the connection closes.
fn framed_end(response: &[u8]) -> Option<bool> {
    let split = response.windows(4).position(|part| part == b"\r\n\r\n")?;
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
        return coding.ends_with("chunked").then(|| join_chunks(body).1);
    }
    let length = field("content-length")?.parse::<usize>().ok()?;
    Some(body.len() >= length)
}

/// The response with a chunked body joined, so a split number reads as one.
fn without_chunks(response: &[u8]) -> Vec<u8> {
    let Some(split) = response.windows(4).position(|part| part == b"\r\n\r\n") else {
        return response.to_vec();
    };
    let (head, body) = response.split_at(split + 4);
    let chunked = String::from_utf8_lossy(head).lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.trim_end().ends_with("chunked")
    });
    if !chunked {
        return response.to_vec();
    }
    [head, &join_chunks(body).0].concat()
}

/// The data of the chunks that arrived, and whether the last one did.
fn join_chunks(mut body: &[u8]) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    loop {
        let Some(end) = body.windows(2).position(|part| part == b"\r\n") else {
            return (data, false);
        };
        let line = String::from_utf8_lossy(&body[..end]);
        let digits = line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(digits, 16) else {
            return (data, false);
        };
        if size == 0 {
            return (data, true);
        }
        let chunk = &body[end + 2..];
        data.extend_from_slice(&chunk[..size.min(chunk.len())]);
        let Some(rest) = size.checked_add(2).and_then(|used| chunk.get(used..)) else {
            return (data, false);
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
    https: bool,
}

pub fn check_endpoint(endpoint: &str) -> Result<()> {
    let _ = parse_http(endpoint)?;
    Ok(())
}

/// gRPC always calls the MetricsService route, so a path in the endpoint would
/// be ignored and the data could reach another backend behind a gateway.
pub fn check_route(endpoint: &str, protocol: Protocol) -> Result<()> {
    parse_http(endpoint)?;
    let after_scheme = endpoint.split_once("://").map_or("", |(_, rest)| rest);
    let path = after_scheme.split_once('/').map_or("", |(_, path)| path);
    if protocol == Protocol::Grpc && !path.is_empty() {
        return Err(Error::new(
            "OTLP endpoint must not have a path when the protocol is grpc",
        ));
    }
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
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return Err(Error::new("OTLP endpoint has an unclosed IPv6 literal"));
        };
        if inside.is_empty() || !inside.contains(':') {
            return Err(Error::new("OTLP endpoint is missing a host"));
        }
        let port = if after.is_empty() {
            if https {
                443
            } else {
                4318
            }
        } else if let Some(port) = after.strip_prefix(':') {
            port.parse()
                .map_err(|_| Error::new("OTLP port is not a number"))?
        } else {
            return Err(Error::new("OTLP port is not a number"));
        };
        (inside.to_string(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err(Error::new("OTLP IPv6 host must be in brackets"));
        }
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
    fn a_success_that_ends_early_is_retried() {
        let ok = "HTTP/1.1 200 OK\r\n";
        for cut in [
            "Content-Length: 100\r\n\r\n",
            "Content-Length: 100\r\n\r\n{\"partialSuccess\":",
            "Transfer-Encoding: chunked\r\n\r\n5\r\nab",
        ] {
            let err = accept_response(format!("{ok}{cut}").as_bytes()).unwrap_err();
            assert_eq!(err.to_string(), "OTLP response ended early");
            assert!(err.retryable(), "{cut}");
        }
        for whole in ["Content-Length: 0\r\n\r\n", "\r\n", "\r\n{}"] {
            assert!(accept_response(format!("{ok}{whole}").as_bytes()).is_ok());
        }
    }

    #[test]
    fn a_rejected_count_is_read_across_chunks() {
        let body = "{\"partialSuccess\":{\"rejectedDataPoints\":123}}";
        for at in 1..body.len() {
            let (first, second) = body.split_at(at);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{first}\r\n{:x};x=1\r\n{second}\r\n0\r\n\r\n",
                first.len(),
                second.len()
            );
            let err = accept_response(reply.as_bytes()).unwrap_err();
            assert_eq!(err.rejected(), 123, "split at {at}");
        }
        // The count is unknown while a digit may still follow.
        let cut = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2d\r\n{\"partialSuccess\":{\"rejectedDataPoints\":1";
        let err = accept_response(cut.as_bytes()).unwrap_err();
        assert_eq!(err.to_string(), "OTLP response ended early");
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
                ca: None,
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
    fn grpc_refuses_an_endpoint_path_it_would_ignore() {
        for routed in [
            "https://gateway.example/tenant-a/otlp",
            "https://gateway.example/v1/metrics",
        ] {
            assert!(check_route(routed, Protocol::Http).is_ok());
            assert!(check_route(routed, Protocol::Grpc).is_err());
        }
        for plain in ["https://gateway.example", "https://gateway.example:4317/"] {
            assert!(check_route(plain, Protocol::Grpc).is_ok(), "{plain}");
        }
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
                ca: None,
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

        let ca = CaBundle::load(cert.to_str().unwrap()).unwrap();
        // The export must use the copy, not whatever the file holds by now.
        std::fs::write(&cert, "not a certificate").unwrap();
        std::env::set_var("ZVM_AGENT_OTLP_TOKEN", "unit-test-token");
        post_export(
            &ExportTarget {
                endpoint: format!("https://localhost:{port}/v1/metrics"),
                timeout: Duration::from_secs(3),
                headers: vec![
                    Header::parse("Authorization", "bearer-env:ZVM_AGENT_OTLP_TOKEN").unwrap(),
                ],
                ca: Some(ca),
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
                ca: None,
                protocol: Protocol::Http,
            },
            "{}",
        );
        assert!(wrong.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ca_bundle_with_more_than_64_certificates_is_rejected_at_validation() {
        let dir = std::env::temp_dir().join(format!(
            "zvm-agent-ca-65-{}-{}",
            std::process::id(),
            port_salt()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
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
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let pem = std::fs::read_to_string(&cert).unwrap();
        let sixty_five = dir.join("sixty-five.pem");
        std::fs::write(&sixty_five, pem.repeat(65)).unwrap();
        let err = CaBundle::load(sixty_five.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("too many certificates"), "{err}");
        std::fs::write(&sixty_five, vec![b'x'; CA_CAP as usize + 1]).unwrap();
        let err = CaBundle::load(sixty_five.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bracketed_ipv6_endpoints_and_blank_env_tokens_are_handled() {
        let _guard = ENV_LOCK.lock().unwrap();
        let http = parse_http("http://[::1]:4318/v1/metrics").unwrap();
        assert_eq!(http.host, "::1");
        assert_eq!(http.port, 4318);
        let req = String::from_utf8(request_bytes(&http, "{}", &[])).unwrap();
        assert!(req.contains("Host: [::1]:4318\r\n"), "{req}");

        let https = parse_http("https://[::1]/v1/metrics").unwrap();
        assert_eq!(https.host, "::1");
        assert_eq!(https.port, 443);
        let req_https = String::from_utf8(request_bytes(&https, "{}", &[])).unwrap();
        assert!(req_https.contains("Host: [::1]:443\r\n"), "{req_https}");

        std::env::set_var("ZVM_AGENT_BLANK_TOKEN", "   ");
        let header = Header::parse("Authorization", "bearer-env:ZVM_AGENT_BLANK_TOKEN").unwrap();
        assert!(header.resolve().is_err());
        std::env::remove_var("ZVM_AGENT_BLANK_TOKEN");
    }

    #[test]
    fn tls_handshake_stall_honors_export_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let Ok((_tcp, _)) = listener.accept() else {
                return;
            };
            thread::sleep(Duration::from_millis(1500));
        });
        let started = Instant::now();
        let err = post_export(
            &ExportTarget {
                endpoint: format!("https://127.0.0.1:{port}/v1/metrics"),
                timeout: Duration::from_millis(200),
                headers: Vec::new(),
                ca: None,
                protocol: Protocol::Http,
            },
            "{}",
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1000),
            "TLS handshake ignored deadline: {elapsed:?} ({err})"
        );
        let _ = handle.join();
    }

    #[test]
    fn bearer_file_validation_counts_bearer_prefix_against_4096_limit() {
        let dir = std::env::temp_dir().join(format!(
            "zvm-agent-bearer-cap-{}-{}",
            std::process::id(),
            port_salt()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(&path, "a".repeat(4090)).unwrap();
        let header =
            Header::parse("Authorization", &format!("bearer-file:{}", path.display())).unwrap();
        assert!(header.validate_source().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn port_salt() -> u16 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as u16)
            .unwrap_or(1)
    }
}
