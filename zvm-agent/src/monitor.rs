// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Synthetic CP Monitor frames.
//!
//! The text fixture is one guest per line: `USERID MICROSECONDS`. A `#` starts
//! a comment when it is the first character and the next character is
//! whitespace, or when it follows whitespace. `#` inside a userid, as in
//! `#SYS` or `A#B`, is kept. Nothing in this crate opens `/dev/monreader`.
//!
//! [`parse_frames`] reads a synthetic stand-in for a CP Monitor / DCSS record
//! stream. It is not an IBM `MRHDR` layout.
//!
//! Version 1 frames are 24 bytes, big-endian, and carry guest CPU time:
//!
//! ```text
//! 0..2   u16 length, always 24
//! 2      magic 0xA7
//! 3      version 1
//! 4      domain 1 (synthetic guest-cpu domain, not an IBM domain number)
//! 5      record 1 (cumulative CPU microseconds)
//! 6..8   reserved
//! 8..16  u64 microseconds
//! 16..24 userid, ASCII, space padded
//! ```
//!
//! Version 2 frames are length-prefixed. The last byte is the XOR of every
//! earlier byte, so a truncated prefix does not validate as a later record.
//!
//! ```text
//! 0..2   u16 length, including the checksum byte
//! 2      magic 0xA7
//! 3      version 2
//! 4      domain
//! 5      record
//! 6..8   reserved
//! 8..    payload
//! last   checksum
//! ```
//!
//! Domains: `0x10` system, `0x11` processor, `0x12` storage, `0x13` user,
//! `0x14` DASD. A short or unknown record increments a counter and the scan
//! continues at the next byte, or at the next checksum-valid frame when the
//! length is trusted. A bad frame does not hide a later good one.

use crate::error::{Error, Result};

pub const FRAME_LEN: usize = 24;
const MAGIC: u8 = 0xA7;
const VERSION: u8 = 1;
const VERSION2: u8 = 2;
const SYNTHETIC_DOMAIN: u8 = 1;
const RECORD_CPU: u8 = 1;
const MAX_FRAME: usize = 4096;
const MIN_V2: usize = 9;

pub const DOMAIN_SYSTEM: u8 = 0x10;
pub const DOMAIN_PROCESSOR: u8 = 0x11;
pub const DOMAIN_STORAGE: u8 = 0x12;
pub const DOMAIN_USER: u8 = 0x13;
pub const DOMAIN_DASD: u8 = 0x14;

const RECORD_SYSTEM: u8 = 1;
const RECORD_PROCESSOR: u8 = 1;
const RECORD_STORAGE: u8 = 1;
const RECORD_SCHEDULER: u8 = 1;
const RECORD_USER_QUEUE: u8 = 2;
const RECORD_DASD: u8 = 1;

const SYSTEM_LEN: usize = 17;
const PROCESSOR_LEN: usize = 21;
const STORAGE_LEN: usize = 29;
const SCHEDULER_LEN: usize = 21;
const USER_LEN: usize = 21;
const DASD_LEN: usize = 21;

const GUEST_BIT: u8 = 1 << 0;
const SYSTEM_BIT: u8 = 1 << 1;
const PROCESSOR_BIT: u8 = 1 << 2;
const STORAGE_BIT: u8 = 1 << 3;
const USER_BIT: u8 = 1 << 4;
const DASD_BIT: u8 = 1 << 5;
const ALL_BITS: u8 = GUEST_BIT | SYSTEM_BIT | PROCESSOR_BIT | STORAGE_BIT | USER_BIT | DASD_BIT;

/// Monitor domains the exporter is allowed to emit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainSet {
    mask: u8,
}

impl Default for DomainSet {
    fn default() -> Self {
        Self::all()
    }
}

impl DomainSet {
    pub fn all() -> Self {
        Self { mask: ALL_BITS }
    }

    pub fn guest(self) -> bool {
        self.mask & GUEST_BIT != 0
    }

    pub fn system(self) -> bool {
        self.mask & SYSTEM_BIT != 0
    }

    pub fn processor(self) -> bool {
        self.mask & PROCESSOR_BIT != 0
    }

    pub fn storage(self) -> bool {
        self.mask & STORAGE_BIT != 0
    }

    pub fn user(self) -> bool {
        self.mask & USER_BIT != 0
    }

    pub fn dasd(self) -> bool {
        self.mask & DASD_BIT != 0
    }

    pub fn names(self) -> String {
        let mut names = Vec::new();
        if self.guest() {
            names.push("guest");
        }
        if self.system() {
            names.push("system");
        }
        if self.processor() {
            names.push("processor");
        }
        if self.storage() {
            names.push("storage");
        }
        if self.user() {
            names.push("user");
        }
        if self.dasd() {
            names.push("dasd");
        }
        names.join(",")
    }

    /// `all`, or a comma-separated subset of the domain names.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text == "all" {
            return Ok(Self::all());
        }
        if text.is_empty() {
            return Err(Error::new("monitor domains must name at least one domain"));
        }
        let mut mask = 0_u8;
        for part in text.split(',') {
            let name = part.trim();
            let bit = match name {
                "guest" => GUEST_BIT,
                "system" => SYSTEM_BIT,
                "processor" => PROCESSOR_BIT,
                "storage" => STORAGE_BIT,
                "user" => USER_BIT,
                "dasd" => DASD_BIT,
                _ => {
                    return Err(Error::new(format!("unknown monitor domain {name}")));
                }
            };
            if mask & bit != 0 {
                return Err(Error::new(format!("monitor domain {name} is repeated")));
            }
            mask |= bit;
        }
        Ok(Self { mask })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorGuest {
    pub id: String,
    pub cpu_time_seconds: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SystemSample {
    pub cpu_count: u16,
    pub utilization: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProcessorSample {
    pub id: u16,
    pub utilization: f64,
    pub dispatch_us: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StorageSample {
    pub allocated_pages: u64,
    pub used_pages: u64,
    pub rate_pages_per_sec: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SchedulerSample {
    pub dispatch: u32,
    pub eligible: u32,
    pub dormant: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserQueueSample {
    pub id: String,
    pub depth: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DasdSample {
    pub device: u16,
    pub io_per_sec: u32,
    pub bytes_per_sec: u32,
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
    pub systems: Vec<SystemSample>,
    pub processors: Vec<ProcessorSample>,
    pub storage: Vec<StorageSample>,
    pub schedulers: Vec<SchedulerSample>,
    pub users: Vec<UserQueueSample>,
    pub dasd: Vec<DasdSample>,
    pub skipped: u64,
    pub truncated: u64,
    pub unknown: u64,
}

/// Recover monitor samples from a synthetic frame stream.
///
/// Junk, a bad userid, a checksum failure, and a short tail are counted.
/// They do not discard samples that were already decoded or a later frame
/// that is intact. Unknown record types are counted and skipped as a whole
/// frame when their checksum matches.
pub fn parse_frames(bytes: &[u8]) -> FrameParse {
    let mut parsed = FrameParse {
        guests: Vec::new(),
        systems: Vec::new(),
        processors: Vec::new(),
        storage: Vec::new(),
        schedulers: Vec::new(),
        users: Vec::new(),
        dasd: Vec::new(),
        skipped: 0,
        truncated: 0,
        unknown: 0,
    };
    let mut index = 0;
    let mut in_junk = false;
    while index < bytes.len() {
        let remaining = bytes.len() - index;
        if remaining < 4 {
            if !in_junk {
                parsed.skipped = parsed.skipped.saturating_add(1);
            }
            break;
        }
        let magic = bytes.get(index + 2).copied().unwrap_or(0);
        let version = bytes.get(index + 3).copied().unwrap_or(0);
        if magic != MAGIC || (version != VERSION && version != VERSION2) {
            note_junk(&mut parsed.skipped, &mut in_junk);
            index += 1;
            continue;
        }
        if version == VERSION {
            if remaining < FRAME_LEN {
                note_junk(&mut parsed.skipped, &mut in_junk);
                index += 1;
                continue;
            }
            let frame = match bytes.get(index..index + FRAME_LEN) {
                Some(frame) => frame,
                None => break,
            };
            let length = u16_at(frame, 0).unwrap_or(0) as usize;
            if length == FRAME_LEN
                && frame.get(4) == Some(&SYNTHETIC_DOMAIN)
                && frame.get(5) == Some(&RECORD_CPU)
            {
                in_junk = false;
                match decode_guest(frame) {
                    // Version 1 has no checksum, so a frame inside this one
                    // means only a cut-off header was here.
                    Some(_) if hides_a_frame(bytes, index, index + FRAME_LEN) => {
                        parsed.skipped = parsed.skipped.saturating_add(1);
                        in_junk = true;
                        index += 1;
                    }
                    Some(guest) => {
                        parsed.guests.push(guest);
                        index += FRAME_LEN;
                    }
                    None => {
                        parsed.skipped = parsed.skipped.saturating_add(1);
                        in_junk = true;
                        index += 1;
                    }
                }
                continue;
            }
            note_junk(&mut parsed.skipped, &mut in_junk);
            index += 1;
            continue;
        }
        let length = u16_at(bytes, index).unwrap_or(0) as usize;
        if !(MIN_V2..=MAX_FRAME).contains(&length) {
            note_junk(&mut parsed.skipped, &mut in_junk);
            index += 1;
            continue;
        }
        if remaining < length {
            note_junk(&mut parsed.truncated, &mut in_junk);
            index += 1;
            continue;
        }
        let frame = match bytes.get(index..index + length) {
            Some(frame) => frame,
            None => break,
        };
        if !checksum_ok(frame) {
            note_junk(&mut parsed.truncated, &mut in_junk);
            index += 1;
            continue;
        }
        if overlaps_later_frames(bytes, index, index + length) {
            note_junk(&mut parsed.truncated, &mut in_junk);
            index += 1;
            continue;
        }
        match decode_v2(frame) {
            V2::System(sample) => parsed.systems.push(sample),
            V2::Processor(sample) => parsed.processors.push(sample),
            V2::Storage(sample) => parsed.storage.push(sample),
            V2::Scheduler(sample) => parsed.schedulers.push(sample),
            V2::User(sample) => parsed.users.push(sample),
            V2::Dasd(sample) => parsed.dasd.push(sample),
            V2::Unknown => parsed.unknown = parsed.unknown.saturating_add(1),
            V2::Truncated => parsed.truncated = parsed.truncated.saturating_add(1),
        }
        in_junk = false;
        index += length;
    }
    parsed
}

/// Whether an intact known frame starts inside `start..end`.
fn hides_a_frame(bytes: &[u8], start: usize, end: usize) -> bool {
    (start + 1..end).any(|at| known_frame_end(bytes, at).is_some())
}

/// Whether frames that start inside `start..end` lead past `end`.
///
/// A cut-off frame can borrow bytes from the frames after it and still look
/// complete, because the checksum is one byte. Those frames then run past its
/// end. A frame that ends inside is payload that only looks like one, and so is
/// one that runs past an `end` where the next intact frame starts. Frames of an
/// unknown type count as well, unless the cut-off last frame may start at `end`.
fn overlaps_later_frames(bytes: &[u8], start: usize, end: usize) -> bool {
    let frame_end = |at| known_frame_end(bytes, at).or_else(|| unknown_frame_end(bytes, at));
    if frame_end(end).is_some() {
        return false;
    }
    let cut_off = cut_off_by_the_end(bytes, end);
    (start + 1..end).any(|mut at| {
        if cut_off && known_frame_end(bytes, at).is_none() {
            return false;
        }
        while at < end {
            match frame_end(at) {
                Some(next) => at = next,
                None => return false,
            }
        }
        at > end
    })
}

/// Whether a frame header is at `at`, and the data ends before its frame does.
fn cut_off_by_the_end(bytes: &[u8], at: usize) -> bool {
    let Some(&[high, low, MAGIC, version]) = bytes.get(at..at + 4) else {
        return false;
    };
    let length = u16::from_be_bytes([high, low]) as usize;
    let valid = match version {
        VERSION => length == FRAME_LEN,
        VERSION2 => (MIN_V2..=MAX_FRAME).contains(&length),
        _ => false,
    };
    valid && at + length > bytes.len()
}

fn known_frame_end(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at + 2) != Some(&MAGIC) {
        return None;
    }
    let length = u16_at(bytes, at)? as usize;
    let end = at + length;
    let known = match *bytes.get(at + 3)? {
        VERSION if length == FRAME_LEN => {
            let frame = bytes.get(at..end)?;
            frame[4] == SYNTHETIC_DOMAIN && frame[5] == RECORD_CPU && decode_guest(frame).is_some()
        }
        VERSION2 if (MIN_V2..=MAX_FRAME).contains(&length) => {
            let frame = bytes.get(at..end)?;
            !matches!(decode_v2(frame), V2::Unknown | V2::Truncated) && checksum_ok(frame)
        }
        _ => false,
    };
    known.then_some(end)
}

/// The end of the intact frame at `at`, if this agent does not know its type.
fn unknown_frame_end(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at + 2) != Some(&MAGIC) || bytes.get(at + 3) != Some(&VERSION2) {
        return None;
    }
    let end = at + u16_at(bytes, at)? as usize;
    let frame = bytes.get(at..end)?;
    let unknown = (MIN_V2..=MAX_FRAME).contains(&frame.len())
        && matches!(decode_v2(frame), V2::Unknown)
        && checksum_ok(frame);
    unknown.then_some(end)
}

fn note_junk(counter: &mut u64, in_junk: &mut bool) {
    if !*in_junk {
        *counter = counter.saturating_add(1);
        *in_junk = true;
    }
}

enum V2 {
    System(SystemSample),
    Processor(ProcessorSample),
    Storage(StorageSample),
    Scheduler(SchedulerSample),
    User(UserQueueSample),
    Dasd(DasdSample),
    Unknown,
    Truncated,
}

fn decode_v2(frame: &[u8]) -> V2 {
    let domain = frame.get(4).copied().unwrap_or(0);
    let record = frame.get(5).copied().unwrap_or(0);
    let need = match (domain, record) {
        (DOMAIN_SYSTEM, RECORD_SYSTEM) => SYSTEM_LEN,
        (DOMAIN_PROCESSOR, RECORD_PROCESSOR) => PROCESSOR_LEN,
        (DOMAIN_STORAGE, RECORD_STORAGE) => STORAGE_LEN,
        (DOMAIN_USER, RECORD_SCHEDULER) => SCHEDULER_LEN,
        (DOMAIN_USER, RECORD_USER_QUEUE) => USER_LEN,
        (DOMAIN_DASD, RECORD_DASD) => DASD_LEN,
        _ => return V2::Unknown,
    };
    if frame.len() < need {
        return V2::Truncated;
    }
    match (domain, record) {
        (DOMAIN_SYSTEM, RECORD_SYSTEM) => {
            let cpu_count = match u16_at(frame, 8) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let ppm = match u32_at(frame, 12) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            V2::System(SystemSample {
                cpu_count,
                utilization: ppm as f64 / 1_000_000.0,
            })
        }
        (DOMAIN_PROCESSOR, RECORD_PROCESSOR) => {
            let id = match u16_at(frame, 8) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let ppm = match u32_at(frame, 12) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let dispatch_us = match u32_at(frame, 16) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            V2::Processor(ProcessorSample {
                id,
                utilization: ppm as f64 / 1_000_000.0,
                dispatch_us,
            })
        }
        (DOMAIN_STORAGE, RECORD_STORAGE) => {
            let allocated_pages = match u64_at(frame, 8) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let used_pages = match u64_at(frame, 16) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let rate_pages_per_sec = match u32_at(frame, 24) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            V2::Storage(StorageSample {
                allocated_pages,
                used_pages,
                rate_pages_per_sec,
            })
        }
        (DOMAIN_USER, RECORD_SCHEDULER) => {
            let dispatch = match u32_at(frame, 8) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let eligible = match u32_at(frame, 12) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let dormant = match u32_at(frame, 16) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            V2::Scheduler(SchedulerSample {
                dispatch,
                eligible,
                dormant,
            })
        }
        (DOMAIN_USER, RECORD_USER_QUEUE) => match userid_at(frame, 8) {
            Some(id) => {
                let depth = match u32_at(frame, 16) {
                    Some(value) => value,
                    None => return V2::Truncated,
                };
                V2::User(UserQueueSample { id, depth })
            }
            None => V2::Truncated,
        },
        (DOMAIN_DASD, RECORD_DASD) => {
            let device = match u16_at(frame, 8) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let io_per_sec = match u32_at(frame, 12) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            let bytes_per_sec = match u32_at(frame, 16) {
                Some(value) => value,
                None => return V2::Truncated,
            };
            V2::Dasd(DasdSample {
                device,
                io_per_sec,
                bytes_per_sec,
            })
        }
        _ => V2::Unknown,
    }
}

fn decode_guest(frame: &[u8]) -> Option<MonitorGuest> {
    let micros = u64_at(frame, 8)?;
    let id = userid_at(frame, 16)?;
    Some(MonitorGuest {
        id,
        cpu_time_seconds: (micros as f64) / 1_000_000.0,
    })
}

fn userid_at(frame: &[u8], offset: usize) -> Option<String> {
    let bytes = frame.get(offset..offset + 8)?;
    let text = std::str::from_utf8(bytes).ok()?;
    // Spaces only. Other languages disagree about what else is whitespace.
    let id = text.trim_end_matches(' ');
    if valid_userid(id) {
        Some(id.to_string())
    } else {
        None
    }
}

fn checksum_ok(frame: &[u8]) -> bool {
    let Some((&tail, body)) = frame.split_last() else {
        return false;
    };
    if body.len() < 8 {
        return false;
    }
    body.iter().fold(0_u8, |acc, byte| acc ^ byte) == tail
}

fn u16_at(frame: &[u8], offset: usize) -> Option<u16> {
    let bytes = frame.get(offset..offset + 2)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn u32_at(frame: &[u8], offset: usize) -> Option<u32> {
    let bytes = frame.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn u64_at(frame: &[u8], offset: usize) -> Option<u64> {
    let bytes = frame.get(offset..offset + 8)?;
    Some(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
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

pub fn encode_record(domain: u8, record: u8, payload: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(9 + payload.len());
    raw.extend_from_slice(&[0, 0, MAGIC, VERSION2, domain, record, 0, 0]);
    raw.extend_from_slice(payload);
    seal(raw)
}

pub fn encode_system(cpu_count: u16, utilization_ppm: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&cpu_count.to_be_bytes());
    payload.extend_from_slice(&0_u16.to_be_bytes());
    payload.extend_from_slice(&utilization_ppm.to_be_bytes());
    encode_record(DOMAIN_SYSTEM, RECORD_SYSTEM, &payload)
}

pub fn encode_processor(id: u16, utilization_ppm: u32, dispatch_us: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(12);
    payload.extend_from_slice(&id.to_be_bytes());
    payload.extend_from_slice(&0_u16.to_be_bytes());
    payload.extend_from_slice(&utilization_ppm.to_be_bytes());
    payload.extend_from_slice(&dispatch_us.to_be_bytes());
    encode_record(DOMAIN_PROCESSOR, RECORD_PROCESSOR, &payload)
}

pub fn encode_storage(allocated: u64, used: u64, rate: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(&allocated.to_be_bytes());
    payload.extend_from_slice(&used.to_be_bytes());
    payload.extend_from_slice(&rate.to_be_bytes());
    encode_record(DOMAIN_STORAGE, RECORD_STORAGE, &payload)
}

pub fn encode_scheduler(dispatch: u32, eligible: u32, dormant: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(12);
    payload.extend_from_slice(&dispatch.to_be_bytes());
    payload.extend_from_slice(&eligible.to_be_bytes());
    payload.extend_from_slice(&dormant.to_be_bytes());
    encode_record(DOMAIN_USER, RECORD_SCHEDULER, &payload)
}

pub fn encode_user(id: &str, depth: u32) -> Result<Vec<u8>> {
    if !valid_userid(id) {
        return Err(Error::new("monitor frame userid is invalid"));
    }
    let mut payload = vec![b' '; 12];
    payload[..id.len()].copy_from_slice(id.as_bytes());
    payload[8..12].copy_from_slice(&depth.to_be_bytes());
    Ok(encode_record(DOMAIN_USER, RECORD_USER_QUEUE, &payload))
}

/// Deterministic multi-domain capture. Seed 1 is the offline fixture used by
/// `--generate-frames` and by the replay tests. The same numbers are produced
/// by the Python generator.
pub fn synthetic_capture(seed: u64) -> Vec<u8> {
    let n = u32::try_from(seed.max(1).min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
    let cpus = u16::try_from(n.saturating_mul(2).min(u32::from(u16::MAX))).unwrap_or(u16::MAX);
    let mut out = Vec::new();
    out.extend(encode_system(cpus, 250_000));
    out.extend(encode_processor(
        0,
        500_000,
        1_000_u32.saturating_add(n.saturating_mul(100)),
    ));
    out.extend(encode_processor(1, 125_000, 2_000));
    out.extend(encode_storage(
        u64::from(n).saturating_mul(4_096),
        u64::from(n).saturating_mul(1_024),
        n.saturating_mul(8),
    ));
    out.extend(encode_scheduler(1, 2, 3));
    out.extend(encode_user("LINUX1", 4).expect("LINUX1 is a valid userid"));
    out.extend(encode_dasd(0x0190, n.saturating_mul(10), 4_096));
    out.extend(encode_frame("LINUX1", u64::from(n).saturating_mul(2_000_000)).expect("LINUX1"));
    out
}

pub fn encode_dasd(device: u16, io_per_sec: u32, bytes_per_sec: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(12);
    payload.extend_from_slice(&device.to_be_bytes());
    payload.extend_from_slice(&0_u16.to_be_bytes());
    payload.extend_from_slice(&io_per_sec.to_be_bytes());
    payload.extend_from_slice(&bytes_per_sec.to_be_bytes());
    encode_record(DOMAIN_DASD, RECORD_DASD, &payload)
}

fn seal(mut raw: Vec<u8>) -> Vec<u8> {
    raw.push(0);
    let length = u16::try_from(raw.len()).expect("monitor frame length fits in u16");
    raw[0..2].copy_from_slice(&length.to_be_bytes());
    let checksum = raw[..raw.len() - 1]
        .iter()
        .fold(0_u8, |acc, byte| acc ^ byte);
    let last = raw.len() - 1;
    raw[last] = checksum;
    raw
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
    fn seed_one_covers_every_domain() {
        let parsed = parse_frames(&synthetic_capture(1));
        assert_eq!(parsed.skipped, 0);
        assert_eq!(parsed.systems[0].cpu_count, 2);
        assert!((parsed.systems[0].utilization - 0.25).abs() < 1e-9);
        assert_eq!(parsed.processors.len(), 2);
        assert_eq!(parsed.processors[0].dispatch_us, 1_100);
        assert_eq!(parsed.storage[0].allocated_pages, 4_096);
        assert_eq!(parsed.schedulers[0].dispatch, 1);
        assert_eq!(parsed.users[0].id, "LINUX1");
        assert_eq!(parsed.users[0].depth, 4);
        assert_eq!(parsed.dasd[0].device, 0x0190);
        assert_eq!(parsed.dasd[0].io_per_sec, 10);
        assert_eq!(parsed.guests[0].cpu_time_seconds, 2.0);
        let mut raw = synthetic_capture(1);
        let guest = encode_frame("LINUX1", 2_000_000).unwrap();
        let at = raw.len() - guest.len();
        raw.splice(at..at, [0xff, 0xfe]);
        let recovered = parse_frames(&raw);
        assert!(recovered.skipped >= 1);
        assert_eq!(recovered.guests[0].cpu_time_seconds, 2.0);
        assert_eq!(recovered.dasd[0].io_per_sec, 10);
    }

    #[test]
    fn frame_round_trip_is_microseconds() {
        let raw = encode_frame("LINUX1", 1_500_000).unwrap();
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.skipped, 0);
        assert_eq!(parsed.truncated, 0);
        assert_eq!(parsed.unknown, 0);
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
    fn a_cut_v1_header_does_not_swallow_a_user_frame() {
        let mut raw = encode_frame("LINUX1", 1_500_000).unwrap()[..8].to_vec();
        raw.extend(encode_user("LINUX1", 3).unwrap());
        let parsed = parse_frames(&raw);
        assert!(parsed.guests.is_empty());
        assert_eq!(parsed.users.len(), 1);
        assert_eq!(parsed.users[0].depth, 3);
        assert_eq!((parsed.skipped, parsed.truncated), (1, 0));
    }

    #[test]
    fn a_cut_v2_header_does_not_borrow_the_next_checksum() {
        let system = encode_system(8, 250_000);
        let mut raw = system[..8].to_vec();
        raw.extend_from_slice(&system);
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.systems.len(), 1);
        assert_eq!(parsed.systems[0].cpu_count, 8);
        assert_eq!(parsed.systems[0].utilization, 0.25);
        assert_eq!((parsed.skipped, parsed.truncated), (0, 1));
    }

    #[test]
    fn a_payload_that_looks_like_a_frame_stays_payload() {
        let allocated = 0x0011_a702_1001_0000;
        let used = 0x0008_0000_0003_d090;
        let raw = encode_storage(allocated, used, 0xee00_0000);
        assert!(hides_a_frame(&raw, 0, raw.len()));
        for tail in [Vec::new(), encode_system(4, 500_000)] {
            let parsed = parse_frames(&[&raw[..], &tail].concat());
            assert_eq!(parsed.storage.len(), 1);
            assert_eq!(parsed.storage[0].allocated_pages, allocated);
            assert_eq!(parsed.storage[0].used_pages, used);
            assert_eq!(parsed.systems.len(), usize::from(!tail.is_empty()));
            assert!(parsed.systems.iter().all(|sample| sample.cpu_count == 4));
            assert_eq!((parsed.skipped, parsed.truncated), (0, 0));
        }
    }

    #[test]
    fn a_payload_that_borrows_from_the_next_frame_stays_payload() {
        // The payload and the first byte of the next frame look like a frame.
        let raw = encode_storage(0xab00_0000_0000_11a7, 0x0210_0100_0000_0000, 0);
        let next = encode_system(8, 250_000);
        let both = [raw.as_slice(), next.as_slice()].concat();
        assert_eq!(known_frame_end(&both, 13), Some(raw.len() + 1));
        let parsed = parse_frames(&both);
        assert_eq!(parsed.storage.len(), 1);
        assert_eq!(parsed.storage[0].allocated_pages, 0xab00_0000_0000_11a7);
        assert_eq!(parsed.systems.len(), 1);
        assert_eq!(parsed.systems[0].cpu_count, 8);
        assert_eq!((parsed.skipped, parsed.truncated), (0, 0));
    }

    #[test]
    fn every_cut_frame_leaves_the_next_two_frames_alone() {
        let frames = [
            encode_system(8, 250_000),
            encode_processor(1, 200_000, 800),
            encode_storage(10, 4, 1),
            encode_scheduler(1, 2, 3),
            encode_user("LINUX1", 3).unwrap(),
            encode_dasd(0x0191, 3, 4),
            encode_frame("LINUX1", 1_500_000).unwrap(),
            encode_record(0x7e, 9, &[]),
        ];
        for cut in &frames {
            for first in &frames {
                for second in &frames {
                    let tail = [first.as_slice(), second.as_slice()].concat();
                    let mut want = parse_frames(&tail);
                    for keep in 1..cut.len() {
                        let mut got = parse_frames(&[&cut[..keep], &tail].concat());
                        assert_eq!(got.skipped + got.truncated, 1, "{cut:?} cut at {keep}");
                        (got.skipped, got.truncated) = (0, 0);
                        (want.skipped, want.truncated) = (0, 0);
                        assert_eq!(got, want, "{cut:?} cut at {keep}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_short_buffer_is_one_skipped_record() {
        let parsed = parse_frames(&[0, 24, MAGIC, 1]);
        assert!(parsed.guests.is_empty());
        assert_eq!(parsed.skipped, 1);
        assert_eq!(parsed.truncated, 0);
        assert_eq!(parse_frames(&[]).skipped, 0);
    }

    #[test]
    fn version_two_domains_round_trip() {
        let mut raw = encode_system(8, 250_000);
        raw.extend(encode_processor(2, 500_000, 1_500));
        raw.extend(encode_storage(1_000, 250, 6));
        raw.extend(encode_scheduler(4, 7, 9));
        raw.extend(encode_user("LINUX1", 3).unwrap());
        raw.extend(encode_dasd(0x0190, 120, 4_096));
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.skipped, 0);
        assert_eq!(parsed.truncated, 0);
        assert_eq!(parsed.unknown, 0);
        assert_eq!(parsed.systems[0].cpu_count, 8);
        assert_eq!(parsed.systems[0].utilization, 0.25);
        assert_eq!(parsed.processors[0].id, 2);
        assert_eq!(parsed.processors[0].utilization, 0.5);
        assert_eq!(parsed.processors[0].dispatch_us, 1_500);
        assert_eq!(parsed.storage[0].allocated_pages, 1_000);
        assert_eq!(parsed.storage[0].used_pages, 250);
        assert_eq!(parsed.storage[0].rate_pages_per_sec, 6);
        assert_eq!(parsed.schedulers[0].dispatch, 4);
        assert_eq!(parsed.schedulers[0].eligible, 7);
        assert_eq!(parsed.schedulers[0].dormant, 9);
        assert_eq!(parsed.users[0].id, "LINUX1");
        assert_eq!(parsed.users[0].depth, 3);
        assert_eq!(parsed.dasd[0].device, 0x0190);
        assert_eq!(parsed.dasd[0].io_per_sec, 120);
        assert_eq!(parsed.dasd[0].bytes_per_sec, 4_096);
    }

    #[test]
    fn unknown_and_short_frames_do_not_hide_the_next_guest() {
        let mut raw = encode_record(0x7e, 9, &[]);
        raw.extend(encode_frame("LINUX1", 1_500_000).unwrap());
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.unknown, 1);
        assert_eq!(parsed.guests.len(), 1);
        assert_eq!(parsed.guests[0].cpu_time_seconds, 1.5);

        let short = encode_record(DOMAIN_SYSTEM, RECORD_SYSTEM, &[]);
        assert!(short.len() < SYSTEM_LEN);
        let mut raw = short;
        raw.extend(encode_frame("LINUX2", 250_000).unwrap());
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.truncated, 1);
        assert!(parsed.systems.is_empty());
        assert_eq!(parsed.guests.len(), 1);
        assert_eq!(parsed.guests[0].id, "LINUX2");
    }

    #[test]
    fn a_checksum_failure_does_not_swallow_the_next_frame() {
        let mut bad = encode_system(8, 250_000);
        let last = bad.len() - 2;
        bad[last] ^= 0xff;
        let mut raw = bad;
        raw.extend(encode_frame("LINUX1", 1_000_000).unwrap());
        let parsed = parse_frames(&raw);
        assert!(parsed.systems.is_empty());
        assert!(parsed.truncated >= 1);
        assert_eq!(parsed.guests.len(), 1);
        assert_eq!(parsed.guests[0].id, "LINUX1");
    }

    #[test]
    fn a_bad_userid_inside_a_framed_record_keeps_the_next_frame() {
        let bad = encode_record(DOMAIN_USER, RECORD_USER_QUEUE, b"BAD ID!!\x00\x00\x00\x03");
        let mut raw = bad;
        raw.extend(encode_dasd(0x0A, 1, 2));
        let parsed = parse_frames(&raw);
        assert!(parsed.users.is_empty());
        assert_eq!(parsed.truncated, 1);
        assert_eq!(parsed.dasd.len(), 1);
        assert_eq!(parsed.dasd[0].device, 0x0A);
    }

    #[test]
    fn every_cut_of_a_processor_frame_still_reaches_the_guest() {
        let processor = encode_processor(2, 500_000, 1_500);
        let guest = encode_frame("LINUX1", 1_500_000).unwrap();
        for cut in 0..=processor.len() {
            let mut raw = processor[..cut].to_vec();
            raw.extend_from_slice(&guest);
            let parsed = parse_frames(&raw);
            assert!(
                parsed
                    .guests
                    .iter()
                    .any(|item| item.id == "LINUX1" && item.cpu_time_seconds == 1.5),
                "cut {cut} hid the guest"
            );
        }
        let system = encode_system(8, 250_000);
        for cut in 1..7 {
            let mut raw = guest[..cut].to_vec();
            raw.extend_from_slice(&system);
            assert!(raw.len() < FRAME_LEN);
            let parsed = parse_frames(&raw);
            assert_eq!(parsed.skipped, 1, "cut {cut} skipped count");
            assert_eq!(parsed.systems.len(), 1, "cut {cut} hid the system frame");
            assert_eq!(parsed.systems[0].cpu_count, 8);
        }
    }

    #[test]
    fn aligned_prefixes_keep_complete_records_and_partial_cuts_do_not_panic() {
        let frames = [
            encode_system(4, 100_000),
            encode_processor(0, 200_000, 800),
            encode_storage(10, 4, 1),
            encode_scheduler(1, 2, 3),
            encode_user("#SYS", 1).unwrap(),
            encode_dasd(0x0191, 3, 4),
            encode_frame("LINUX1", 10).unwrap(),
        ];
        let mut all = Vec::new();
        let mut bounds = vec![0];
        for frame in &frames {
            all.extend_from_slice(frame);
            bounds.push(all.len());
        }
        for (count, end) in bounds.iter().enumerate() {
            let parsed = parse_frames(&all[..*end]);
            let got = parsed.systems.len()
                + parsed.processors.len()
                + parsed.storage.len()
                + parsed.schedulers.len()
                + parsed.users.len()
                + parsed.dasd.len()
                + parsed.guests.len();
            assert_eq!(got, count);
        }
        for end in 0..=all.len() {
            let _ = parse_frames(&all[..end]);
        }
    }

    #[test]
    fn randomized_separators_do_not_drop_planted_frames() {
        let mut state = 0x1234_5678_9abc_def1_u64;
        let mut raw = Vec::new();
        let mut expected = Vec::new();
        for _ in 0..80 {
            let junk_len = (xorshift(&mut state) % 9) as usize;
            for _ in 0..junk_len {
                let mut byte = (xorshift(&mut state) % 256) as u8;
                if byte == MAGIC {
                    byte = 0;
                }
                raw.push(byte);
            }
            let micros = xorshift(&mut state) % 2_000_000;
            raw.extend(encode_frame("LINUX1", micros).unwrap());
            expected.push(micros);
            if xorshift(&mut state) % 2 == 0 {
                raw.extend(encode_record(
                    0x7e,
                    3,
                    &((xorshift(&mut state) as u32).to_be_bytes()),
                ));
            }
        }
        let parsed = parse_frames(&raw);
        assert_eq!(parsed.guests.len(), expected.len());
        for (guest, micros) in parsed.guests.iter().zip(expected) {
            assert_eq!(guest.id, "LINUX1");
            assert_eq!(guest.cpu_time_seconds, micros as f64 / 1_000_000.0);
        }
        let mut noise_state = 0x0fed_cba9_8765_4321_u64;
        for _ in 0..40 {
            let len = (xorshift(&mut noise_state) % 128) as usize;
            let noise: Vec<u8> = (0..len)
                .map(|_| (xorshift(&mut noise_state) % 256) as u8)
                .collect();
            let parsed = parse_frames(&noise);
            assert!(parsed.guests.iter().all(|guest| valid_userid(&guest.id)));
            assert!(parsed.users.iter().all(|user| valid_userid(&user.id)));
        }
    }

    fn xorshift(state: &mut u64) -> u64 {
        let mut value = *state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *state = value;
        value
    }

    #[test]
    fn domain_names_parse_and_reject_unknown_entries() {
        let set = DomainSet::parse("system, processor,dasd").unwrap();
        assert!(set.system());
        assert!(set.processor());
        assert!(set.dasd());
        assert!(!set.guest());
        assert_eq!(set.names(), "system,processor,dasd");
        assert!(DomainSet::parse("all").unwrap().guest());
        assert!(DomainSet::parse("nope").is_err());
        assert!(DomainSet::parse("system,system").is_err());
        assert!(DomainSet::parse("").is_err());
    }
}
