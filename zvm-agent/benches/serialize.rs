// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

use std::hint::black_box;
use std::time::Instant;

use zvm_agent::histogram::{Histogram, Temporality};
use zvm_agent::monitor::{
    encode_dasd, encode_frame, encode_processor, encode_scheduler, encode_storage, encode_system,
    encode_user, parse_frames,
};
use zvm_agent::otlp::metrics_json;
use zvm_agent::snapshot::{Kind, Point, Snapshot};

fn main() {
    let mut raw = Vec::new();
    for n in 0..1000_u64 {
        raw.extend(encode_frame("LINUX1", n.saturating_mul(1000)).unwrap());
        raw.extend(encode_system(8, 250_000));
        raw.extend(encode_processor(1, 500_000, 1_500));
        raw.extend(encode_storage(1_000, 250, 6));
        raw.extend(encode_scheduler(1, 2, 3));
        raw.extend(encode_user("LINUX1", 2).unwrap());
        raw.extend(encode_dasd(0x0190, 10, 1000));
    }
    let started = Instant::now();
    let rounds = 20;
    let mut bytes = 0_usize;
    for _ in 0..rounds {
        let parsed = parse_frames(&raw);
        let mut histogram = Histogram::dispatch();
        for cpu in &parsed.processors {
            histogram.observe(cpu.dispatch_us as f64 / 1_000_000.0, 1);
        }
        let snapshot = Snapshot {
            resource: Vec::new(),
            points: vec![Point {
                name: "zvm.monitor.guest.cpu.time",
                description: "bench",
                unit: "s",
                kind: Kind::Counter,
                attributes: vec![("zvm.guest.id".to_string(), "LINUX1".to_string())],
                value: parsed
                    .guests
                    .last()
                    .map(|guest| guest.cpu_time_seconds)
                    .unwrap_or(0.0),
                start_unix_nano: 1,
            }],
            histograms: vec![histogram.view(Temporality::Cumulative, 1)],
            dispatch_seconds: Vec::new(),
        };
        let json = metrics_json(&snapshot, 1, Temporality::Cumulative);
        bytes += json.len();
        black_box(parsed.guests.len());
        black_box(json);
    }
    let elapsed = started.elapsed();
    let nanos = elapsed.as_nanos().max(1);
    println!(
        "serialize mixed monitor frames: {bytes} bytes in {elapsed:?} ({:.1} ns/byte)",
        nanos as f64 / bytes.max(1) as f64
    );
}
