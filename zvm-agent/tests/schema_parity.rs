// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! The schema examples are the shared vector for the Rust and Python decoders.

use std::collections::BTreeMap;

use zvm_agent::contract::{self, Origin, AGENT_SCRAPE_DURATION};
use zvm_agent::histogram::LATENCY_BOUNDS;
use zvm_agent::monitor::{
    encode_dasd, encode_frame, encode_processor, encode_scheduler, encode_storage, encode_system,
    encode_user, parse_frames, FrameParse,
};

const SCHEMA: &str = include_str!("../schema/monitor_domains.json");

#[derive(Default)]
struct Example {
    name: String,
    hex: String,
    skipped: u64,
    truncated: u64,
    unknown: u64,
    expect: String,
}

#[test]
fn schema_examples_match_the_rust_decoder() {
    for series in contract::contract() {
        if series.origin == Origin::MonitorFixture || series.name == AGENT_SCRAPE_DURATION {
            assert!(
                SCHEMA.contains(series.name),
                "schema is missing {}",
                series.name
            );
        }
    }
    assert!(SCHEMA.contains("\"cumulative\": 2"));
    assert!(SCHEMA.contains("\"delta\": 1"));
    for bounds in bound_arrays(SCHEMA) {
        assert_eq!(bounds.len(), LATENCY_BOUNDS.len());
        for (left, right) in bounds.iter().zip(LATENCY_BOUNDS) {
            assert!((left - right).abs() < 1e-15);
        }
    }

    let examples = examples(SCHEMA);
    assert!(examples.len() >= 12);
    for example in &examples {
        let bytes = decode_hex(&example.hex);
        let parsed = parse_frames(&bytes);
        assert_eq!(parsed.skipped, example.skipped, "{}", example.name);
        assert_eq!(parsed.truncated, example.truncated, "{}", example.name);
        assert_eq!(parsed.unknown, example.unknown, "{}", example.name);
        let got = project(&parsed);
        let expect = expect_map(&example.expect);
        assert_eq!(got.len(), expect.len(), "{} {:?}", example.name, got);
        for (key, value) in &expect {
            let actual = got.get(key).copied().unwrap_or(f64::NAN);
            assert!(
                (actual - value).abs() < 1e-9,
                "{} {key}: {actual} != {value}",
                example.name
            );
        }
    }

    let by_name = |name: &str| {
        examples
            .iter()
            .find(|example| example.name == name)
            .unwrap()
    };
    assert_eq!(
        encode_system(8, 250_000),
        decode_hex(&by_name("system").hex)
    );
    assert_eq!(
        encode_processor(2, 500_000, 1_500),
        decode_hex(&by_name("processor").hex)
    );
    assert_eq!(
        encode_storage(1_000, 250, 6),
        decode_hex(&by_name("storage").hex)
    );
    assert_eq!(
        encode_scheduler(4, 7, 9),
        decode_hex(&by_name("scheduler").hex)
    );
    assert_eq!(
        encode_user("LINUX1", 3).unwrap(),
        decode_hex(&by_name("user").hex)
    );
    assert_eq!(
        encode_dasd(0x0190, 120, 4_096),
        decode_hex(&by_name("dasd").hex)
    );
    assert_eq!(
        encode_frame("LINUX1", 1_500_000).unwrap(),
        decode_hex(&by_name("guest").hex)
    );
}

fn project(parsed: &FrameParse) -> BTreeMap<String, f64> {
    let mut metrics = BTreeMap::new();
    if let Some(system) = parsed.systems.last() {
        metrics.insert(
            "zvm.monitor.system.cpu.count".to_string(),
            system.cpu_count as f64,
        );
        metrics.insert(
            "zvm.monitor.system.cpu.utilization".to_string(),
            system.utilization,
        );
    }
    if !parsed.processors.is_empty() {
        let mut last = BTreeMap::<u16, f64>::new();
        let mut dispatch = 0_u64;
        for cpu in &parsed.processors {
            dispatch = dispatch.saturating_add(cpu.dispatch_us as u64);
            last.insert(cpu.id, cpu.utilization);
        }
        for (id, utilization) in last {
            metrics.insert(
                format!("zvm.monitor.processor.utilization{{zvm.processor.id={id}}}"),
                utilization,
            );
        }
        metrics.insert(
            "zvm.monitor.dispatch.latency.us".to_string(),
            dispatch as f64,
        );
    }
    if let Some(storage) = parsed.storage.last() {
        metrics.insert(
            "zvm.monitor.paging.allocated".to_string(),
            storage.allocated_pages as f64,
        );
        metrics.insert(
            "zvm.monitor.paging.used".to_string(),
            storage.used_pages as f64,
        );
        metrics.insert(
            "zvm.monitor.paging.rate".to_string(),
            storage.rate_pages_per_sec as f64,
        );
        let utilization = if storage.allocated_pages == 0 {
            0.0
        } else {
            storage.used_pages as f64 / storage.allocated_pages as f64
        };
        metrics.insert("zvm.monitor.paging.utilization".to_string(), utilization);
    }
    if let Some(queues) = parsed.schedulers.last() {
        metrics.insert(
            "zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=dispatch}".to_string(),
            queues.dispatch as f64,
        );
        metrics.insert(
            "zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=eligible}".to_string(),
            queues.eligible as f64,
        );
        metrics.insert(
            "zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=dormant}".to_string(),
            queues.dormant as f64,
        );
    }
    let mut users = BTreeMap::<String, u32>::new();
    for user in &parsed.users {
        users.insert(user.id.clone(), user.depth);
    }
    for (id, depth) in users {
        metrics.insert(
            format!("zvm.monitor.user.queue.depth{{zvm.guest.id={id}}}"),
            depth as f64,
        );
    }
    let mut dasd = BTreeMap::<u16, (u32, u32)>::new();
    for sample in &parsed.dasd {
        dasd.insert(sample.device, (sample.io_per_sec, sample.bytes_per_sec));
    }
    for (device, (io_rate, byte_rate)) in dasd {
        let name = format!("{device:04X}");
        metrics.insert(
            format!("zvm.monitor.dasd.io{{zvm.device.id={name}}}"),
            io_rate as f64,
        );
        metrics.insert(
            format!("zvm.monitor.dasd.throughput{{zvm.device.id={name}}}"),
            byte_rate as f64,
        );
    }
    let mut guests = BTreeMap::<String, f64>::new();
    for guest in &parsed.guests {
        guests.insert(guest.id.clone(), guest.cpu_time_seconds);
    }
    for (id, seconds) in guests {
        metrics.insert(
            format!("zvm.monitor.guest.cpu.time{{zvm.guest.id={id}}}"),
            seconds,
        );
    }
    metrics
}

fn examples(schema: &str) -> Vec<Example> {
    let source = schema.split("\"examples\"").nth(1).expect("examples");
    let mut out = Vec::new();
    let mut current: Option<Example> = None;
    for line in source.lines() {
        if let Some(name) = string_field(line, "name") {
            if let Some(done) = current.take() {
                out.push(done);
            }
            current = Some(Example {
                name,
                ..Example::default()
            });
        } else if let Some(example) = current.as_mut() {
            if let Some(value) = string_field(line, "hex") {
                example.hex = value;
            }
            if let Some(value) = string_field(line, "expect") {
                example.expect = value;
            }
            if let Some(value) = u64_field(line, "skipped") {
                example.skipped = value;
            }
            if let Some(value) = u64_field(line, "truncated") {
                example.truncated = value;
            }
            if let Some(value) = u64_field(line, "unknown") {
                example.unknown = value;
            }
        }
    }
    if let Some(done) = current {
        out.push(done);
    }
    out
}

fn string_field(line: &str, key: &str) -> Option<String> {
    let trimmed = line.trim().trim_end_matches(',');
    let prefix = format!("\"{key}\"");
    let rest = trimmed.strip_prefix(&prefix)?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn u64_field(line: &str, key: &str) -> Option<u64> {
    let trimmed = line.trim().trim_end_matches(',');
    let prefix = format!("\"{key}\"");
    let rest = trimmed.strip_prefix(&prefix)?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    rest.parse().ok()
}

fn expect_map(text: &str) -> BTreeMap<String, f64> {
    let mut metrics = BTreeMap::new();
    if text.is_empty() {
        return metrics;
    }
    for token in text.split_whitespace() {
        let (key, value) = token.rsplit_once('=').expect("key=value");
        metrics.insert(key.to_string(), value.parse().expect("number"));
    }
    metrics
}

fn decode_hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
        .collect()
}

fn bound_arrays(schema: &str) -> Vec<Vec<f64>> {
    let mut arrays = Vec::new();
    let mut rest = schema;
    while let Some(start) = rest.find("\"bounds_seconds\"") {
        let slice = &rest[start..];
        let open = slice.find('[').unwrap();
        let close = slice.find(']').unwrap();
        let numbers = slice[open + 1..close]
            .split(',')
            .map(|item| item.trim().parse::<f64>().unwrap())
            .collect();
        arrays.push(numbers);
        rest = &slice[close + 1..];
    }
    assert!(!arrays.is_empty());
    arrays
}
