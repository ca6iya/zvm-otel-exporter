// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! A small OTLP/gRPC client and an in-process receiver.
//!
//! The client speaks one unary `MetricsService/Export` call over HTTP/2.
//! Header names are lowercased before they are written. The receiver is for
//! tests: it records those headers and the request bytes, then answers with
//! `grpc-status: 0`.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use native_tls::{Identity, TlsAcceptor};

use crate::error::{Error, Result};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const MAX_FRAME: usize = 16 * 1024;
const MAX_FRAME_READ: u32 = 1024 * 1024;
const MAX_HEADER_BLOCK: usize = 64 * 1024;
const MAX_HEADERS: usize = 128;
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const MAX_DYNAMIC_TABLE: usize = 4096;
const WINDOW: u32 = 16 * 1024 * 1024;
const INITIAL_SEND_WINDOW: i64 = 65_535;
const EXPORT_PATH: &str = "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captured {
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedExport {
    pub resource_attributes: Vec<(String, String)>,
    pub scope_name: String,
    pub scope_version: String,
    pub metrics: Vec<DecodedMetric>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedMetric {
    pub name: String,
    pub description: String,
    pub unit: String,
    pub kind: DecodedKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DecodedKind {
    Gauge(Vec<DecodedNumberPoint>),
    Sum {
        temporality: u64,
        monotonic: bool,
        points: Vec<DecodedNumberPoint>,
    },
    Histogram {
        temporality: u64,
        points: Vec<DecodedHistogramPoint>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedNumberPoint {
    pub attributes: Vec<(String, String)>,
    pub start_time_unix_nano: u64,
    pub time_unix_nano: u64,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedHistogramPoint {
    pub attributes: Vec<(String, String)>,
    pub start_time_unix_nano: u64,
    pub time_unix_nano: u64,
    pub count: u64,
    pub sum: Option<f64>,
    pub bucket_counts: Vec<u64>,
    pub explicit_bounds: Vec<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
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
    exchange_until(
        stream,
        authority,
        scheme,
        headers,
        message,
        Instant::now() + Duration::from_secs(30),
    )
}

/// Unary Export bounded by an absolute `deadline`.
pub fn exchange_until<S: Read + Write>(
    stream: &mut S,
    authority: &str,
    scheme: &str,
    headers: &[(String, String)],
    message: &[u8],
    deadline: Instant,
) -> Result<()> {
    if message.len() > MAX_MESSAGE {
        return Err(Error::terminal("OTLP gRPC message is too large"));
    }
    check_deadline(deadline)?;
    stream.write_all(PREFACE).map_err(map_io_write_err)?;
    write_frame(stream, 4, 0, 0, &settings_payload(), deadline)?;
    write_frame(stream, 8, 0, 0, &WINDOW.to_be_bytes(), deadline)?;

    let mut state = ConnState::new();
    while !state.saw_peer_settings {
        let frame = read_frame(stream, deadline)?;
        state.handle_frame(stream, frame, deadline)?;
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
    write_headers_block(
        stream,
        1,
        &block,
        false,
        state.peer_max_frame_size,
        deadline,
    )?;

    let mut payload = Vec::with_capacity(5 + message.len());
    payload.push(0);
    payload.extend_from_slice(&(u32::try_from(message.len()).unwrap_or(u32::MAX)).to_be_bytes());
    payload.extend_from_slice(message);

    let mut sent = 0_usize;
    if payload.is_empty() {
        write_frame(stream, 0, 0x01, 1, &[], deadline)?;
    } else {
        while sent < payload.len() && !state.stream_ended {
            while (state.conn_send_window <= 0 || state.stream_send_window <= 0)
                && !state.stream_ended
            {
                let frame = read_frame(stream, deadline)?;
                state.handle_frame(stream, frame, deadline)?;
            }
            if state.stream_ended {
                break;
            }
            let avail = state.conn_send_window.min(state.stream_send_window) as usize;
            let chunk = (payload.len() - sent)
                .min(state.peer_max_frame_size)
                .min(avail);
            let end = sent + chunk;
            let flags = if end == payload.len() { 0x01 } else { 0x00 };
            write_frame(stream, 0, flags, 1, &payload[sent..end], deadline)?;
            state.conn_send_window -= chunk as i64;
            state.stream_send_window -= chunk as i64;
            sent = end;
        }
    }

    while !state.stream_ended {
        let frame = read_frame(stream, deadline)?;
        state.handle_frame(stream, frame, deadline)?;
    }

    if sent < payload.len() {
        // A refusal can come early. A success cannot cover data that the
        // collector never received.
        grpc_status(&state.headers)?;
        return Err(Error::new(
            "OTLP collector answered before the whole batch was sent",
        ));
    }
    finish_response(&state.headers, &state.response_data)
}

struct ConnState {
    saw_peer_settings: bool,
    peer_initial_window: u32,
    conn_send_window: i64,
    stream_send_window: i64,
    peer_max_frame_size: usize,
    hpack: HpackDecoder,
    headers: Vec<(String, String)>,
    response_data: Vec<u8>,
    stream_ended: bool,
}

impl ConnState {
    fn new() -> Self {
        Self {
            saw_peer_settings: false,
            peer_initial_window: INITIAL_SEND_WINDOW as u32,
            conn_send_window: INITIAL_SEND_WINDOW,
            stream_send_window: INITIAL_SEND_WINDOW,
            peer_max_frame_size: MAX_FRAME,
            hpack: HpackDecoder::new(MAX_DYNAMIC_TABLE),
            headers: Vec::new(),
            response_data: Vec::new(),
            stream_ended: false,
        }
    }

    fn handle_frame<S: Read + Write>(
        &mut self,
        stream: &mut S,
        frame: Frame,
        deadline: Instant,
    ) -> Result<()> {
        match frame.kind {
            4 => {
                if frame.stream_id != 0 {
                    return Err(Error::new("OTLP collector sent invalid SETTINGS"));
                }
                if frame.flags & 0x01 != 0 {
                    if !frame.payload.is_empty() {
                        return Err(Error::new("OTLP collector sent invalid SETTINGS ACK"));
                    }
                    return Ok(());
                }
                if frame.payload.len() % 6 != 0 {
                    return Err(Error::new("OTLP collector sent invalid SETTINGS length"));
                }
                for chunk in frame.payload.chunks_exact(6) {
                    let id = u16::from_be_bytes([chunk[0], chunk[1]]);
                    let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
                    match id {
                        0x04 => {
                            if val > 0x7fff_ffff {
                                return Err(Error::new(
                                    "OTLP collector sent invalid initial window size",
                                ));
                            }
                            let delta = (val as i64) - (self.peer_initial_window as i64);
                            self.peer_initial_window = val;
                            self.stream_send_window += delta;
                            if self.stream_send_window > 0x7fff_ffff {
                                return Err(Error::new("OTLP stream flow-control window overflow"));
                            }
                        }
                        0x05 => {
                            if !(16_384..=16_777_215).contains(&val) {
                                return Err(Error::new(
                                    "OTLP collector sent invalid max frame size",
                                ));
                            }
                            self.peer_max_frame_size = (val as usize).min(MAX_FRAME);
                        }
                        _ => {}
                    }
                }
                self.saw_peer_settings = true;
                write_frame(stream, 4, 0x01, 0, &[], deadline)?;
            }
            8 => {
                if frame.payload.len() != 4 {
                    return Err(Error::new("OTLP collector sent invalid WINDOW_UPDATE"));
                }
                let inc = u32::from_be_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]) & 0x7fff_ffff;
                if inc == 0 {
                    return Err(Error::new("OTLP collector sent zero WINDOW_UPDATE"));
                }
                if frame.stream_id == 0 {
                    self.conn_send_window += inc as i64;
                    if self.conn_send_window > 0x7fff_ffff {
                        return Err(Error::new("OTLP connection flow-control window overflow"));
                    }
                } else if frame.stream_id == 1 {
                    self.stream_send_window += inc as i64;
                    if self.stream_send_window > 0x7fff_ffff {
                        return Err(Error::new("OTLP stream flow-control window overflow"));
                    }
                }
            }
            6 => {
                if frame.stream_id != 0 || frame.payload.len() != 8 {
                    return Err(Error::new("OTLP collector sent invalid PING"));
                }
                if frame.flags & 0x01 == 0 {
                    write_frame(stream, 6, 0x01, 0, &frame.payload, deadline)?;
                }
            }
            1 => {
                let end_stream = frame.flags & 0x01 != 0;
                let mut end_headers = frame.flags & 0x04 != 0;
                let fragment = strip_headers_padding_and_priority(&frame.payload, frame.flags)?;
                let mut block = Vec::with_capacity(fragment.len());
                block.extend_from_slice(fragment);
                while !end_headers {
                    let cont = read_frame(stream, deadline)?;
                    if cont.kind != 9 || cont.stream_id != frame.stream_id {
                        return Err(Error::new("OTLP collector violated CONTINUATION framing"));
                    }
                    if block.len() + cont.payload.len() > MAX_HEADER_BLOCK {
                        return Err(Error::new("OTLP header block is too large"));
                    }
                    block.extend_from_slice(&cont.payload);
                    end_headers = cont.flags & 0x04 != 0;
                }
                let decoded = self.hpack.decode(&block)?;
                if frame.stream_id == 1 {
                    if self.headers.len() + decoded.len() > MAX_HEADERS {
                        return Err(Error::new("OTLP response has too many headers"));
                    }
                    self.headers.extend(decoded);
                    if end_stream {
                        self.stream_ended = true;
                    }
                }
            }
            0 => {
                let data = strip_data_padding(&frame.payload, frame.flags)?;
                if frame.stream_id == 1 {
                    if self.response_data.len() + data.len() > MAX_MESSAGE {
                        return Err(Error::new("OTLP response message is too large"));
                    }
                    self.response_data.extend_from_slice(data);
                    if frame.flags & 0x01 != 0 {
                        self.stream_ended = true;
                    }
                }
            }
            3 => {
                if frame.stream_id == 1 {
                    return Err(Error::new("OTLP collector reset the stream"));
                }
            }
            7 => {
                if frame.payload.len() < 8 {
                    return Err(Error::new("OTLP collector closed the connection"));
                }
                let last_stream = u32::from_be_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]) & 0x7fff_ffff;
                let err_code = u32::from_be_bytes([
                    frame.payload[4],
                    frame.payload[5],
                    frame.payload[6],
                    frame.payload[7],
                ]);
                if last_stream < 1 || err_code != 0 {
                    return Err(Error::new("OTLP collector closed the connection"));
                }
            }
            9 => {
                return Err(Error::new("OTLP collector sent unexpected CONTINUATION"));
            }
            _ => {}
        }
        Ok(())
    }
}

fn strip_data_padding(payload: &[u8], flags: u8) -> Result<&[u8]> {
    if flags & 0x08 == 0 {
        return Ok(payload);
    }
    let Some((&pad_len, rest)) = payload.split_first() else {
        return Err(Error::new("OTLP padded DATA frame is truncated"));
    };
    let pad = usize::from(pad_len);
    if pad > rest.len() {
        return Err(Error::new("OTLP DATA padding exceeds frame payload"));
    }
    Ok(&rest[..rest.len() - pad])
}

fn strip_headers_padding_and_priority(payload: &[u8], flags: u8) -> Result<&[u8]> {
    let mut slice = payload;
    let pad = if flags & 0x08 != 0 {
        let Some((&pad_len, rest)) = slice.split_first() else {
            return Err(Error::new("OTLP padded HEADERS frame is truncated"));
        };
        slice = rest;
        usize::from(pad_len)
    } else {
        0
    };
    if pad > slice.len() {
        return Err(Error::new("OTLP HEADERS padding exceeds frame payload"));
    }
    slice = &slice[..slice.len() - pad];
    if flags & 0x20 != 0 {
        if slice.len() < 5 {
            return Err(Error::new("OTLP priority HEADERS frame is truncated"));
        }
        slice = &slice[5..];
    }
    Ok(slice)
}

fn finish_response(headers: &[(String, String)], response_data: &[u8]) -> Result<()> {
    grpc_status(headers)?;
    if response_data.is_empty() {
        // An accepted batch gets a message, even if it is empty (5 bytes of
        // framing). Without one the batch was neither stored for certain nor
        // refused, so it stays in the queue.
        return Err(Error::new("OTLP gRPC response had status 0 but no message"));
    }
    let rejected = parse_grpc_rejected_points(response_data)?;
    if rejected > 0 {
        return Err(Error::partial(rejected));
    }
    Ok(())
}

fn parse_grpc_rejected_points(mut data: &[u8]) -> Result<u64> {
    let mut total_rejected = 0_u64;
    while !data.is_empty() {
        if data.len() < 5 {
            return Err(Error::new("OTLP gRPC response message is truncated"));
        }
        let compressed = data[0];
        if compressed != 0 {
            return Err(Error::new("OTLP compressed gRPC response is not supported"));
        }
        let len = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
        data = &data[5..];
        if data.len() < len {
            return Err(Error::new("OTLP gRPC response message is truncated"));
        }
        let (msg, rest) = data.split_at(len);
        data = rest;
        total_rejected = total_rejected.saturating_add(parse_export_response_proto(msg)?);
    }
    Ok(total_rejected)
}

fn parse_export_response_proto(mut msg: &[u8]) -> Result<u64> {
    let mut rejected = 0_u64;
    while !msg.is_empty() {
        let (tag, rest) = read_varint(msg).ok_or_else(|| Error::new("invalid OTLP protobuf"))?;
        msg = rest;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => {
                let (sub, rest) =
                    read_len_delimited(msg).ok_or_else(|| Error::new("invalid OTLP protobuf"))?;
                msg = rest;
                rejected = rejected.saturating_add(parse_partial_success_proto(sub)?);
            }
            (_, w) => {
                msg =
                    skip_proto_field(msg, w).ok_or_else(|| Error::new("invalid OTLP protobuf"))?;
            }
        }
    }
    Ok(rejected)
}

fn parse_partial_success_proto(mut sub: &[u8]) -> Result<u64> {
    let mut rejected = 0_u64;
    while !sub.is_empty() {
        let (tag, rest) = read_varint(sub).ok_or_else(|| Error::new("invalid OTLP protobuf"))?;
        sub = rest;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 0) => {
                let (val, rest) =
                    read_varint(sub).ok_or_else(|| Error::new("invalid OTLP protobuf"))?;
                sub = rest;
                rejected = val;
            }
            (_, w) => {
                sub =
                    skip_proto_field(sub, w).ok_or_else(|| Error::new("invalid OTLP protobuf"))?;
            }
        }
    }
    Ok(rejected)
}

fn read_varint(mut data: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    loop {
        let (&byte, rest) = data.split_first()?;
        data = rest;
        if shift >= 64 || (shift == 63 && (byte & 0x7f) > 1) {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, data));
        }
        shift += 7;
    }
}

fn read_len_delimited(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = read_varint(data)?;
    let len = usize::try_from(len).ok()?;
    if rest.len() < len {
        return None;
    }
    Some(rest.split_at(len))
}

fn skip_proto_field(data: &[u8], wire: u64) -> Option<&[u8]> {
    match wire {
        0 => read_varint(data).map(|(_, rest)| rest),
        1 => (data.len() >= 8).then(|| &data[8..]),
        2 => read_len_delimited(data).map(|(_, rest)| rest),
        5 => (data.len() >= 4).then(|| &data[4..]),
        _ => None,
    }
}

/// Encode OTLP JSON metrics batch into standard `ExportMetricsServiceRequest` protobuf bytes.
pub fn message_from_json(json: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(json) else {
        return Vec::new();
    };
    let Some(root) = parse_json(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(rm_list) = root.get_arr("resourceMetrics") {
        for rm in rm_list {
            let rm_bytes = encode_resource_metrics(rm);
            out.extend(proto_bytes(1, &rm_bytes));
        }
    }
    out
}

fn encode_resource_metrics(rm: &JsonVal) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(res) = rm.get("resource") {
        let mut res_bytes = Vec::new();
        if let Some(attrs) = res.get_arr("attributes") {
            for attr in attrs {
                res_bytes.extend(proto_bytes(1, &encode_key_value(attr)));
            }
        }
        out.extend(proto_bytes(1, &res_bytes));
    }
    if let Some(sm_list) = rm.get_arr("scopeMetrics") {
        for sm in sm_list {
            let mut sm_bytes = Vec::new();
            let scope_bytes = if let Some(scope) = sm.get("scope") {
                let mut sb = Vec::new();
                if let Some(name) = scope.get_str("name") {
                    if !name.is_empty() {
                        sb.extend(proto_str(1, name));
                    }
                }
                if let Some(version) = scope.get_str("version") {
                    if !version.is_empty() {
                        sb.extend(proto_str(2, version));
                    }
                }
                if let Some(attrs) = scope.get_arr("attributes") {
                    for attr in attrs {
                        sb.extend(proto_bytes(3, &encode_key_value(attr)));
                    }
                }
                sb
            } else {
                instrumentation_scope()
            };
            sm_bytes.extend(proto_bytes(1, &scope_bytes));
            if let Some(metrics) = sm.get_arr("metrics") {
                for m in metrics {
                    sm_bytes.extend(proto_bytes(2, &encode_metric(m)));
                }
            }
            if let Some(schema_url) = sm.get_str("schemaUrl") {
                if !schema_url.is_empty() {
                    sm_bytes.extend(proto_str(3, schema_url));
                }
            }
            out.extend(proto_bytes(2, &sm_bytes));
        }
    }
    if let Some(schema_url) = rm.get_str("schemaUrl") {
        if !schema_url.is_empty() {
            out.extend(proto_str(3, schema_url));
        }
    }
    out
}

fn encode_metric(m: &JsonVal) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(name) = m.get_str("name") {
        out.extend(proto_str(1, name));
    }
    if let Some(desc) = m.get_str("description") {
        if !desc.is_empty() {
            out.extend(proto_str(2, desc));
        }
    }
    if let Some(unit) = m.get_str("unit") {
        if !unit.is_empty() {
            out.extend(proto_str(3, unit));
        }
    }
    if let Some(gauge) = m.get("gauge") {
        let mut g_bytes = Vec::new();
        if let Some(pts) = gauge.get_arr("dataPoints") {
            for pt in pts {
                g_bytes.extend(proto_bytes(1, &encode_number_point(pt)));
            }
        }
        out.extend(proto_bytes(5, &g_bytes));
    } else if let Some(sum) = m.get("sum") {
        let mut s_bytes = Vec::new();
        if let Some(pts) = sum.get_arr("dataPoints") {
            for pt in pts {
                s_bytes.extend(proto_bytes(1, &encode_number_point(pt)));
            }
        }
        let temp = sum.get_temporality("aggregationTemporality");
        if temp != 0 {
            s_bytes.extend(proto_varint(2, temp));
        }
        if let Some(mono) = sum.get_bool("isMonotonic") {
            if mono {
                s_bytes.extend(proto_varint(3, 1));
            }
        }
        out.extend(proto_bytes(7, &s_bytes));
    } else if let Some(hist) = m.get("histogram") {
        let mut h_bytes = Vec::new();
        if let Some(pts) = hist.get_arr("dataPoints") {
            for pt in pts {
                h_bytes.extend(proto_bytes(1, &encode_histogram_point(pt)));
            }
        }
        let temp = hist.get_temporality("aggregationTemporality");
        if temp != 0 {
            h_bytes.extend(proto_varint(2, temp));
        }
        out.extend(proto_bytes(9, &h_bytes));
    }
    out
}

fn encode_number_point(pt: &JsonVal) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(attrs) = pt.get_arr("attributes") {
        for attr in attrs {
            out.extend(proto_bytes(7, &encode_key_value(attr)));
        }
    }
    if let Some(start) = pt.get_u64("startTimeUnixNano") {
        if start != 0 {
            out.extend(proto_fixed64(2, start));
        }
    }
    if let Some(time) = pt.get_u64("timeUnixNano") {
        if time != 0 {
            out.extend(proto_fixed64(3, time));
        }
    }
    if let Some(val) = pt.get_f64("asDouble") {
        out.extend(proto_f64(4, val));
    } else if let Some(ival) = pt.get_i64("asInt") {
        out.extend(proto_fixed64(6, ival as u64));
    }
    out
}

fn encode_histogram_point(pt: &JsonVal) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(attrs) = pt.get_arr("attributes") {
        for attr in attrs {
            out.extend(proto_bytes(9, &encode_key_value(attr)));
        }
    }
    if let Some(start) = pt.get_u64("startTimeUnixNano") {
        if start != 0 {
            out.extend(proto_fixed64(2, start));
        }
    }
    if let Some(time) = pt.get_u64("timeUnixNano") {
        if time != 0 {
            out.extend(proto_fixed64(3, time));
        }
    }
    if let Some(count) = pt.get_u64("count") {
        out.extend(proto_fixed64(4, count));
    }
    if let Some(sum) = pt.get_f64("sum") {
        out.extend(proto_f64(5, sum));
    }
    if let Some(counts) = pt.get_arr("bucketCounts") {
        let mut packed = Vec::with_capacity(counts.len() * 8);
        for item in counts {
            if let Some(c) = item.as_u64() {
                packed.extend_from_slice(&c.to_le_bytes());
            }
        }
        if !packed.is_empty() {
            out.extend(proto_bytes(6, &packed));
        }
    }
    if let Some(bounds) = pt.get_arr("explicitBounds") {
        let mut packed = Vec::with_capacity(bounds.len() * 8);
        for item in bounds {
            if let Some(b) = item.as_f64() {
                packed.extend_from_slice(&b.to_le_bytes());
            }
        }
        if !packed.is_empty() {
            out.extend(proto_bytes(7, &packed));
        }
    }
    if let Some(min) = pt.get_f64("min") {
        out.extend(proto_f64(11, min));
    }
    if let Some(max) = pt.get_f64("max") {
        out.extend(proto_f64(12, max));
    }
    out
}

fn encode_key_value(kv: &JsonVal) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(key) = kv.get_str("key") {
        if !key.is_empty() {
            out.extend(proto_str(1, key));
        }
    }
    if let Some(val) = kv.get("value") {
        let mut any = Vec::new();
        if let Some(s) = val.get_str("stringValue") {
            any.extend(proto_str(1, s));
        } else if let Some(b) = val.get_bool("boolValue") {
            any.extend(proto_varint(2, u64::from(b)));
        } else if let Some(i) = val.get_i64("intValue") {
            any.extend(proto_varint(3, i as u64));
        } else if let Some(d) = val.get_f64("doubleValue") {
            any.extend(proto_f64(4, d));
        }
        out.extend(proto_bytes(2, &any));
    }
    out
}

fn instrumentation_scope() -> Vec<u8> {
    let mut scope = proto_str(1, "zvm-agent");
    scope.extend(proto_str(2, env!("CARGO_PKG_VERSION")));
    scope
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

fn proto_varint(field: u32, value: u64) -> Vec<u8> {
    let mut out = varint(u64::from(field) << 3);
    out.extend(varint(value));
    out
}

fn proto_fixed64(field: u32, value: u64) -> Vec<u8> {
    let mut out = varint((u64::from(field) << 3) | 1);
    out.extend_from_slice(&value.to_le_bytes());
    out
}

fn proto_f64(field: u32, value: f64) -> Vec<u8> {
    proto_fixed64(field, value.to_bits())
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

/// Decode a length-prefixed gRPC DATA payload (or raw protobuf slice) into `DecodedExport`.
pub fn decode_export_request(data: &[u8]) -> Result<DecodedExport> {
    let msg = if data.len() >= 5 {
        let len = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
        if data[0] == 0 && 5 + len == data.len() {
            &data[5..]
        } else {
            data
        }
    } else {
        data
    };
    let mut out = DecodedExport {
        resource_attributes: Vec::new(),
        scope_name: String::new(),
        scope_version: String::new(),
        metrics: Vec::new(),
    };
    let mut rest = msg;
    while !rest.is_empty() {
        let (tag, next) = read_varint(rest).ok_or_else(|| Error::new("invalid protobuf tag"))?;
        rest = next;
        match (tag >> 3, tag & 7) {
            (1, 2) => {
                let (rm, next) =
                    read_len_delimited(rest).ok_or_else(|| Error::new("invalid rm"))?;
                rest = next;
                decode_rm(rm, &mut out)?;
            }
            (_, w) => {
                rest = skip_proto_field(rest, w).ok_or_else(|| Error::new("invalid field"))?;
            }
        }
    }
    Ok(out)
}

fn decode_rm(mut data: &[u8], out: &mut DecodedExport) -> Result<()> {
    while !data.is_empty() {
        let (tag, next) = read_varint(data).ok_or_else(|| Error::new("invalid rm tag"))?;
        data = next;
        match (tag >> 3, tag & 7) {
            (1, 2) => {
                let (res, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("invalid resource"))?;
                data = next;
                let mut r = res;
                while !r.is_empty() {
                    let (rtag, rnext) =
                        read_varint(r).ok_or_else(|| Error::new("invalid res tag"))?;
                    r = rnext;
                    if (rtag >> 3, rtag & 7) == (1, 2) {
                        let (kv, rnext) =
                            read_len_delimited(r).ok_or_else(|| Error::new("invalid kv"))?;
                        r = rnext;
                        out.resource_attributes.push(decode_kv(kv)?);
                    } else {
                        r = skip_proto_field(r, rtag & 7)
                            .ok_or_else(|| Error::new("invalid res field"))?;
                    }
                }
            }
            (2, 2) => {
                let (sm, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("invalid sm"))?;
                data = next;
                decode_sm(sm, out)?;
            }
            (_, w) => {
                data = skip_proto_field(data, w).ok_or_else(|| Error::new("invalid rm field"))?;
            }
        }
    }
    Ok(())
}

fn decode_sm(mut data: &[u8], out: &mut DecodedExport) -> Result<()> {
    while !data.is_empty() {
        let (tag, next) = read_varint(data).ok_or_else(|| Error::new("invalid sm tag"))?;
        data = next;
        match (tag >> 3, tag & 7) {
            (1, 2) => {
                let (sc, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("invalid scope"))?;
                data = next;
                let mut s = sc;
                while !s.is_empty() {
                    let (stag, snext) =
                        read_varint(s).ok_or_else(|| Error::new("invalid scope tag"))?;
                    s = snext;
                    match (stag >> 3, stag & 7) {
                        (1, 2) => {
                            let (b, snext) =
                                read_len_delimited(s).ok_or_else(|| Error::new("invalid name"))?;
                            s = snext;
                            out.scope_name = String::from_utf8_lossy(b).into_owned();
                        }
                        (2, 2) => {
                            let (b, snext) =
                                read_len_delimited(s).ok_or_else(|| Error::new("invalid ver"))?;
                            s = snext;
                            out.scope_version = String::from_utf8_lossy(b).into_owned();
                        }
                        (_, w) => {
                            s = skip_proto_field(s, w)
                                .ok_or_else(|| Error::new("invalid scope field"))?;
                        }
                    }
                }
            }
            (2, 2) => {
                let (m, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("invalid metric"))?;
                data = next;
                out.metrics.push(decode_metric_proto(m)?);
            }
            (_, w) => {
                data = skip_proto_field(data, w).ok_or_else(|| Error::new("invalid sm field"))?;
            }
        }
    }
    Ok(())
}

fn decode_metric_proto(mut data: &[u8]) -> Result<DecodedMetric> {
    let mut name = String::new();
    let mut description = String::new();
    let mut unit = String::new();
    let mut kind = DecodedKind::Gauge(Vec::new());
    while !data.is_empty() {
        let (tag, next) = read_varint(data).ok_or_else(|| Error::new("invalid metric tag"))?;
        data = next;
        match (tag >> 3, tag & 7) {
            (1, 2) => {
                let (b, next) = read_len_delimited(data).ok_or_else(|| Error::new("name"))?;
                data = next;
                name = String::from_utf8_lossy(b).into_owned();
            }
            (2, 2) => {
                let (b, next) = read_len_delimited(data).ok_or_else(|| Error::new("desc"))?;
                data = next;
                description = String::from_utf8_lossy(b).into_owned();
            }
            (3, 2) => {
                let (b, next) = read_len_delimited(data).ok_or_else(|| Error::new("unit"))?;
                data = next;
                unit = String::from_utf8_lossy(b).into_owned();
            }
            (5, 2) => {
                let (mut g, next) = read_len_delimited(data).ok_or_else(|| Error::new("gauge"))?;
                data = next;
                let mut pts = Vec::new();
                while !g.is_empty() {
                    let (gtag, gnext) = read_varint(g).ok_or_else(|| Error::new("gtag"))?;
                    g = gnext;
                    if (gtag >> 3, gtag & 7) == (1, 2) {
                        let (pt, gnext) = read_len_delimited(g).ok_or_else(|| Error::new("pt"))?;
                        g = gnext;
                        pts.push(decode_number_pt(pt)?);
                    } else {
                        g = skip_proto_field(g, gtag & 7).ok_or_else(|| Error::new("gskip"))?;
                    }
                }
                kind = DecodedKind::Gauge(pts);
            }
            (7, 2) => {
                let (mut s, next) = read_len_delimited(data).ok_or_else(|| Error::new("sum"))?;
                data = next;
                let mut pts = Vec::new();
                let mut temporality = 0;
                let mut monotonic = false;
                while !s.is_empty() {
                    let (stag, snext) = read_varint(s).ok_or_else(|| Error::new("stag"))?;
                    s = snext;
                    match (stag >> 3, stag & 7) {
                        (1, 2) => {
                            let (pt, snext) =
                                read_len_delimited(s).ok_or_else(|| Error::new("pt"))?;
                            s = snext;
                            pts.push(decode_number_pt(pt)?);
                        }
                        (2, 0) => {
                            let (v, snext) = read_varint(s).ok_or_else(|| Error::new("temp"))?;
                            s = snext;
                            temporality = v;
                        }
                        (3, 0) => {
                            let (v, snext) = read_varint(s).ok_or_else(|| Error::new("mono"))?;
                            s = snext;
                            monotonic = v != 0;
                        }
                        (_, w) => {
                            s = skip_proto_field(s, w).ok_or_else(|| Error::new("sskip"))?;
                        }
                    }
                }
                kind = DecodedKind::Sum {
                    temporality,
                    monotonic,
                    points: pts,
                };
            }
            (9, 2) => {
                let (mut h, next) = read_len_delimited(data).ok_or_else(|| Error::new("hist"))?;
                data = next;
                let mut pts = Vec::new();
                let mut temporality = 0;
                while !h.is_empty() {
                    let (htag, hnext) = read_varint(h).ok_or_else(|| Error::new("htag"))?;
                    h = hnext;
                    match (htag >> 3, htag & 7) {
                        (1, 2) => {
                            let (pt, hnext) =
                                read_len_delimited(h).ok_or_else(|| Error::new("hpt"))?;
                            h = hnext;
                            pts.push(decode_hist_pt(pt)?);
                        }
                        (2, 0) => {
                            let (v, hnext) = read_varint(h).ok_or_else(|| Error::new("htemp"))?;
                            h = hnext;
                            temporality = v;
                        }
                        (_, w) => {
                            h = skip_proto_field(h, w).ok_or_else(|| Error::new("hskip"))?;
                        }
                    }
                }
                kind = DecodedKind::Histogram {
                    temporality,
                    points: pts,
                };
            }
            (_, w) => {
                data = skip_proto_field(data, w).ok_or_else(|| Error::new("mskip"))?;
            }
        }
    }
    Ok(DecodedMetric {
        name,
        description,
        unit,
        kind,
    })
}

fn decode_number_pt(mut data: &[u8]) -> Result<DecodedNumberPoint> {
    let mut attributes = Vec::new();
    let mut start_time_unix_nano = 0;
    let mut time_unix_nano = 0;
    let mut value = 0.0;
    while !data.is_empty() {
        let (tag, next) = read_varint(data).ok_or_else(|| Error::new("npt tag"))?;
        data = next;
        match (tag >> 3, tag & 7) {
            (7, 2) => {
                let (kv, next) = read_len_delimited(data).ok_or_else(|| Error::new("npt kv"))?;
                data = next;
                attributes.push(decode_kv(kv)?);
            }
            (2, 1) if data.len() >= 8 => {
                start_time_unix_nano = u64::from_le_bytes(data[..8].try_into().unwrap());
                data = &data[8..];
            }
            (3, 1) if data.len() >= 8 => {
                time_unix_nano = u64::from_le_bytes(data[..8].try_into().unwrap());
                data = &data[8..];
            }
            (4, 1) if data.len() >= 8 => {
                value = f64::from_le_bytes(data[..8].try_into().unwrap());
                data = &data[8..];
            }
            (6, 1) if data.len() >= 8 => {
                value = i64::from_le_bytes(data[..8].try_into().unwrap()) as f64;
                data = &data[8..];
            }
            (_, w) => {
                data = skip_proto_field(data, w).ok_or_else(|| Error::new("npt skip"))?;
            }
        }
    }
    Ok(DecodedNumberPoint {
        attributes,
        start_time_unix_nano,
        time_unix_nano,
        value,
    })
}

fn decode_hist_pt(mut data: &[u8]) -> Result<DecodedHistogramPoint> {
    let mut attributes = Vec::new();
    let mut start_time_unix_nano = 0;
    let mut time_unix_nano = 0;
    let mut count = 0;
    let mut sum = None;
    let mut bucket_counts = Vec::new();
    let mut explicit_bounds = Vec::new();
    let mut min = None;
    let mut max = None;
    while !data.is_empty() {
        let (tag, next) = read_varint(data).ok_or_else(|| Error::new("hpt tag"))?;
        data = next;
        match (tag >> 3, tag & 7) {
            (9, 2) => {
                let (kv, next) = read_len_delimited(data).ok_or_else(|| Error::new("hpt kv"))?;
                data = next;
                attributes.push(decode_kv(kv)?);
            }
            (2, 1) if data.len() >= 8 => {
                start_time_unix_nano = u64::from_le_bytes(data[..8].try_into().unwrap());
                data = &data[8..];
            }
            (3, 1) if data.len() >= 8 => {
                time_unix_nano = u64::from_le_bytes(data[..8].try_into().unwrap());
                data = &data[8..];
            }
            (4, 1) if data.len() >= 8 => {
                count = u64::from_le_bytes(data[..8].try_into().unwrap());
                data = &data[8..];
            }
            (5, 1) if data.len() >= 8 => {
                sum = Some(f64::from_le_bytes(data[..8].try_into().unwrap()));
                data = &data[8..];
            }
            (6, 2) => {
                let (packed, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("hpt counts"))?;
                data = next;
                for chunk in packed.chunks_exact(8) {
                    bucket_counts.push(u64::from_le_bytes(chunk.try_into().unwrap()));
                }
            }
            (6, 1) if data.len() >= 8 => {
                bucket_counts.push(u64::from_le_bytes(data[..8].try_into().unwrap()));
                data = &data[8..];
            }
            (7, 2) => {
                let (packed, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("hpt bounds"))?;
                data = next;
                for chunk in packed.chunks_exact(8) {
                    explicit_bounds.push(f64::from_le_bytes(chunk.try_into().unwrap()));
                }
            }
            (7, 1) if data.len() >= 8 => {
                explicit_bounds.push(f64::from_le_bytes(data[..8].try_into().unwrap()));
                data = &data[8..];
            }
            (11, 1) if data.len() >= 8 => {
                min = Some(f64::from_le_bytes(data[..8].try_into().unwrap()));
                data = &data[8..];
            }
            (12, 1) if data.len() >= 8 => {
                max = Some(f64::from_le_bytes(data[..8].try_into().unwrap()));
                data = &data[8..];
            }
            (_, w) => {
                data = skip_proto_field(data, w).ok_or_else(|| Error::new("hpt skip"))?;
            }
        }
    }
    Ok(DecodedHistogramPoint {
        attributes,
        start_time_unix_nano,
        time_unix_nano,
        count,
        sum,
        bucket_counts,
        explicit_bounds,
        min,
        max,
    })
}

fn decode_kv(mut data: &[u8]) -> Result<(String, String)> {
    let mut key = String::new();
    let mut val = String::new();
    while !data.is_empty() {
        let (tag, next) = read_varint(data).ok_or_else(|| Error::new("kv tag"))?;
        data = next;
        match (tag >> 3, tag & 7) {
            (1, 2) => {
                let (b, next) = read_len_delimited(data).ok_or_else(|| Error::new("kv key"))?;
                data = next;
                key = String::from_utf8_lossy(b).into_owned();
            }
            (2, 2) => {
                let (mut any, next) =
                    read_len_delimited(data).ok_or_else(|| Error::new("kv val"))?;
                data = next;
                while !any.is_empty() {
                    let (atag, anext) = read_varint(any).ok_or_else(|| Error::new("any tag"))?;
                    any = anext;
                    match (atag >> 3, atag & 7) {
                        (1, 2) => {
                            let (b, anext) =
                                read_len_delimited(any).ok_or_else(|| Error::new("any str"))?;
                            any = anext;
                            val = String::from_utf8_lossy(b).into_owned();
                        }
                        (_, w) => {
                            any = skip_proto_field(any, w).ok_or_else(|| Error::new("any skip"))?;
                        }
                    }
                }
            }
            (_, w) => {
                data = skip_proto_field(data, w).ok_or_else(|| Error::new("kv skip"))?;
            }
        }
    }
    Ok((key, val))
}

#[derive(Debug)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    fn get(&self, key: &str) -> Option<&JsonVal> {
        let JsonVal::Obj(entries) = self else {
            return None;
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn get_arr(&self, key: &str) -> Option<&[JsonVal]> {
        match self.get(key)? {
            JsonVal::Arr(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            JsonVal::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.as_u64()
    }

    fn get_i64(&self, key: &str) -> Option<i64> {
        self.get(key)?.as_i64()
    }

    fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key)?.as_f64()
    }

    fn get_temporality(&self, key: &str) -> u64 {
        let Some(v) = self.get(key) else {
            return 0;
        };
        match v {
            JsonVal::Num(n) => n.parse::<u64>().unwrap_or(0),
            JsonVal::Str(s) => match s.as_str() {
                "AGGREGATION_TEMPORALITY_DELTA" | "1" => 1,
                "AGGREGATION_TEMPORALITY_CUMULATIVE" | "2" => 2,
                _ => 0,
            },
            _ => 0,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            JsonVal::Num(s) | JsonVal::Str(s) => s.parse::<u64>().ok(),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            JsonVal::Num(s) | JsonVal::Str(s) => s.parse::<i64>().ok(),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            JsonVal::Num(s) | JsonVal::Str(s) => s.parse::<f64>().ok(),
            _ => None,
        }
    }
}

fn parse_json(text: &str) -> Option<JsonVal> {
    let bytes = text.as_bytes();
    let (val, rest) = parse_json_val(bytes, 0)?;
    let end = skip_ws(bytes, rest);
    (end == bytes.len()).then_some(val)
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn parse_json_val(bytes: &[u8], pos: usize) -> Option<(JsonVal, usize)> {
    let i = skip_ws(bytes, pos);
    let &b = bytes.get(i)?;
    match b {
        b'{' => parse_json_obj(bytes, i + 1),
        b'[' => parse_json_arr(bytes, i + 1),
        b'"' => {
            let (s, next) = parse_json_str(bytes, i + 1)?;
            Some((JsonVal::Str(s), next))
        }
        b't' if bytes.get(i..i + 4) == Some(b"true") => Some((JsonVal::Bool(true), i + 4)),
        b'f' if bytes.get(i..i + 5) == Some(b"false") => Some((JsonVal::Bool(false), i + 5)),
        b'n' if bytes.get(i..i + 4) == Some(b"null") => Some((JsonVal::Null, i + 4)),
        b'-' | b'0'..=b'9' => {
            let mut end = i;
            while end < bytes.len()
                && matches!(bytes[end], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
            {
                end += 1;
            }
            let s = std::str::from_utf8(&bytes[i..end]).ok()?.to_string();
            Some((JsonVal::Num(s), end))
        }
        _ => None,
    }
}

fn parse_json_obj(bytes: &[u8], mut i: usize) -> Option<(JsonVal, usize)> {
    let mut entries = Vec::new();
    i = skip_ws(bytes, i);
    if bytes.get(i) == Some(&b'}') {
        return Some((JsonVal::Obj(entries), i + 1));
    }
    loop {
        i = skip_ws(bytes, i);
        if bytes.get(i) != Some(&b'"') {
            return None;
        }
        let (key, next) = parse_json_str(bytes, i + 1)?;
        i = skip_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        let (val, next) = parse_json_val(bytes, i + 1)?;
        entries.push((key, val));
        i = skip_ws(bytes, next);
        match bytes.get(i)? {
            b',' => i += 1,
            b'}' => return Some((JsonVal::Obj(entries), i + 1)),
            _ => return None,
        }
    }
}

fn parse_json_arr(bytes: &[u8], mut i: usize) -> Option<(JsonVal, usize)> {
    let mut items = Vec::new();
    i = skip_ws(bytes, i);
    if bytes.get(i) == Some(&b']') {
        return Some((JsonVal::Arr(items), i + 1));
    }
    loop {
        let (val, next) = parse_json_val(bytes, i)?;
        items.push(val);
        i = skip_ws(bytes, next);
        match bytes.get(i)? {
            b',' => i += 1,
            b']' => return Some((JsonVal::Arr(items), i + 1)),
            _ => return None,
        }
    }
}

fn parse_json_str(bytes: &[u8], mut i: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if b == b'"' {
            return Some((out, i));
        }
        if b == b'\\' {
            let &esc = bytes.get(i)?;
            i += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex = std::str::from_utf8(bytes.get(i..i + 4)?).ok()?;
                    let code = u32::from_str_radix(hex, 16).ok()?;
                    out.push(char::from_u32(code)?);
                    i += 4;
                }
                _ => return None,
            }
        } else {
            // Copy up to the next quote or escape at once, to stay linear.
            let start = i - 1;
            while i < bytes.len() && !matches!(bytes[i], b'"' | b'\\') {
                i += 1;
            }
            out.push_str(std::str::from_utf8(&bytes[start..i]).ok()?);
        }
    }
    None
}

fn grpc_status(headers: &[(String, String)]) -> Result<()> {
    let http_status = headers
        .iter()
        .find(|(name, _)| name == ":status")
        .map(|(_, value)| value.as_str());
    let Some(status) = grpc_status_value(headers) else {
        if let Some(code) = http_status {
            if code != "200" {
                check_status_text(code)?;
                let msg = format!("OTLP export returned HTTP {code}");
                if matches!(code, "429" | "502" | "503" | "504") {
                    return Err(Error::new(msg));
                }
                return Err(Error::terminal(msg));
            }
        }
        return Err(Error::new("OTLP response omitted grpc-status"));
    };
    if status == "0" {
        return Ok(());
    }
    check_status_text(status)?;
    let message = format!("OTLP export returned grpc-status {status}");
    // OTLP retryable gRPC status codes:
    // 1 CANCELLED, 4 DEADLINE_EXCEEDED, 8 RESOURCE_EXHAUSTED,
    // 10 ABORTED, 11 OUT_OF_RANGE, 14 UNAVAILABLE, 15 DATA_LOSS.
    if matches!(status, "1" | "4" | "8" | "10" | "11" | "14" | "15") {
        Err(Error::new(message))
    } else {
        Err(Error::terminal(message))
    }
}

/// The status is printed, so it must not carry text chosen by the collector.
fn check_status_text(status: &str) -> Result<()> {
    if (1..=3).contains(&status.len()) && status.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(());
    }
    Err(Error::new("OTLP collector sent an invalid status"))
}

fn grpc_status_value(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .rev()
        .find(|(name, _)| name == "grpc-status")
        .map(|(_, value)| value.as_str())
}

fn handle<S: Read + Write>(stream: &mut S) -> Result<Captured> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut preface = [0_u8; 24];
    read_exact(stream, &mut preface, deadline)?;
    if preface != PREFACE {
        return Err(Error::new("OTLP client preface was invalid"));
    }
    let mut hpack = HpackDecoder::new(MAX_DYNAMIC_TABLE);
    let mut headers = Vec::new();
    let mut body = Vec::new();
    let mut stream_id = 1_u32;
    let mut finished = false;
    while !finished {
        let frame = read_frame(stream, deadline)?;
        match frame.kind {
            4 if frame.flags & 1 == 0 => {
                write_frame(stream, 4, 0, 0, &settings_payload(), deadline)?;
                write_frame(stream, 4, 1, 0, &[], deadline)?;
                write_frame(stream, 8, 0, 0, &WINDOW.to_be_bytes(), deadline)?;
            }
            1 => {
                if frame.stream_id != 0 {
                    stream_id = frame.stream_id;
                }
                let end_stream = frame.flags & 0x01 != 0;
                let mut end_headers = frame.flags & 0x04 != 0;
                let frag = strip_headers_padding_and_priority(&frame.payload, frame.flags)?;
                let mut block = frag.to_vec();
                while !end_headers {
                    let cont = read_frame(stream, deadline)?;
                    if cont.kind != 9 || cont.stream_id != frame.stream_id {
                        return Err(Error::new("invalid CONTINUATION from client"));
                    }
                    block.extend_from_slice(&cont.payload);
                    end_headers = cont.flags & 0x04 != 0;
                }
                headers.extend(hpack.decode(&block)?);
                if end_stream {
                    finished = true;
                }
            }
            0 => {
                if frame.stream_id != 0 {
                    stream_id = frame.stream_id;
                }
                let data = strip_data_padding(&frame.payload, frame.flags)?;
                body.extend_from_slice(data);
                if !data.is_empty() {
                    let inc = (data.len() as u32).to_be_bytes();
                    write_frame(stream, 8, 0, 0, &inc, deadline)?;
                    write_frame(stream, 8, 0, stream_id, &inc, deadline)?;
                }
                if frame.flags & 1 != 0 {
                    finished = true;
                }
            }
            6 if frame.flags & 1 == 0 && frame.payload.len() == 8 => {
                write_frame(stream, 6, 1, 0, &frame.payload, deadline)?;
            }
            _ => {}
        }
    }
    let mut response = literal(":status", "200");
    response.extend(literal("content-type", "application/grpc"));
    write_headers_block(stream, stream_id, &response, false, MAX_FRAME, deadline)?;
    write_frame(stream, 0, 0, stream_id, &[0, 0, 0, 0, 0], deadline)?;
    let trailers = literal("grpc-status", "0");
    write_headers_block(stream, stream_id, &trailers, true, MAX_FRAME, deadline)?;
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

fn check_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(Error::new("OTLP export timed out"));
    }
    Ok(())
}

fn map_io_write_err(err: std::io::Error) -> Error {
    if err.kind() == std::io::ErrorKind::TimedOut || err.kind() == std::io::ErrorKind::WouldBlock {
        Error::new("OTLP export timed out")
    } else {
        Error::new("cannot write OTLP request")
    }
}

fn write_frame<W: Write>(
    stream: &mut W,
    kind: u8,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
    deadline: Instant,
) -> Result<()> {
    check_deadline(deadline)?;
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
    stream.write_all(&head).map_err(map_io_write_err)?;
    stream.write_all(payload).map_err(map_io_write_err)?;
    Ok(())
}

fn write_headers_block<W: Write>(
    stream: &mut W,
    stream_id: u32,
    block: &[u8],
    end_stream: bool,
    max_frame: usize,
    deadline: Instant,
) -> Result<()> {
    if block.is_empty() && !end_stream {
        return Ok(());
    }
    let chunk_limit = max_frame.max(1);
    let mut offset = 0;
    let mut first = true;
    loop {
        let end = (offset + chunk_limit).min(block.len());
        let last = end == block.len();
        let frame_kind = if first { 1 } else { 9 };
        let mut flags = 0_u8;
        if last {
            flags |= 0x04;
        }
        if first && end_stream {
            flags |= 0x01;
        }
        write_frame(
            stream,
            frame_kind,
            flags,
            stream_id,
            &block[offset..end],
            deadline,
        )?;
        if last {
            break;
        }
        offset = end;
        first = false;
    }
    Ok(())
}

fn read_frame<R: Read>(stream: &mut R, deadline: Instant) -> Result<Frame> {
    let mut head = [0_u8; 9];
    read_exact(stream, &mut head, deadline)?;
    let length = (u32::from(head[0]) << 16) | (u32::from(head[1]) << 8) | u32::from(head[2]);
    if length > MAX_FRAME_READ {
        return Err(Error::new("OTLP frame is too large"));
    }
    let mut payload = vec![0_u8; length as usize];
    read_exact(stream, &mut payload, deadline)?;
    let stream_id = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7fff_ffff;
    Ok(Frame {
        kind: head[3],
        flags: head[4],
        stream_id,
        payload,
    })
}

fn read_exact<R: Read>(stream: &mut R, buf: &mut [u8], deadline: Instant) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        check_deadline(deadline)?;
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

struct HpackDecoder {
    dynamic: VecDeque<(String, String)>,
    max_size: usize,
    hard_limit: usize,
    current_size: usize,
}

impl HpackDecoder {
    fn new(hard_limit: usize) -> Self {
        Self {
            dynamic: VecDeque::new(),
            max_size: hard_limit,
            hard_limit,
            current_size: 0,
        }
    }

    fn decode(&mut self, mut data: &[u8]) -> Result<Vec<(String, String)>> {
        if data.len() > MAX_HEADER_BLOCK {
            return Err(Error::new("OTLP HPACK block is too large"));
        }
        let mut headers = Vec::new();
        let mut saw_field = false;
        while !data.is_empty() {
            let first = data[0];
            if first & 0x80 != 0 {
                saw_field = true;
                let (index, rest) =
                    decode_int(data, 7).ok_or_else(|| Error::new("invalid HPACK indexed field"))?;
                if index == 0 {
                    return Err(Error::new("invalid HPACK index 0"));
                }
                let entry = self
                    .get_index(index)
                    .ok_or_else(|| Error::new("HPACK index out of bounds"))?;
                headers.push(entry);
                data = rest;
            } else if first & 0xc0 == 0x40 {
                saw_field = true;
                let (index, rest) =
                    decode_int(data, 6).ok_or_else(|| Error::new("invalid HPACK literal index"))?;
                let (name, rest) = if index == 0 {
                    decode_string(rest).ok_or_else(|| Error::new("invalid HPACK header name"))?
                } else {
                    let (n, _) = self
                        .get_index(index)
                        .ok_or_else(|| Error::new("HPACK name index out of bounds"))?;
                    (n, rest)
                };
                let (value, rest) =
                    decode_string(rest).ok_or_else(|| Error::new("invalid HPACK header value"))?;
                self.insert(name.clone(), value.clone());
                headers.push((name, value));
                data = rest;
            } else if first & 0xe0 == 0x20 {
                if saw_field {
                    return Err(Error::new("HPACK table size update after header field"));
                }
                let (new_max, rest) =
                    decode_int(data, 5).ok_or_else(|| Error::new("invalid HPACK size update"))?;
                if new_max > self.hard_limit {
                    return Err(Error::new("HPACK table size update exceeds limit"));
                }
                self.max_size = new_max;
                self.evict_to(self.max_size);
                data = rest;
            } else {
                saw_field = true;
                let (index, rest) =
                    decode_int(data, 4).ok_or_else(|| Error::new("invalid HPACK literal"))?;
                let (name, rest) = if index == 0 {
                    decode_string(rest).ok_or_else(|| Error::new("invalid HPACK header name"))?
                } else {
                    let (n, _) = self
                        .get_index(index)
                        .ok_or_else(|| Error::new("HPACK name index out of bounds"))?;
                    (n, rest)
                };
                let (value, rest) =
                    decode_string(rest).ok_or_else(|| Error::new("invalid HPACK header value"))?;
                headers.push((name, value));
                data = rest;
            }
            if headers.len() > MAX_HEADERS {
                return Err(Error::new("OTLP response has too many headers"));
            }
        }
        Ok(headers)
    }

    fn get_index(&self, index: usize) -> Option<(String, String)> {
        if index == 0 {
            return None;
        }
        if index <= STATIC_TABLE.len() {
            let (k, v) = STATIC_TABLE[index - 1];
            return Some((k.to_string(), v.to_string()));
        }
        let dyn_idx = index - STATIC_TABLE.len() - 1;
        self.dynamic.get(dyn_idx).cloned()
    }

    fn insert(&mut self, name: String, value: String) {
        let entry_size = name.len().saturating_add(value.len()).saturating_add(32);
        if entry_size > self.max_size {
            self.dynamic.clear();
            self.current_size = 0;
            return;
        }
        self.evict_to(self.max_size - entry_size);
        self.current_size += entry_size;
        self.dynamic.push_front((name, value));
    }

    fn evict_to(&mut self, target: usize) {
        while self.current_size > target {
            let Some((k, v)) = self.dynamic.pop_back() else {
                self.current_size = 0;
                break;
            };
            let sz = k.len().saturating_add(v.len()).saturating_add(32);
            self.current_size = self.current_size.saturating_sub(sz);
        }
    }
}

fn decode_string(data: &[u8]) -> Option<(String, &[u8])> {
    let (&first, _) = data.split_first()?;
    let huffman = first & 0x80 != 0;
    let (length, rest) = decode_int(data, 7)?;
    if length > MAX_HEADER_BLOCK || rest.len() < length {
        return None;
    }
    let (bytes, rest) = rest.split_at(length);
    let raw = if huffman {
        decode_huffman(bytes)?
    } else {
        bytes.to_vec()
    };
    let s = String::from_utf8(raw).ok()?;
    Some((s, rest))
}

fn decode_int(data: &[u8], prefix: u8) -> Option<(usize, &[u8])> {
    let max = (1_usize << prefix) - 1;
    let (first, mut rest) = data.split_first()?;
    let mut value = usize::from(first & (max as u8));
    if value < max {
        return Some((value, rest));
    }
    let mut shift = 0_u32;
    loop {
        let (byte, next) = rest.split_first()?;
        rest = next;
        let add = usize::from(byte & 0x7f).checked_shl(shift)?;
        value = value.checked_add(add)?;
        if byte & 0x80 == 0 {
            return Some((value, rest));
        }
        shift += 7;
        if shift > 28 {
            return None;
        }
    }
}

fn decode_huffman(data: &[u8]) -> Option<Vec<u8>> {
    let mut first_code = [0_u32; 31];
    let mut count = [0_u32; 31];
    let mut syms_by_len = [[0_u16; 32]; 31];
    for (sym, &len) in HUFFMAN_LENS.iter().enumerate() {
        let l = usize::from(len);
        let idx = count[l] as usize;
        syms_by_len[l][idx] = sym as u16;
        count[l] += 1;
    }
    let mut code = 0_u32;
    let mut prev_len = 5_usize;
    for l in 5..=30 {
        code <<= l - prev_len;
        prev_len = l;
        first_code[l] = code;
        code += count[l];
    }

    let mut out = Vec::with_capacity(data.len());
    let mut cur = 0_u32;
    let mut cur_len = 0_usize;
    for &byte in data {
        for shift in (0..8).rev() {
            let bit = u32::from((byte >> shift) & 1);
            cur = (cur << 1) | bit;
            cur_len += 1;
            if cur_len > 30 {
                return None;
            }
            if cur_len >= 5 && count[cur_len] > 0 && cur >= first_code[cur_len] {
                let idx = cur - first_code[cur_len];
                if idx < count[cur_len] {
                    let sym = syms_by_len[cur_len][idx as usize];
                    if sym == 256 {
                        return None;
                    }
                    out.push(sym as u8);
                    cur = 0;
                    cur_len = 0;
                }
            }
        }
    }
    if cur_len > 7 {
        return None;
    }
    if cur_len > 0 && cur != (1_u32 << cur_len) - 1 {
        return None;
    }
    Some(out)
}

const STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

const HUFFMAN_LENS: [u8; 257] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, 5, 5,
    5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6,
    6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22,
    23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, 22,
    21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, 23, 22, 23, 23, 20,
    22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, 19,
    21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22,
    22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26, 30,
];

impl Captured {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn permanent_grpc_status_is_terminal_and_missing_status_fails() {
        for code in ["1", "4", "8", "10", "11", "14", "15"] {
            let retryable = grpc_status(&[
                (":status".to_string(), "200".to_string()),
                ("grpc-status".to_string(), code.to_string()),
            ])
            .unwrap_err();
            assert!(
                retryable.retryable(),
                "expected code {code} to be retryable"
            );
        }

        for code in ["2", "3", "5", "6", "7", "9", "12", "13", "16"] {
            let terminal = grpc_status(&[
                (":status".to_string(), "200".to_string()),
                ("grpc-status".to_string(), code.to_string()),
            ])
            .unwrap_err();
            assert!(!terminal.retryable(), "expected code {code} to be terminal");
        }

        let missing = grpc_status(&[(":status".to_string(), "200".to_string())]);
        assert!(missing.is_err());
    }

    #[test]
    fn status_zero_without_a_message_is_not_an_accepted_batch() {
        let headers = [
            (":status".to_string(), "200".to_string()),
            ("grpc-status".to_string(), "0".to_string()),
        ];
        let err = finish_response(&headers, &[]).unwrap_err();
        assert!(err.retryable());
        assert_eq!(err.rejected(), 0);
        finish_response(&headers, &[0; 5]).unwrap();
    }

    #[test]
    fn a_status_with_other_text_is_not_printed() {
        for name in [":status", "grpc-status"] {
            for value in ["7\nzvm-agent: forged", "", "1234", "\u{0663}"] {
                let err = grpc_status(&[(name.to_string(), value.to_string())]).unwrap_err();
                assert_eq!(err.to_string(), "OTLP collector sent an invalid status");
            }
        }
    }

    /// Answer after 65,535 bytes, while the sender waits for more credit.
    fn answer_early(status: &'static str) -> Error {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut stream, _) = listener.accept().unwrap();
            let mut preface = [0_u8; 24];
            read_exact(&mut stream, &mut preface, deadline).unwrap();
            write_frame(&mut stream, 4, 0, 0, &[], deadline).unwrap();
            let mut received = 0;
            while received < INITIAL_SEND_WINDOW as usize {
                let frame = read_frame(&mut stream, deadline).unwrap();
                if frame.kind == 0 {
                    received += frame.payload.len();
                }
            }
            let head = literal(":status", "200");
            write_frame(&mut stream, 1, 0x04, 1, &head, deadline).unwrap();
            write_frame(&mut stream, 0, 0, 1, &[0; 5], deadline).unwrap();
            let trailers = literal("grpc-status", status);
            write_frame(&mut stream, 1, 0x05, 1, &trailers, deadline).unwrap();
            stream
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let payload = vec![0_u8; 100_000];
        let err = exchange(&mut client, "localhost:4317", "http", &[], &payload).unwrap_err();
        drop(server.join().unwrap());
        err
    }

    #[test]
    fn an_answer_before_the_whole_batch_is_not_a_delivery() {
        let early = answer_early("0");
        assert!(early.retryable(), "{early}");
        assert!(early.to_string().contains("before the whole batch"));
        let refused = answer_early("7");
        assert!(!refused.retryable(), "{refused}");
    }

    #[test]
    fn json_strings_parse_in_linear_time_and_keep_their_text() {
        let Some(JsonVal::Str(text)) = parse_json(r#""a\"é\\ü\u0041€""#) else {
            panic!("string did not parse");
        };
        assert_eq!(text, "a\"é\\üA€");
        // Quadratic parsing of this document takes minutes.
        let long = format!("[\"{}\"]", "é".repeat(2_000_000));
        let started = Instant::now();
        assert!(parse_json(&long).is_some());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn indexed_status_and_huffman_grpc_status_decode_across_continuation() {
        // Verify RFC 7541 Appendix C.4.1 / C.6.1 Huffman vectors first.
        assert_eq!(
            decode_huffman(&[
                0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff
            ])
            .as_deref(),
            Some(b"www.example.com".as_slice())
        );
        assert_eq!(
            decode_huffman(&[0x9a, 0xca, 0xc8, 0xb2, 0x12, 0x34, 0xda, 0x8f]).as_deref(),
            Some(b"grpc-status".as_slice())
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut preface = [0_u8; 24];
            read_exact(&mut stream, &mut preface, deadline).unwrap();
            loop {
                let frame = read_frame(&mut stream, deadline).unwrap();
                match frame.kind {
                    4 if frame.flags & 1 == 0 => {
                        write_frame(&mut stream, 4, 0, 0, &[], deadline).unwrap();
                        write_frame(&mut stream, 4, 1, 0, &[], deadline).unwrap();
                    }
                    0 if frame.flags & 1 != 0 => break,
                    _ => {}
                }
            }
            // 0x88 is static table index 8 (:status = 200).
            // Follow with incremental indexing (0x40) of custom-key = custom-value
            // (RFC 7541 C.4.1: 0x40, 0x88, 0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xa9, 0x7d, 0x7f,
            //  0x89, 0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xb8, 0xe8, 0xb4, 0xbf)
            // and then reference dynamic table index 62 (0xbe) in the trailer block
            // along with Huffman("grpc-status") = 9a ca c8 b2 12 34 da 8f and value "3".
            let initial_headers: &[u8] = &[
                0x88, 0x40, 0x88, 0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xa9, 0x7d, 0x7f, 0x89, 0x25, 0xa8,
                0x49, 0xe9, 0x5b, 0xb8, 0xe8, 0xb4, 0xbf,
            ];
            write_frame(&mut stream, 1, 0x04, 1, initial_headers, deadline).unwrap();

            let huff_name: &[u8] = &[0x88, 0x9a, 0xca, 0xc8, 0xb2, 0x12, 0x34, 0xda, 0x8f];
            let mut trailer = vec![0xbe, 0x00];
            trailer.extend_from_slice(huff_name);
            trailer.extend_from_slice(&[0x01, b'3']);
            // Send trailer HEADERS with END_STREAM (0x01) but NOT END_HEADERS (0x04), split in two
            write_frame(&mut stream, 1, 0x01, 1, &trailer[..5], deadline).unwrap();
            write_frame(&mut stream, 9, 0x04, 1, &trailer[5..], deadline).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let err = exchange(&mut client, "localhost:4317", "http", &[], b"")
            .expect_err("expected grpc-status 3 to fail");
        assert!(!err.retryable(), "expected terminal error, got {err}");
        server.join().unwrap();
    }

    #[test]
    fn partial_success_in_grpc_response_data_frame_reports_rejected_points() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut preface = [0_u8; 24];
            read_exact(&mut stream, &mut preface, deadline).unwrap();
            loop {
                let frame = read_frame(&mut stream, deadline).unwrap();
                match frame.kind {
                    4 if frame.flags & 1 == 0 => {
                        write_frame(&mut stream, 4, 0, 0, &[], deadline).unwrap();
                        write_frame(&mut stream, 4, 1, 0, &[], deadline).unwrap();
                    }
                    0 if frame.flags & 1 != 0 => break,
                    _ => {}
                }
            }
            let headers = literal(":status", "200");
            write_frame(&mut stream, 1, 0x04, 1, &headers, deadline).unwrap();
            // ExportMetricsServiceResponse: field 1 (partial_success, wire type 2),
            // inside: field 1 (rejected_data_points = 3, wire type 0: tag 0x08, varint 0x03).
            let proto = [0x0a, 0x02, 0x08, 0x03];
            let mut grpc_data = vec![0, 0, 0, 0, proto.len() as u8];
            grpc_data.extend_from_slice(&proto);
            write_frame(&mut stream, 0, 0x00, 1, &grpc_data, deadline).unwrap();
            let trailers = literal("grpc-status", "0");
            write_frame(&mut stream, 1, 0x05, 1, &trailers, deadline).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let err = exchange(&mut client, "localhost:4317", "http", &[], b"")
            .expect_err("expected partial rejection to return Err");
        assert_eq!(err.rejected(), 3);
        assert!(!err.retryable());
        server.join().unwrap();
    }

    #[test]
    fn large_grpc_payload_respects_initial_65535_flow_control_window() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut preface = [0_u8; 24];
            read_exact(&mut stream, &mut preface, deadline).unwrap();
            let mut received_data = 0_usize;
            let mut window_updated = false;
            loop {
                let frame = read_frame(&mut stream, deadline).unwrap();
                match frame.kind {
                    4 if frame.flags & 1 == 0 => {
                        write_frame(&mut stream, 4, 0, 0, &[], deadline).unwrap();
                        write_frame(&mut stream, 4, 1, 0, &[], deadline).unwrap();
                    }
                    0 => {
                        received_data += frame.payload.len();
                        if !window_updated {
                            assert!(
                                received_data <= 65_535,
                                "client sent {received_data} bytes before WINDOW_UPDATE"
                            );
                        }
                        if received_data == 65_535 && !window_updated {
                            window_updated = true;
                            let inc = 65_535_u32.to_be_bytes();
                            write_frame(&mut stream, 8, 0, 0, &inc, deadline).unwrap();
                            write_frame(&mut stream, 8, 0, 1, &inc, deadline).unwrap();
                        }
                        if frame.flags & 1 != 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert!(window_updated, "expected client to pause at 65535 window");
            let headers = literal(":status", "200");
            write_frame(&mut stream, 1, 0x04, 1, &headers, deadline).unwrap();
            write_frame(&mut stream, 0, 0x00, 1, &[0; 5], deadline).unwrap();
            let trailers = literal("grpc-status", "0");
            write_frame(&mut stream, 1, 0x05, 1, &trailers, deadline).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let payload = vec![b'x'; 80_000];
        exchange(&mut client, "localhost:4317", "http", &[], &payload).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn slow_grpc_frame_io_honors_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut preface = [0_u8; 24];
            let _ = stream.read_exact(&mut preface);
            // Send SETTINGS frame one byte every 100ms so individual reads succeed
            // within the per-read timeout while exceeding the overall 350ms deadline.
            let settings_frame = [0, 0, 0, 4, 0, 0, 0, 0, 0];
            for byte in settings_frame {
                thread::sleep(Duration::from_millis(100));
                if stream.write_all(&[byte]).is_err() {
                    break;
                }
            }
        });
        let start = Instant::now();
        let res = crate::otlp::post_export(
            &crate::otlp::ExportTarget {
                endpoint: format!("http://127.0.0.1:{port}"),
                timeout: Duration::from_millis(350),
                headers: Vec::new(),
                ca: None,
                protocol: crate::otlp::Protocol::Grpc,
            },
            "{}",
        );
        assert!(res.is_err());
        assert!(
            start.elapsed() < Duration::from_millis(850),
            "slow gRPC frame I/O exceeded deadline: {:?}",
            start.elapsed()
        );
        let _ = server.join();
    }

    #[test]
    fn message_from_json_encodes_non_empty_gauge_data_points_without_raw_json_attribute() {
        let sample = r#"{"resourceMetrics":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"zvm-agent"}}]},"scopeMetrics":[{"scope":{"name":"zvm-agent","version":"0.1.0"},"metrics":[{"name":"zvm.monitor.system.cpu.count","description":"Count","unit":"{cpu}","gauge":{"dataPoints":[{"attributes":[{"key":"cpu","value":{"stringValue":"0"}}],"timeUnixNano":"100","asDouble":2.0}]}},{"name":"zvm.monitor.dasd.io","description":"IO","unit":"{operation}","sum":{"aggregationTemporality":2,"isMonotonic":true,"dataPoints":[{"attributes":[{"key":"device","value":{"stringValue":"0190"}}],"startTimeUnixNano":"50","timeUnixNano":"100","asDouble":42.0}]}},{"name":"zvm.monitor.dispatch.latency","description":"Wait","unit":"s","histogram":{"aggregationTemporality":2,"dataPoints":[{"attributes":[{"key":"zvm.guest.id","value":{"stringValue":"LINUX1"}}],"startTimeUnixNano":"50","timeUnixNano":"100","count":"3","sum":0.125,"bucketCounts":["1","2"],"explicitBounds":[0.005],"min":0.001,"max":0.1}]}}]}]}]}"#;
        let encoded = message_from_json(sample.as_bytes());
        let text = String::from_utf8_lossy(&encoded);
        assert!(
            !text.contains("otlp.payload"),
            "encoded protobuf should not stuff raw JSON into otlp.payload"
        );
        let decoded = decode_export_request(&encoded).unwrap();
        assert_eq!(
            decoded.resource_attributes,
            vec![("service.name".to_string(), "zvm-agent".to_string())]
        );
        assert_eq!(decoded.scope_name, "zvm-agent");
        assert_eq!(decoded.metrics.len(), 3);
        assert_eq!(
            decoded.metrics[0].kind,
            DecodedKind::Gauge(vec![DecodedNumberPoint {
                attributes: vec![("cpu".to_string(), "0".to_string())],
                start_time_unix_nano: 0,
                time_unix_nano: 100,
                value: 2.0,
            }])
        );
        assert_eq!(
            decoded.metrics[1].kind,
            DecodedKind::Sum {
                temporality: 2,
                monotonic: true,
                points: vec![DecodedNumberPoint {
                    attributes: vec![("device".to_string(), "0190".to_string())],
                    start_time_unix_nano: 50,
                    time_unix_nano: 100,
                    value: 42.0,
                }],
            }
        );
        assert_eq!(
            decoded.metrics[2].kind,
            DecodedKind::Histogram {
                temporality: 2,
                points: vec![DecodedHistogramPoint {
                    attributes: vec![("zvm.guest.id".to_string(), "LINUX1".to_string())],
                    start_time_unix_nano: 50,
                    time_unix_nano: 100,
                    count: 3,
                    sum: Some(0.125),
                    bucket_counts: vec![1, 2],
                    explicit_bounds: vec![0.005],
                    min: Some(0.001),
                    max: Some(0.1),
                }],
            }
        );
    }
}
