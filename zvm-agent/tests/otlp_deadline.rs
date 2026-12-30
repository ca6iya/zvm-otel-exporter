// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::otlp::post_metrics;

#[test]
fn a_complete_answer_counts_even_when_the_connection_stays_open() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut b = [0_u8; 4096];
        let _ = s.read(&mut b);
        let body = r#"{"partialSuccess":{"rejectedDataPoints":"3"}}"#;
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        thread::sleep(Duration::from_secs(4));
    });
    let err = post_metrics(
        &format!("http://127.0.0.1:{port}/v1/metrics"),
        "{}",
        Duration::from_secs(1),
    )
    .unwrap_err();
    assert!(!err.retryable(), "{err}");
    assert_eq!(err.rejected(), 3);
}

#[test]
fn late_byte_then_stall() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut b = [0_u8; 4096];
        let _ = s.read(&mut b);
        thread::sleep(Duration::from_millis(900));
        let _ = s.write_all(b"H");
        thread::sleep(Duration::from_secs(4));
    });
    let t = Instant::now();
    let r = post_metrics(
        &format!("http://127.0.0.1:{port}/v1/metrics"),
        "{}",
        Duration::from_secs(1),
    );
    println!("PROBE late byte: {:?} err={}", t.elapsed(), r.is_err());
    assert!(r.is_err());
    assert!(t.elapsed() < Duration::from_millis(1300));
}

#[test]
fn slow_reader_of_a_large_body() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut b = vec![0_u8; 256 * 1024];
        for _ in 0..80 {
            if s.read(&mut b).unwrap_or(0) == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    });
    let body = "x".repeat(24 * 1024 * 1024);
    let t = Instant::now();
    let r = post_metrics(
        &format!("http://127.0.0.1:{port}/v1/metrics"),
        &body,
        Duration::from_secs(1),
    );
    println!("PROBE slow reader: {:?} err={}", t.elapsed(), r.is_err());
    assert!(r.is_err());
    assert!(t.elapsed() < Duration::from_millis(1300));
}

#[test]
fn slow_tls_handshake_bytes_honor_the_deadline() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else {
            return;
        };
        let mut client_hello = [0_u8; 512];
        let _ = s.read(&mut client_hello);
        // Trickle a partial TLS 1.2 handshake record one byte at a time so
        // individual reads complete within the socket timeout.
        let trickle: &[u8] = &[0x16, 0x03, 0x03, 0x00, 0x40, 0x02, 0x00, 0x00, 0x3c, 0x03];
        for byte in trickle {
            thread::sleep(Duration::from_millis(120));
            if s.write_all(&[*byte]).is_err() {
                break;
            }
        }
        thread::sleep(Duration::from_secs(2));
    });
    let t = Instant::now();
    let r = post_metrics(
        &format!("https://127.0.0.1:{port}/v1/metrics"),
        "{}",
        Duration::from_millis(400),
    );
    assert!(r.is_err());
    assert!(
        t.elapsed() < Duration::from_millis(900),
        "slow TLS handshake exceeded deadline: {:?}",
        t.elapsed()
    );
}
