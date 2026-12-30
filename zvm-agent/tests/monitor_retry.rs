// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Collector disconnect, queue overflow, and malformed monitor frames.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::contract::MONITOR_GUEST_CPU_TIME;
use zvm_agent::monitor;
use zvm_agent::otlp::{self, post_metrics};
use zvm_agent::queue::{export_queued, Backoff, Batch, Ring};
use zvm_agent::snapshot::{Kind, Point, Snapshot};

#[test]
fn recovered_frames_survive_overflow_and_a_collector_reset() {
    let mut raw = b"not-a-record".to_vec();
    raw.extend(monitor::encode_frame("LINUX1", 1_500_000).unwrap());
    let mut bad = monitor::encode_frame("LINUX9", 1).unwrap();
    bad[16..24].copy_from_slice(b"BAD ID!!");
    raw.extend(bad);
    raw.extend(monitor::encode_frame("LINUX2", 250_000).unwrap());
    raw.push(0xFF);
    let parsed = monitor::parse_frames(&raw);
    assert_eq!(
        parsed
            .guests
            .iter()
            .map(|guest| guest.id.as_str())
            .collect::<Vec<_>>(),
        vec!["LINUX1", "LINUX2"]
    );
    assert!(parsed.skipped >= 2);

    let snapshot = Snapshot {
        resource: vec![("zvm.lpar.name".to_string(), "ZVMLPAR1".to_string())],
        histograms: Vec::new(),
        dispatch_seconds: Vec::new(),
        points: parsed
            .guests
            .iter()
            .map(|guest| Point {
                name: MONITOR_GUEST_CPU_TIME,
                description: "synthetic frame",
                unit: "s",
                kind: Kind::Counter,
                attributes: vec![("zvm.guest.id".to_string(), guest.id.clone())],
                value: guest.cpu_time_seconds,
                start_unix_nano: 10,
            })
            .collect(),
    };
    let body = otlp::metrics_json(&snapshot, 30, zvm_agent::histogram::Temporality::Cumulative);
    assert!(body.contains("LINUX1"));
    assert!(body.contains("LINUX2"));

    let mut ring = Ring::new(1);
    assert_eq!(
        ring.push(Batch {
            body: "stale-monitor".to_string(),
            samples: 4,
        }),
        0
    );
    assert_eq!(
        ring.push(Batch {
            body: body.clone(),
            samples: 2,
        }),
        4
    );
    assert_eq!(ring.dropped(), 4);
    assert_eq!(ring.len(), 1);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        let mut ignore = [0_u8; 1024];
        let _ = first.read(&mut ignore);
        drop(first);
        let (mut second, _) = listener.accept().unwrap();
        second
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut got = Vec::new();
        let mut buf = [0_u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            match second.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    got.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(offset) =
                            got.windows(4).position(|window| window == b"\r\n\r\n")
                        {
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
        }
        second
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        String::from_utf8_lossy(&got).into_owned()
    });

    let endpoint = format!("http://127.0.0.1:{port}/v1/metrics");
    let mut backoff = Backoff::new(Duration::from_millis(20), Duration::from_millis(80));
    let first = export_queued(
        &mut ring,
        |payload| post_metrics(&endpoint, payload, Duration::from_secs(2)),
        || false,
        Instant::now() + Duration::from_secs(2),
    );
    assert!(first.failed);
    assert_eq!(first.exported, 0);
    assert_eq!(ring.len(), 1);
    let delay = backoff.next();
    assert_eq!(delay, Duration::from_millis(20));
    thread::sleep(delay);
    let second = export_queued(
        &mut ring,
        |payload| post_metrics(&endpoint, payload, Duration::from_secs(2)),
        || false,
        Instant::now() + Duration::from_secs(2),
    );
    assert!(!second.failed);
    assert_eq!(second.exported, 2);
    assert!(ring.is_empty());
    backoff.reset();
    assert_eq!(backoff.next(), Duration::from_millis(20));

    let received = handle.join().unwrap();
    assert!(received.contains("LINUX1"));
    assert!(received.contains("LINUX2"));
    assert!(received.contains("zvm.monitor.guest.cpu.time"));
    assert!(!received.contains("stale-monitor"));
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
