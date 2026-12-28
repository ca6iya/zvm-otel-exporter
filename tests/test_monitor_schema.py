# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""Schema coverage for the synthetic CP Monitor domains.

CI runs this file on Python 3.11 and 3.12. The Rust decoder checks the same
example bytes.
"""

from __future__ import annotations

import json
import random
from pathlib import Path

from tests.monitor_codec import bucket_index, decode_frames, parse_expect, project

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = ROOT / "zvm-agent" / "schema" / "monitor_domains.json"

REQUIRED = {
    "zvm.monitor.guest.cpu.time",
    "zvm.monitor.system.cpu.count",
    "zvm.monitor.system.cpu.utilization",
    "zvm.monitor.processor.utilization",
    "zvm.monitor.paging.allocated",
    "zvm.monitor.paging.used",
    "zvm.monitor.paging.rate",
    "zvm.monitor.paging.utilization",
    "zvm.monitor.scheduler.queue.depth",
    "zvm.monitor.user.queue.depth",
    "zvm.monitor.dasd.io",
    "zvm.monitor.dasd.throughput",
    "zvm.monitor.dispatch.latency",
    "zvm.monitor.decode",
    "zvm.agent.scrape.duration",
}


def _schema() -> dict:
    return json.loads(SCHEMA.read_text(encoding="utf-8"))


def _metric_names(schema: dict) -> set[str]:
    names = {schema["decode"]["name"]}
    names.update(item["name"] for item in schema["histograms"])
    for domain in schema["domains"]:
        for record in domain["records"]:
            names.update(metric["name"] for metric in record["metrics"])
    return names


def test_schema_covers_every_decoded_monitor_metric() -> None:
    schema = _schema()
    assert schema["magic"] == 0xA7
    assert schema["temporality"] == {"cumulative": 2, "delta": 1}
    assert schema["decode"]["states"] == [
        "skipped",
        "truncated",
        "unknown",
        "disabled",
        "cardinality",
    ]
    assert schema["decode"]["type"] == "gauge"
    names = _metric_names(schema)
    assert names == REQUIRED
    kinds = {}
    for domain in schema["domains"]:
        for record in domain["records"]:
            assert record["length"] >= 8
            for metric in record["metrics"]:
                kinds[metric["name"]] = metric["type"]
                assert metric["unit"]
    assert kinds["zvm.monitor.guest.cpu.time"] == "counter"
    assert kinds["zvm.monitor.system.cpu.utilization"] == "gauge"
    assert kinds["zvm.monitor.paging.rate"] == "gauge"
    histograms = schema["histograms"]
    assert {item["name"] for item in histograms} == {
        "zvm.monitor.dispatch.latency",
        "zvm.agent.scrape.duration",
    }
    bounds = [item["bounds_seconds"] for item in histograms]
    assert bounds[0] == bounds[1]
    assert bounds[0] == sorted(bounds[0])
    assert len(bounds[0]) == len(set(bounds[0]))
    assert bucket_index(bounds[0], 0.001) == bounds[0].index(0.001)
    assert bucket_index(bounds[0], 0.0015) == bounds[0].index(0.005)
    assert bucket_index(bounds[0], 10.0) == len(bounds[0])


def test_schema_examples_round_trip() -> None:
    schema = _schema()
    seen = set()
    for example in schema["examples"]:
        seen.add(example["name"])
        parsed = decode_frames(bytes.fromhex(example["hex"]))
        assert parsed.skipped == example["skipped"], example["name"]
        assert parsed.truncated == example["truncated"], example["name"]
        assert parsed.unknown == example["unknown"], example["name"]
        got = project(parsed)
        expect = parse_expect(example["expect"])
        assert got.keys() == expect.keys(), example["name"]
        for key, value in expect.items():
            assert abs(got[key] - value) < 1e-9, key
    assert "rich" in seen
    assert "prefix-then-guest" in seen
    assert "short-then-guest" in seen


def test_every_prefix_and_random_separator_keeps_later_records() -> None:
    schema = _schema()
    by_name = {item["name"]: bytes.fromhex(item["hex"]) for item in schema["examples"]}
    rich = by_name["rich"]
    for end in range(len(rich) + 1):
        decode_frames(rich[:end])
    parsed = decode_frames(rich)
    assert project(parsed)["zvm.monitor.guest.cpu.time{zvm.guest.id=LINUX1}"] == 1.5

    system = by_name["system"]
    guest = by_name["guest"]
    rng = random.Random(1)
    for _ in range(40):
        junk = bytes(0 if byte == 0xA7 else byte for byte in rng.randbytes(rng.randrange(0, 12)))
        parsed = decode_frames(junk + system + junk + guest + junk)
        metrics = project(parsed)
        assert metrics["zvm.monitor.system.cpu.count"] == 8
        assert metrics["zvm.monitor.guest.cpu.time{zvm.guest.id=LINUX1}"] == 1.5

    truncated_v1_then_system = bytes([0, 24, 0xA7, 1]) + system
    assert len(truncated_v1_then_system) < 24
    parsed = decode_frames(truncated_v1_then_system)
    assert parsed.skipped == 1
    assert project(parsed)["zvm.monitor.system.cpu.count"] == 8


def test_a_cut_header_does_not_swallow_the_next_frame() -> None:
    by_name = {item["name"]: bytes.fromhex(item["hex"]) for item in _schema()["examples"]}
    system, guest = by_name["system"], by_name["guest"]

    parsed = decode_frames(system[:8] + system)
    assert parsed.systems == decode_frames(system).systems
    assert (parsed.skipped, parsed.truncated) == (0, 1)

    body = bytes([0, 21, 0xA7, 2, 0x13, 2, 0, 0]) + b"LINUX1  " + (3).to_bytes(4, "big")
    checksum = 0
    for byte in body:
        checksum ^= byte
    parsed = decode_frames(guest[:8] + body + bytes([checksum]))
    assert parsed.guests == []
    assert parsed.users == [("LINUX1", 3)]
    assert (parsed.skipped, parsed.truncated) == (1, 0)


def test_a_userid_outside_ascii_is_skipped() -> None:
    guest = bytes.fromhex(
        next(item["hex"] for item in _schema()["examples"] if item["name"] == "guest")
    )
    assert decode_frames(guest).guests == [("LINUX1", 1.5)]
    parsed = decode_frames(guest[:16] + "é".encode() + b" " * 6)
    assert parsed.guests == []
    assert parsed.skipped == 1
