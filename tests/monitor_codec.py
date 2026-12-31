# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""Decode the synthetic CP Monitor frames described in zvm-agent/schema.

This is the Python side of the frame contract. The Rust decoder in zvm-agent
is what exports. Both sides read the same schema examples.
"""

from __future__ import annotations

from dataclasses import dataclass, field

MAGIC = 0xA7
FRAME_LEN = 24
MAX_FRAME = 4096
MIN_V2 = 9
DOMAIN_SYSTEM = 0x10
DOMAIN_PROCESSOR = 0x11
DOMAIN_STORAGE = 0x12
DOMAIN_USER = 0x13
DOMAIN_DASD = 0x14
SYSTEM_LEN = 17
PROCESSOR_LEN = 21
STORAGE_LEN = 29
SCHEDULER_LEN = 21
USER_LEN = 21
DASD_LEN = 21
V2_LENGTHS = {
    (DOMAIN_SYSTEM, 1): SYSTEM_LEN,
    (DOMAIN_PROCESSOR, 1): PROCESSOR_LEN,
    (DOMAIN_STORAGE, 1): STORAGE_LEN,
    (DOMAIN_USER, 1): SCHEDULER_LEN,
    (DOMAIN_USER, 2): USER_LEN,
    (DOMAIN_DASD, 1): DASD_LEN,
}


@dataclass
class Decode:
    guests: list[tuple[str, float]] = field(default_factory=list)
    systems: list[tuple[int, float]] = field(default_factory=list)
    processors: list[tuple[int, float, int]] = field(default_factory=list)
    storage: list[tuple[int, int, int]] = field(default_factory=list)
    schedulers: list[tuple[int, int, int]] = field(default_factory=list)
    users: list[tuple[str, int]] = field(default_factory=list)
    dasd: list[tuple[int, int, int]] = field(default_factory=list)
    skipped: int = 0
    truncated: int = 0
    unknown: int = 0


def decode_frames(data: bytes) -> Decode:
    """Recover samples. A bad frame does not hide a later intact frame."""

    parsed = Decode()
    index = 0
    in_junk = False
    size = len(data)
    while index < size:
        remaining = size - index
        if remaining < 4:
            if not in_junk:
                parsed.skipped += 1
            break
        magic = data[index + 2]
        version = data[index + 3]
        if magic != MAGIC or version not in (1, 2):
            parsed.skipped, in_junk = _note(parsed.skipped, in_junk)
            index += 1
            continue
        if version == 1:
            if remaining < FRAME_LEN:
                parsed.skipped, in_junk = _note(parsed.skipped, in_junk)
                index += 1
                continue
            frame = data[index : index + FRAME_LEN]
            length = int.from_bytes(frame[0:2], "big")
            if length == FRAME_LEN and frame[4] == 1 and frame[5] == 1:
                in_junk = False
                guest = _guest(frame)
                if guest is not None and not _hides_a_frame(data, index, index + FRAME_LEN):
                    parsed.guests.append(guest)
                    index += FRAME_LEN
                else:
                    parsed.skipped += 1
                    in_junk = True
                    index += 1
                continue
            parsed.skipped, in_junk = _note(parsed.skipped, in_junk)
            index += 1
            continue
        length = int.from_bytes(data[index : index + 2], "big")
        if length < MIN_V2 or length > MAX_FRAME:
            parsed.skipped, in_junk = _note(parsed.skipped, in_junk)
            index += 1
            continue
        if remaining < length:
            parsed.truncated, in_junk = _note(parsed.truncated, in_junk)
            index += 1
            continue
        frame = data[index : index + length]
        if not _checksum_ok(frame):
            parsed.truncated, in_junk = _note(parsed.truncated, in_junk)
            index += 1
            continue
        if _overlaps_later_frames(data, index, index + length):
            parsed.truncated, in_junk = _note(parsed.truncated, in_junk)
            index += 1
            continue
        _take_v2(parsed, frame)
        in_junk = False
        index += length
    return parsed


def project(parsed: Decode) -> dict[str, float]:
    """Metric values in the same shape as the schema example strings."""

    metrics: dict[str, float] = {}
    if parsed.systems:
        count, utilization = parsed.systems[-1]
        metrics["zvm.monitor.system.cpu.count"] = float(count)
        metrics["zvm.monitor.system.cpu.utilization"] = utilization
    if parsed.processors:
        last: dict[int, float] = {}
        dispatch = 0
        for cpu_id, utilization, latency_us in parsed.processors:
            dispatch += latency_us
            last[cpu_id] = utilization
        for cpu_id, utilization in last.items():
            metrics[f"zvm.monitor.processor.utilization{{zvm.processor.id={cpu_id}}}"] = utilization
        metrics["zvm.monitor.dispatch.latency.us"] = float(dispatch)
    if parsed.storage:
        allocated, used, rate = parsed.storage[-1]
        metrics["zvm.monitor.paging.allocated"] = float(allocated)
        metrics["zvm.monitor.paging.used"] = float(used)
        metrics["zvm.monitor.paging.rate"] = float(rate)
        metrics["zvm.monitor.paging.utilization"] = 0.0 if allocated == 0 else used / allocated
    if parsed.schedulers:
        dispatch, eligible, dormant = parsed.schedulers[-1]
        metrics["zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=dispatch}"] = float(dispatch)
        metrics["zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=eligible}"] = float(eligible)
        metrics["zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=dormant}"] = float(dormant)
    users: dict[str, int] = {}
    for userid, depth in parsed.users:
        users[userid] = depth
    for userid, depth in users.items():
        metrics[f"zvm.monitor.user.queue.depth{{zvm.guest.id={userid}}}"] = float(depth)
    dasd: dict[int, tuple[int, int]] = {}
    for device, io_rate, byte_rate in parsed.dasd:
        dasd[device] = (io_rate, byte_rate)
    for device, (io_rate, byte_rate) in dasd.items():
        name = f"{device:04X}"
        metrics[f"zvm.monitor.dasd.io{{zvm.device.id={name}}}"] = float(io_rate)
        metrics[f"zvm.monitor.dasd.throughput{{zvm.device.id={name}}}"] = float(byte_rate)
    guests: dict[str, float] = {}
    for userid, seconds in parsed.guests:
        guests[userid] = seconds
    for userid, seconds in guests.items():
        metrics[f"zvm.monitor.guest.cpu.time{{zvm.guest.id={userid}}}"] = seconds
    return metrics


def bucket_index(bounds: list[float], value: float) -> int:
    for index, bound in enumerate(bounds):
        if value <= bound:
            return index
    return len(bounds)


def _note(counter: int, in_junk: bool) -> tuple[int, bool]:
    if not in_junk:
        return counter + 1, True
    return counter, in_junk


def _hides_a_frame(data: bytes, start: int, end: int) -> bool:
    """Whether an intact known frame starts inside start..end."""

    return any(_known_frame_end(data, at) is not None for at in range(start + 1, end))


def _overlaps_later_frames(data: bytes, start: int, end: int) -> bool:
    """Whether frames that start inside start..end lead past end.

    A frame that ends inside is payload that only looks like one, and so is one
    that runs past an end where the next intact frame starts. Frames of an
    unknown type count as well, unless the cut-off last frame may start at end.
    """

    if _frame_end(data, end) is not None:
        return False
    cut_off = _cut_off_by_the_end(data, end)
    for first in range(start + 1, end):
        if cut_off and _known_frame_end(data, first) is None:
            continue
        at: int | None = first
        while at is not None and at < end:
            at = _frame_end(data, at)
        if at is not None and at > end:
            return True
    return False


def _cut_off_by_the_end(data: bytes, at: int) -> bool:
    """Whether a frame header is at at, and the data ends before its frame does."""

    header = data[at : at + 4]
    if len(header) < 4 or header[2] != MAGIC:
        return False
    length = int.from_bytes(header[:2], "big")
    valid = length == FRAME_LEN if header[3] == 1 else MIN_V2 <= length <= MAX_FRAME
    return header[3] in (1, 2) and valid and at + length > len(data)


def _known_frame_end(data: bytes, at: int) -> int | None:
    end = at + int.from_bytes(data[at : at + 2], "big")
    frame = data[at:end]
    if len(frame) < MIN_V2 or end > len(data) or frame[2] != MAGIC:
        return None
    if frame[3] == 1:
        known = len(frame) == FRAME_LEN and frame[4] == 1 and frame[5] == 1
        return end if known and _guest(frame) is not None else None
    needed = V2_LENGTHS.get((frame[4], frame[5]))
    if frame[3] != 2 or needed is None or not needed <= len(frame) <= MAX_FRAME:
        return None
    if (frame[4], frame[5]) == (DOMAIN_USER, 2) and _userid(frame, 8) is None:
        return None
    return end if _checksum_ok(frame) else None


def _frame_end(data: bytes, at: int) -> int | None:
    """The end of the intact frame at at, of a known or an unknown type."""

    known = _known_frame_end(data, at)
    if known is not None:
        return known
    length = int.from_bytes(data[at : at + 2], "big")
    frame = data[at : at + length]
    if not MIN_V2 <= length <= MAX_FRAME or len(frame) < length:
        return None
    unknown = (frame[4], frame[5]) not in V2_LENGTHS
    intact = frame[2] == MAGIC and frame[3] == 2 and unknown and _checksum_ok(frame)
    return at + length if intact else None


def _checksum_ok(frame: bytes) -> bool:
    if len(frame) < 9:
        return False
    xor = 0
    for byte in frame[:-1]:
        xor ^= byte
    return xor == frame[-1]


def _guest(frame: bytes) -> tuple[str, float] | None:
    micros = int.from_bytes(frame[8:16], "big")
    userid = _userid(frame, 16)
    if userid is None:
        return None
    return userid, micros / 1_000_000.0


def _userid(frame: bytes, offset: int) -> str | None:
    raw = frame[offset : offset + 8]
    try:
        text = raw.decode("utf-8").rstrip(" ")
    except UnicodeDecodeError:
        return None
    if _valid_userid(text):
        return text
    return None


def _valid_userid(userid: str) -> bool:
    if not 1 <= len(userid) <= 8:
        return False
    return userid.isascii() and all(char.isalnum() or char in "$#@" for char in userid)


def _take_v2(parsed: Decode, frame: bytes) -> None:
    domain = frame[4]
    record = frame[5]
    needed = V2_LENGTHS.get((domain, record))
    if needed is None:
        parsed.unknown += 1
        return
    if len(frame) < needed:
        parsed.truncated += 1
        return
    if (domain, record) == (DOMAIN_SYSTEM, 1):
        parsed.systems.append(
            (
                int.from_bytes(frame[8:10], "big"),
                int.from_bytes(frame[12:16], "big") / 1_000_000.0,
            )
        )
    elif (domain, record) == (DOMAIN_PROCESSOR, 1):
        parsed.processors.append(
            (
                int.from_bytes(frame[8:10], "big"),
                int.from_bytes(frame[12:16], "big") / 1_000_000.0,
                int.from_bytes(frame[16:20], "big"),
            )
        )
    elif (domain, record) == (DOMAIN_STORAGE, 1):
        parsed.storage.append(
            (
                int.from_bytes(frame[8:16], "big"),
                int.from_bytes(frame[16:24], "big"),
                int.from_bytes(frame[24:28], "big"),
            )
        )
    elif (domain, record) == (DOMAIN_USER, 1):
        parsed.schedulers.append(
            (
                int.from_bytes(frame[8:12], "big"),
                int.from_bytes(frame[12:16], "big"),
                int.from_bytes(frame[16:20], "big"),
            )
        )
    elif (domain, record) == (DOMAIN_USER, 2):
        userid = _userid(frame, 8)
        if userid is None:
            parsed.truncated += 1
            return
        parsed.users.append((userid, int.from_bytes(frame[16:20], "big")))
    elif (domain, record) == (DOMAIN_DASD, 1):
        parsed.dasd.append(
            (
                int.from_bytes(frame[8:10], "big"),
                int.from_bytes(frame[12:16], "big"),
                int.from_bytes(frame[16:20], "big"),
            )
        )


def parse_expect(text: str) -> dict[str, float]:
    if not text:
        return {}
    metrics: dict[str, float] = {}
    for token in text.split():
        key, value = token.rsplit("=", 1)
        metrics[key] = float(value)
    return metrics
