// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

use std::time::{Duration, Instant};

use zvm_agent::histogram::{Histogram, Temporality};
use zvm_agent::monitor::{
    encode_dasd, encode_frame, encode_processor, encode_scheduler, encode_storage, encode_system,
    encode_user, parse_frames,
};
use zvm_agent::otlp::metrics_json;
use zvm_agent::snapshot::{Kind, Point, Snapshot};

#[test]
fn mixed_frame_serialization_stays_within_two_seconds() {
    let mut raw = Vec::new();
    for n in 0..400_u64 {
        raw.extend(encode_frame("LINUX1", n.saturating_mul(1000)).unwrap());
        raw.extend(encode_system(8, 250_000));
        raw.extend(encode_processor((n % 8) as u16, 500_000, 1_500));
        raw.extend(encode_storage(1_000, 250, 6));
        raw.extend(encode_scheduler(4, 7, 9));
        raw.extend(encode_user("LINUX1", 3).unwrap());
        raw.extend(encode_dasd(0x0190, 120, 4_096));
    }
    let started = Instant::now();
    let parsed = parse_frames(&raw);
    assert_eq!(parsed.guests.len(), 400);
    assert_eq!(parsed.processors.len(), 400);
    assert_eq!(parsed.skipped, 0);
    assert_eq!(parsed.truncated, 0);
    assert_eq!(parsed.unknown, 0);
    let mut histogram = Histogram::dispatch();
    for cpu in &parsed.processors {
        histogram.observe(cpu.dispatch_us as f64 / 1_000_000.0, 1);
    }
    let mut points = Vec::new();
    for guest in &parsed.guests {
        points.push(Point {
            name: "zvm.monitor.guest.cpu.time",
            description: "throughput",
            unit: "s",
            kind: Kind::Counter,
            attributes: vec![("zvm.guest.id".to_string(), guest.id.clone())],
            value: guest.cpu_time_seconds,
            start_unix_nano: 1,
        });
    }
    let snapshot = Snapshot {
        resource: Vec::new(),
        points,
        histograms: vec![histogram.view(Temporality::Cumulative, 1)],
        dispatch_seconds: Vec::new(),
    };
    let json = metrics_json(&snapshot, 1, Temporality::Cumulative);
    assert!(json.contains("\"histogram\""));
    assert!(json.contains("\"aggregationTemporality\":2"));
    assert!(json.len() > 1_000);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "serialization took {:?}",
        started.elapsed()
    );
}
