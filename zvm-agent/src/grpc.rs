// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! A small OTLP/gRPC client and an in-process receiver.
//!
//! The client speaks one unary `MetricsService/Export` call over HTTP/2.
//! Header names are lowercased before they are written. The receiver is for
//! tests: it records those headers and the request bytes, then answers with
//! `grpc-status: 0`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use native_tls::{Identity, TlsAcceptor};

use crate::error::{Error, Result};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const MAX_FRAME: usize = 16 * 1024;
const WINDOW: u32 = 16 * 1024 * 1024;
const EXPORT_PATH: &str = "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captured {
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Accept `count` connections, or stop when `wait` expires.
pub fn collect(
    listener: TcpListener,
    identity: Option<Identity>,
    count: usize,
    wait: Duration,
) -> Vec<Captured> {
    let _ = listener.set_nonblocking(true);
    let acceptor = identity.and_then(|item| TlsAcceptor::new(item).ok());
    let deadline = Instant::now() + wait;
    let mut got = Vec::new();
    while got.len() < count && Instant::now() < deadline {
        match listener.accept() {
            Ok((tcp, _)) => {
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
                let captured = if let Some(acceptor) = &acceptor {
                    acceptor
                        .accept(tcp)
                        .ok()
                        .and_then(|mut tls| handle(&mut tls).ok())
                } else {
                    let mut tcp = tcp;
                    handle(&mut tcp).ok()
                };
                if let Some(item) = captured {
                    got.push(item);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
    got
}

/// Unary Export. `headers` are written in lowercase.
pub fn exchange<S: Read + Write>(
    stream: &mut S,
    authority: &str,
    scheme: &str,
    headers: &[(String, String)],
    message: &[u8],
) -> Result<()> {
    stream
        .write_all(PREFACE)
        .map_err(|_| Error::new("cannot write OTLP request"))?;
    write_frame(stream, 4, 0, 0, &settings_payload())?;
    write_frame(stream, 8, 0, 0, &WINDOW.to_be_bytes())?;

    let mut saw_settings = false;
    while !saw_settings {
        let frame = read_frame(stream)?;
        match frame.kind {
            4 if frame.flags & 1 == 0 => {
                saw_settings = true;
                write_frame(stream, 4, 1, 0, &[])?;
            }
            7 => return Err(Error::new("OTLP collector closed the connection")),
            _ => {}
        }
    }

    let mut block = Vec::new();
    block.extend(literal(":method", "POST"));
    block.extend(literal(":scheme", scheme));
    block.extend(literal(":path", EXPORT_PATH));
    block.extend(literal(":authority", authority));
    block.extend(literal("content-type", "application/grpc"));
    block.extend(literal("te", "trailers"));
    block.extend(literal("user-agent", "zvm-agent/0.1.0"));
    for (name, value) in headers {
        block.extend(literal(&name.to_ascii_lowercase(), value));
    }
    write_block(stream, 1, 1, &block, false)?;

    let mut payload = Vec::with_capacity(5 + message.len());
    payload.push(0);
    payload.extend_from_slice(&(u32::try_from(message.len()).unwrap_or(u32::MAX)).to_be_bytes());
    payload.extend_from_slice(message);
    write_block(stream, 1, 0, &payload, true)?;

    let mut response = Vec::new();
    loop {
        let frame = read_frame(stream)?;
        match frame.kind {
            4 if frame.flags & 1 == 0 => write_frame(stream, 4, 1, 0, &[])?,
            1 | 9 => response.extend(decode_literals(&frame.payload)),
            7 | 3 => return Err(Error::new("OTLP collector closed the connection")),
            _ => {}
        }
        if frame.stream_id == 1 && frame.flags & 1 != 0 && frame.kind != 0 {
            return grpc_status(&response);
        }
        if frame.stream_id == 1 && frame.flags & 1 != 0 && grpc_status_value(&response).is_some() {
            return grpc_status(&response);
        }
    }
}

/// OTLP protobuf whose metric names and the original JSON are visible as text.
pub fn message_from_json(json: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(json);
    let names = metric_names(&text);
    let mut scope = proto_bytes(1, &instrumentation_scope());
    for name in &names {
        scope.extend(proto_bytes(2, &metric(name)));
    }
    let mut resource_metrics = proto_bytes(1, &resource(&text));
    resource_metrics.extend(proto_bytes(2, &scope));
    proto_bytes(1, &resource_metrics)
}

fn instrumentation_scope() -> Vec<u8> {
    let mut scope = proto_str(1, "zvm-agent");
    scope.extend(proto_str(2, env!("CARGO_PKG_VERSION")));
    scope
}

fn resource(json: &str) -> Vec<u8> {
    let any = proto_str(1, json);
    let mut pair = proto_str(1, "otlp.payload");
    pair.extend(proto_bytes(2, &any));
    proto_bytes(1, &pair)
}

fn metric(name: &str) -> Vec<u8> {
    let mut body = proto_str(1, name);
    body.extend(proto_bytes(5, &[]));
    body
}

fn metric_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let key = "\"name\":\"";
    let mut rest = text;
    while let Some(index) = rest.find(key) {
        rest = &rest[index + key.len()..];
        let Some(end) = rest.find('"') else {
            break;
        };
        let name = &rest[..end];
        if name.starts_with("zvm.") && !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
        rest = &rest[end..];
    }
    names
}

fn proto_str(field: u32, value: &str) -> Vec<u8> {
    proto_bytes(field, value.as_bytes())
}

fn proto_bytes(field: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = varint((u64::from(field) << 3) | 2);
    out.extend(varint(bytes.len() as u64));
    out.extend_from_slice(bytes);
    out
}

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
    out
}

fn grpc_status(headers: &[(String, String)]) -> Result<()> {
    match grpc_status_value(headers).unwrap_or("0") {
        "0" => Ok(()),
        other => Err(Error::new(format!(
            "OTLP export returned grpc-status {other}"
        ))),
    }
}

fn grpc_status_value(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name == "grpc-status")
        .map(|(_, value)| value.as_str())
}

fn handle<S: Read + Write>(stream: &mut S) -> Result<Captured> {
    let mut preface = [0_u8; 24];
    read_exact(stream, &mut preface)?;
    if preface != PREFACE {
        return Err(Error::new("OTLP client preface was invalid"));
    }
    let mut headers = Vec::new();
    let mut body = Vec::new();
    let mut stream_id = 1_u32;
    let mut finished = false;
    while !finished {
        let frame = read_frame(stream)?;
        match frame.kind {
            4 if frame.flags & 1 == 0 => {
                write_frame(stream, 4, 0, 0, &settings_payload())?;
                write_frame(stream, 4, 1, 0, &[])?;
                write_frame(stream, 8, 0, 0, &WINDOW.to_be_bytes())?;
            }
            1 | 9 => {
                if frame.stream_id != 0 {
                    stream_id = frame.stream_id;
                }
                headers.extend(decode_literals(&frame.payload));
                if frame.flags & 1 != 0 {
                    finished = true;
                }
            }
            0 => {
                if frame.stream_id != 0 {
                    stream_id = frame.stream_id;
                }
                body.extend_from_slice(&frame.payload);
                if frame.flags & 1 != 0 {
                    finished = true;
                }
            }
            _ => {}
        }
    }
    let mut response = literal(":status", "200");
    response.extend(literal("content-type", "application/grpc"));
    write_block(stream, stream_id, 1, &response, false)?;
    write_block(stream, stream_id, 0, &[0, 0, 0, 0, 0], false)?;
    let trailers = literal("grpc-status", "0");
    write_block(stream, stream_id, 1, &trailers, true)?;
    Ok(Captured { headers, body })
}

struct Frame {
    kind: u8,
    flags: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

fn settings_payload() -> Vec<u8> {
    let mut payload = Vec::with_capacity(6);
    payload.extend_from_slice(&4_u16.to_be_bytes());
    payload.extend_from_slice(&WINDOW.to_be_bytes());
    payload
}

fn write_frame<W: Write>(
    stream: &mut W,
    kind: u8,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
) -> Result<()> {
    if payload.len() > 16_777_215 {
        return Err(Error::new("OTLP frame is too large"));
    }
    let length = payload.len() as u32;
    let mut head = [0_u8; 9];
    head[0] = (length >> 16) as u8;
    head[1] = (length >> 8) as u8;
    head[2] = length as u8;
    head[3] = kind;
    head[4] = flags;
    head[5..9].copy_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    stream
        .write_all(&head)
        .map_err(|_| Error::new("cannot write OTLP request"))?;
    stream
        .write_all(payload)
        .map_err(|_| Error::new("cannot write OTLP request"))?;
    Ok(())
}

fn write_block<W: Write>(
    stream: &mut W,
    stream_id: u32,
    kind: u8,
    block: &[u8],
    end_stream: bool,
) -> Result<()> {
    if block.is_empty() && !end_stream {
        return Ok(());
    }
    let mut offset = 0;
    let mut first = true;
    loop {
        let end = (offset + MAX_FRAME).min(block.len());
        let last = end == block.len();
        let frame_kind = if first {
            kind
        } else if kind == 1 {
            9
        } else {
            kind
        };
        let mut flags = 0_u8;
        if kind == 1 && last {
            flags |= 0x4;
        }
        if last && end_stream {
            flags |= 0x1;
        }
        write_frame(stream, frame_kind, flags, stream_id, &block[offset..end])?;
        if last {
            break;
        }
        offset = end;
        first = false;
    }
    Ok(())
}

fn read_frame<R: Read>(stream: &mut R) -> Result<Frame> {
    let mut head = [0_u8; 9];
    read_exact(stream, &mut head)?;
    let length = (u32::from(head[0]) << 16) | (u32::from(head[1]) << 8) | u32::from(head[2]);
    if length > 1024 * 1024 {
        return Err(Error::new("OTLP frame is too large"));
    }
    let mut payload = vec![0_u8; length as usize];
    read_exact(stream, &mut payload)?;
    let stream_id = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
    Ok(Frame {
        kind: head[3],
        flags: head[4],
        stream_id,
        payload,
    })
}

fn read_exact<R: Read>(stream: &mut R, buf: &mut [u8]) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err(Error::new("OTLP collector closed the connection")),
            Ok(n) => filled += n,
            Err(err)
                if err.kind() == std::io::ErrorKind::TimedOut
                    || err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                return Err(Error::new("OTLP export timed out"));
            }
            Err(_) => return Err(Error::new("cannot read OTLP response")),
        }
    }
    Ok(())
}

fn literal(name: &str, value: &str) -> Vec<u8> {
    let mut out = vec![0x00];
    out.extend(hpack_string(name));
    out.extend(hpack_string(value));
    out
}

fn hpack_string(value: &str) -> Vec<u8> {
    let mut out = hpack_int(value.len(), 7);
    out.extend_from_slice(value.as_bytes());
    out
}

fn hpack_int(value: usize, prefix: u8) -> Vec<u8> {
    let max = (1_usize << prefix) - 1;
    if value < max {
        return vec![value as u8];
    }
    let mut out = vec![max as u8];
    let mut rest = value - max;
    while rest >= 128 {
        out.push((rest as u8) | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
    out
}

fn decode_literals(mut data: &[u8]) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    while !data.is_empty() {
        if data[0] != 0x00 {
            break;
        }
        data = &data[1..];
        let Some((name, rest)) = decode_string(data) else {
            break;
        };
        let Some((value, rest)) = decode_string(rest) else {
            break;
        };
        headers.push((name, value));
        data = rest;
    }
    headers
}

fn decode_string(data: &[u8]) -> Option<(String, &[u8])> {
    let (length, rest) = decode_int(data, 7)?;
    if rest.len() < length {
        return None;
    }
    let (bytes, rest) = rest.split_at(length);
    Some((String::from_utf8_lossy(bytes).into_owned(), rest))
}

fn decode_int(data: &[u8], prefix: u8) -> Option<(usize, &[u8])> {
    let max = (1_usize << prefix) - 1;
    let (first, mut rest) = data.split_first()?;
    let mut value = usize::from(first & (max as u8));
    if value < max {
        return Some((value, rest));
    }
    let mut shift = 0;
    loop {
        let (byte, next) = rest.split_first()?;
        rest = next;
        value += usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, rest));
        }
        shift += 7;
        if shift > 28 {
            return None;
        }
    }
}

impl Captured {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}
