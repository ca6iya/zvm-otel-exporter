// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! A config reload resizes the queue and leaves /healthz counters in place.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use zvm_agent::config::{parse_overlay, AgentSettings};
use zvm_agent::health::{self, Stats};
use zvm_agent::histogram::Temporality;
use zvm_agent::monitor::DomainSet;
use zvm_agent::queue::{Batch, Ring};

#[test]
fn reload_keeps_health_counters_and_queued_batches() {
    let stats = Arc::new(Stats::default());
    stats.set_scrape_ns(250_000_000);
    stats.add_exported(4);
    stats.set_depth(2);
    let server = health::spawn("127.0.0.1:0", Arc::clone(&stats), true).unwrap();
    let mut ring = Ring::new(4);
    ring.push(Batch {
        body: "queued".to_string(),
        samples: 3,
    });
    let current = AgentSettings {
        endpoint: Some("http://127.0.0.1:9/v1/metrics".to_string()),
        batch_size: 4,
        flush_interval: Duration::from_secs(10),
        temporality: Temporality::Cumulative,
        domains: DomainSet::all(),
        headers: vec![zvm_agent::otlp::Header::parse("X-Scope", "before").unwrap()],
        ca_file: None,
        timeout: Duration::from_secs(10),
        protocol: zvm_agent::otlp::Protocol::Http,
        max_series: 4096,
        metrics: true,
    };
    let overlay = parse_overlay(
        &current,
        "batch_size = 1\ntemporality = delta\ndomains = system,processor\ntimeout_ms = 1500\nheader.Authorization = bearer-env:ZVM_AGENT_OTLP_TOKEN\n",
    )
    .unwrap();
    assert_eq!(overlay.settings.timeout, Duration::from_millis(1500));
    assert_eq!(overlay.settings.headers.len(), 1);
    assert_eq!(overlay.settings.headers[0].name, "Authorization");
    assert!(overlay.settings.ca_file.is_none());
    ring.set_capacity(overlay.settings.batch_size);
    assert_eq!(overlay.settings.temporality, Temporality::Delta);
    assert!(overlay.settings.domains.system());
    assert!(!overlay.settings.domains.guest());
    assert_eq!(ring.len(), 1);
    assert_eq!(ring.front().unwrap().body, "queued");
    assert_eq!(stats.exported(), 4);
    assert_eq!(stats.depth(), 2);
    assert!((stats.scrape_seconds() - 0.25).abs() < 1e-9);
    let body = http_get(server.addr, "/healthz");
    assert!(body.contains("200 OK"));
    assert!(body.ends_with("ok\n"));
    let metrics = http_get(server.addr, "/metrics");
    assert!(metrics.contains("zvm_exporter_samples_exported_total 4\n"));
    assert!(metrics.contains("zvm_exporter_buffer_depth 2\n"));
}

fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut body = String::new();
    stream.read_to_string(&mut body).unwrap();
    body
}
