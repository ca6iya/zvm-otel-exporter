// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Fixture stand-in for CP Monitor user-domain CPU time.
//!
//! One guest per line: `USERID MICROSECONDS`. A `#` starts a comment when it
//! is the first character and the next character is whitespace, or when it
//! follows whitespace. `#` inside a userid, as in `#SYS` or `A#B`, is kept.
//! The number is a cumulative counter, the same shape a later monreader
//! decoder would hand the aggregator. This parser does not read monitor
//! records, and nothing in this crate opens `/dev/monreader`.
//!
//! [`parse_frames`] reads a synthetic stand-in for a CP Monitor / DCSS record
//! stream. Each frame is 24 bytes, big-endian:
//!
//! ```text
//! 0..2   u16 length, always 24
//! 2      magic 0xA7
//! 3      version 1
//! 4      domain 1 (synthetic guest-cpu domain, not an IBM domain number)
//! 5      record 1 (cumulative CPU microseconds)
//! 6..8   reserved, zero
//! 8..16  u64 microseconds
//! 16..24 userid, ASCII, space padded
//! ```
//!
//! A truncated or malformed frame is skipped. Later well-formed frames are
//! kept. This is not a decoder for a live `*MONITOR` DCSS.

use crate::error::{Error, Result};

pub const FRAME_LEN: usize = 24;
const MAGIC: u8 = 0xA7;
const VERSION: u8 = 1;
const SYNTHETIC_DOMAIN: u8 = 1;
const RECORD_CPU: u8 = 1;

#[derive(Debug, PartialEq)]
pub struct MonitorGuest {
    pub id: String,
    pub cpu_time_seconds: f64,
}

pub fn parse_fixture(text: &str) -> Result<Vec<MonitorGuest>> {
    let mut guests = Vec::new();
    for (line_no, raw) in text.lines().enumerate() {
        let line = without_trailing_comment(raw.trim());
        if line.is_empty() || is_comment(line) {
            continue;
        }
        let mut parts = line.split_whitespace();
        let id = parts.next().unwrap_or("");
        let micros = parts.next().unwrap_or("");
        if parts.next().is_some() || !valid_userid(id) {
            return Err(Error::new(format!(
                "monitor fixture line {} must be USERID MICROSECONDS",
                line_no + 1
            )));
        }
        let micros: u64 = micros.parse().map_err(|_| {
            Error::new(format!(
                "monitor fixture line {} microseconds are not an integer",
                line_no + 1
            ))
        })?;
        guests.push(MonitorGuest {
            id: id.to_string(),
            cpu_time_seconds: (micros as f64) / 1_000_000.0,
        });
    }
    Ok(guests)
}

fn without_trailing_comment(trimmed: &str) -> &str {
    let bytes = trimmed.as_bytes();
    for index in 1..bytes.len() {
        if bytes[index] == b'#' && bytes[index - 1].is_ascii_whitespace() {
            return trimmed[..index].trim();
        }
    }
    trimmed
}

fn is_comment(line: &str) -> bool {
    let bytes = line.as_bytes();
    bytes.first() == Some(&b'#') && bytes.get(1).is_none_or(|byte| byte.is_ascii_whitespace())
}

fn valid_userid(id: &str) -> bool {
    (1..=8).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'$' | b'#' | b'@'))
}

#[derive(Debug, PartialEq)]
pub struct FrameParse {
    pub guests: Vec<MonitorGuest>,
    pub skipped: u64,
}

/// Recover guest CPU samples from a synthetic monitor frame stream.
///
/// Garbage between frames, a bad userid, and a short tail are counted in
/// `skipped`. They do not discard guests that were already decoded or a
/// later frame that is intact.
pub fn parse_frames(bytes: &[u8]) -> FrameParse {
    let mut guests = Vec::new();
    let mut skipped = 0u64;
    let mut index = 0;
    let mut in_junk = false;
    while index < bytes.len() {
        if bytes.len() - index < FRAME_LEN {
            if !in_junk {
                skipped = skipped.saturating_add(1);
            }
            break;
        }
        if frame_header(&bytes[index..index + FRAME_LEN]) {
            in_junk = false;
            match decode_frame(&bytes[index..index + FRAME_LEN]) {
                Some(guest) => {
                    guests.push(guest);
                    index += FRAME_LEN;
                }
                None => {
                    skipped = skipped.saturating_add(1);
                    in_junk = true;
                    index += 1;
                }
            }
            continue;
        }
        if !in_junk {
            skipped = skipped.saturating_add(1);
            in_junk = true;
        }
        index += 1;
    }
    FrameParse { guests, skipped }
}

pub fn encode_frame(id: &str, microseconds: u64) -> Result<Vec<u8>> {
    if !valid_userid(id) {
        return Err(Error::new("monitor frame userid is invalid"));
    }
    let mut raw = vec![b' '; FRAME_LEN];
    raw[0..2].copy_from_slice(&(FRAME_LEN as u16).to_be_bytes());
    raw[2] = MAGIC;
    raw[3] = VERSION;
    raw[4] = SYNTHETIC_DOMAIN;
    raw[5] = RECORD_CPU;
    raw[6] = 0;
    raw[7] = 0;
    raw[8..16].copy_from_slice(&microseconds.to_be_bytes());
    raw[16..16 + id.len()].copy_from_slice(id.as_bytes());
    Ok(raw)
}

fn frame_header(frame: &[u8]) -> bool {
    let length = u16::from_be_bytes([frame[0], frame[1]]) as usize;
    length == FRAME_LEN
        && frame[2] == MAGIC
        && frame[3] == VERSION
        && frame[4] == SYNTHETIC_DOMAIN
        && frame[5] == RECORD_CPU
}

fn decode_frame(frame: &[u8]) -> Option<MonitorGuest> {
    let micros = u64::from_be_bytes(frame[8..16].try_into().ok()?);
    let id = std::str::from_utf8(&frame[16..24]).ok()?.trim_end();
    if !valid_userid(id) {
        return None;
    }
    Some(MonitorGuest {
        id: id.to_string(),
        cpu_time_seconds: (micros as f64) / 1_000_000.0,
    })
}

pub const MONREADER_ABSENT: &str = "\
/dev/monreader is not read by this process. CP Monitor stays off until a test \
LPAR provides records. Use --monitor-file with a fixture of cumulative microseconds.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microseconds_become_seconds() {
        let parsed = parse_fixture("# sample\nLINUX1 1500000\n\nLINUX2 500000\n").unwrap();
        assert_eq!(parsed[0].id, "LINUX1");
        assert_eq!(parsed[0].cpu_time_seconds, 1.5);
        assert_eq!(parsed[1].cpu_time_seconds, 0.5);
    }

    #[test]
    fn hash_inside_a_userid_is_kept() {
        let parsed = parse_fixture("# sample\n#SYS 100\nA#B 200 # note\n").unwrap();
        assert_eq!(parsed[0].id, "#SYS");
        assert_eq!(parsed[0].cpu_time_seconds, 0.0001);
        assert_eq!(parsed[1].id, "A#B");
        assert_eq!(parsed[1].cpu_time_seconds, 0.0002);
    }

    #[test]
    fn extra_fields_are_rejected() {
        assert!(parse_fixture("LINUX1 10 extra\n").is_err());
    }

    #[test]
    fn frame_round_trip_is_microseconds() {
        let raw = encode_frame("LINUX1", 1_500_000).unwrap();
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.skipped, 0);
        assert_eq!(parsed.guests[0].id, "LINUX1");
        assert_eq!(parsed.guests[0].cpu_time_seconds, 1.5);
    }

    #[test]
    fn malformed_frames_are_skipped_and_later_guests_are_kept() {
        let mut raw = b"not-a-frame".to_vec();
        raw.extend(encode_frame("LINUX1", 1_500_000).unwrap());
        let mut bad = encode_frame("LINUX2", 10).unwrap();
        bad[16..24].copy_from_slice(b"BAD ID!!");
        raw.extend(bad);
        raw.extend(b"!!");
        raw.extend(encode_frame("#SYS", 500_000).unwrap());
        raw.extend(b"tail");
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.guests.len(), 2);
        assert_eq!(parsed.guests[0].id, "LINUX1");
        assert_eq!(parsed.guests[0].cpu_time_seconds, 1.5);
        assert_eq!(parsed.guests[1].id, "#SYS");
        assert_eq!(parsed.guests[1].cpu_time_seconds, 0.5);
        assert!(parsed.skipped >= 3);
    }

    #[test]
    fn a_header_prefix_does_not_hide_the_following_frame() {
        let good = encode_frame("LINUX1", 1_500_000).unwrap();
        let mut raw = good[..8].to_vec();
        raw.extend_from_slice(&good);
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.guests.len(), 1);
        assert_eq!(parsed.guests[0].id, "LINUX1");
        assert_eq!(parsed.guests[0].cpu_time_seconds, 1.5);
        assert!(parsed.skipped >= 1);
    }

    #[test]
    fn a_short_buffer_is_one_skipped_record() {
        let parsed = parse_frames(&[0, 24, MAGIC, 1]);
        assert!(parsed.guests.is_empty());
        assert_eq!(parsed.skipped, 1);
        assert_eq!(parse_frames(&[]).skipped, 0);
    }
}
