# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""Synthetic CP Monitor captures for offline replay.

The byte layout matches ``zvm-agent``. This module does not open
``/dev/monreader``. Seed 1 is the capture ``--generate-frames`` writes.
"""

from __future__ import annotations

MAGIC = 0xA7
FRAME_LEN = 24
DOMAIN_SYSTEM = 0x10
DOMAIN_PROCESSOR = 0x11
DOMAIN_STORAGE = 0x12
DOMAIN_USER = 0x13
DOMAIN_DASD = 0x14

LATENCY_BOUNDS = (
    0.0001,
    0.0005,
    0.001,
    0.005,
    0.01,
    0.025,
    0.05,
    0.1,
    0.25,
    0.5,
    1.0,
    2.5,
    5.0,
)


def synthetic_capture(seed: int = 1) -> bytes:
    """Every decoded domain, with values derived from ``seed``.

    Seed 1 is system CPUs 2 at 0.25 utilization, processors 0 and 1,
    4096 allocated paging pages, scheduler depths 1/2/3, userid LINUX1 at
    depth 4, DASD 0190, and 2.0 guest CPU seconds.
    """

    n = min(max(1, seed), 0xFFFFFFFF)
    cpus = min(n * 2, 0xFFFF)
    parts = [
        encode_system(cpus, 250_000),
        encode_processor(0, 500_000, min(1_000 + n * 100, 0xFFFFFFFF)),
        encode_processor(1, 125_000, 2_000),
        encode_storage(n * 4_096, n * 1_024, min(n * 8, 0xFFFFFFFF)),
        encode_scheduler(1, 2, 3),
        encode_user("LINUX1", 4),
        encode_dasd(0x0190, min(n * 10, 0xFFFFFFFF), 4_096),
        encode_guest("LINUX1", n * 2_000_000),
    ]
    return b"".join(parts)


def encode_guest(userid: str, microseconds: int) -> bytes:
    if not _valid_userid(userid):
        raise ValueError("monitor frame userid is invalid")
    raw = bytearray(b" " * FRAME_LEN)
    raw[0:2] = FRAME_LEN.to_bytes(2, "big")
    raw[2] = MAGIC
    raw[3] = 1
    raw[4] = 1
    raw[5] = 1
    raw[8:16] = microseconds.to_bytes(8, "big")
    raw[16 : 16 + len(userid)] = userid.encode("ascii")
    return bytes(raw)


def encode_system(cpu_count: int, utilization_ppm: int) -> bytes:
    payload = cpu_count.to_bytes(2, "big") + (0).to_bytes(2, "big")
    payload += utilization_ppm.to_bytes(4, "big")
    return _encode_record(DOMAIN_SYSTEM, 1, payload)


def encode_processor(cpu_id: int, utilization_ppm: int, dispatch_us: int) -> bytes:
    payload = cpu_id.to_bytes(2, "big") + (0).to_bytes(2, "big")
    payload += utilization_ppm.to_bytes(4, "big") + dispatch_us.to_bytes(4, "big")
    return _encode_record(DOMAIN_PROCESSOR, 1, payload)


def encode_storage(allocated: int, used: int, rate: int) -> bytes:
    payload = allocated.to_bytes(8, "big") + used.to_bytes(8, "big") + rate.to_bytes(4, "big")
    return _encode_record(DOMAIN_STORAGE, 1, payload)


def encode_scheduler(dispatch: int, eligible: int, dormant: int) -> bytes:
    payload = dispatch.to_bytes(4, "big") + eligible.to_bytes(4, "big") + dormant.to_bytes(4, "big")
    return _encode_record(DOMAIN_USER, 1, payload)


def encode_user(userid: str, depth: int) -> bytes:
    if not _valid_userid(userid):
        raise ValueError("monitor frame userid is invalid")
    payload = bytearray(b" " * 12)
    payload[: len(userid)] = userid.encode("ascii")
    payload[8:12] = depth.to_bytes(4, "big")
    return _encode_record(DOMAIN_USER, 2, bytes(payload))


def encode_dasd(device: int, io_per_sec: int, bytes_per_sec: int) -> bytes:
    payload = device.to_bytes(2, "big") + (0).to_bytes(2, "big")
    payload += io_per_sec.to_bytes(4, "big") + bytes_per_sec.to_bytes(4, "big")
    return _encode_record(DOMAIN_DASD, 1, payload)


def histogram_counts(samples_us: list[int]) -> tuple[list[int], float]:
    """Explicit latency buckets, in the same bounds the Rust agent exports."""

    counts = [0] * (len(LATENCY_BOUNDS) + 1)
    total = 0.0
    for micros in samples_us:
        seconds = micros / 1_000_000
        total += seconds
        counts[_bucket(seconds)] += 1
    return counts, total


def _bucket(seconds: float) -> int:
    for index, bound in enumerate(LATENCY_BOUNDS):
        if seconds <= bound:
            return index
    return len(LATENCY_BOUNDS)


def _encode_record(domain: int, record: int, payload: bytes) -> bytes:
    raw = bytearray(b"\x00\x00")
    raw += bytes((MAGIC, 2, domain, record, 0, 0))
    raw += payload
    raw.append(0)
    raw[0:2] = len(raw).to_bytes(2, "big")
    checksum = 0
    for byte in raw[:-1]:
        checksum ^= byte
    raw[-1] = checksum
    return bytes(raw)


def _valid_userid(userid: str) -> bool:
    if not 1 <= len(userid) <= 8:
        return False
    return all(char.isalnum() or char in "$#@" for char in userid)
