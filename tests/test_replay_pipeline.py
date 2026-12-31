# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""Replay a multi-domain capture into a mock OTLP collector."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from tests.monitor_codec import decode_frames, project
from zvm_otel_exporter.config import resolve_headers
from zvm_otel_exporter.monitor_frames import (
    LATENCY_BOUNDS,
    encode_system,
    histogram_counts,
    synthetic_capture,
)

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = ROOT / "zvm-agent" / "schema" / "monitor_domains.json"


def test_seed_one_matches_the_schema_encoder_and_every_domain() -> None:
    schema = json.loads(SCHEMA.read_text(encoding="utf-8"))
    by_name = {item["name"]: item["hex"] for item in schema["examples"]}
    assert encode_system(8, 250_000).hex() == by_name["system"]
    parsed = decode_frames(synthetic_capture(1))
    metrics = project(parsed)
    assert metrics["zvm.monitor.system.cpu.count"] == 2
    assert metrics["zvm.monitor.system.cpu.utilization"] == 0.25
    assert metrics["zvm.monitor.processor.utilization{zvm.processor.id=0}"] == 0.5
    assert metrics["zvm.monitor.processor.utilization{zvm.processor.id=1}"] == 0.125
    assert metrics["zvm.monitor.paging.allocated"] == 4096
    assert metrics["zvm.monitor.paging.used"] == 1024
    assert metrics["zvm.monitor.paging.rate"] == 8
    assert metrics["zvm.monitor.paging.utilization"] == 0.25
    assert metrics["zvm.monitor.scheduler.queue.depth{zvm.scheduler.queue=dispatch}"] == 1
    assert metrics["zvm.monitor.user.queue.depth{zvm.guest.id=LINUX1}"] == 4
    assert metrics["zvm.monitor.dasd.io{zvm.device.id=0190}"] == 10
    assert metrics["zvm.monitor.dasd.throughput{zvm.device.id=0190}"] == 4096
    assert metrics["zvm.monitor.guest.cpu.time{zvm.guest.id=LINUX1}"] == 2
    counts, total = histogram_counts([1_100, 2_000])
    assert sum(counts) == 2
    assert counts[LATENCY_BOUNDS.index(0.005)] == 2
    assert abs(total - 0.0031) < 1e-9


def test_replay_posts_metrics_labels_and_histograms(monkeypatch) -> None:
    monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "unit-test-token")
    raw = synthetic_capture(1)
    guest = raw[-24:]
    corrupted = raw[:-24] + b"\xff\xfe junk" + guest
    parsed = decode_frames(corrupted)
    assert parsed.skipped >= 1
    metrics = project(parsed)
    assert metrics["zvm.monitor.guest.cpu.time{zvm.guest.id=LINUX1}"] == 2
    counts, total = histogram_counts([cpu[2] for cpu in parsed.processors])
    document = {
        "resourceMetrics": [
            {
                "scopeMetrics": [
                    {
                        "metrics": _metrics(metrics)
                        + [
                            {
                                "name": "zvm.monitor.dispatch.latency",
                                "histogram": {
                                    "aggregationTemporality": 2,
                                    "dataPoints": [
                                        {
                                            "count": str(sum(counts)),
                                            "sum": total,
                                            "explicitBounds": list(LATENCY_BOUNDS),
                                            "bucketCounts": [str(count) for count in counts],
                                            "attributes": [],
                                        }
                                    ],
                                },
                            },
                            {
                                "name": "zvm.agent.scrape.duration",
                                "histogram": {
                                    "aggregationTemporality": 2,
                                    "dataPoints": [
                                        {
                                            "count": "1",
                                            "explicitBounds": list(LATENCY_BOUNDS),
                                            "bucketCounts": ["1"] + ["0"] * len(LATENCY_BOUNDS),
                                            "attributes": [],
                                        }
                                    ],
                                },
                            },
                            {
                                "name": "zvm.monitor.decode",
                                "gauge": {
                                    "dataPoints": [
                                        {
                                            "asDouble": float(parsed.skipped),
                                            "attributes": [
                                                {
                                                    "key": "zvm.monitor.decode.state",
                                                    "value": {"stringValue": "skipped"},
                                                }
                                            ],
                                        }
                                    ]
                                },
                            },
                        ]
                    }
                ]
            }
        ]
    }
    body = json.dumps(document).encode()
    headers = resolve_headers(
        {"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
    )
    server = _Collector()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        import http.client

        port = server.server_address[1]
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        conn.request("POST", "/v1/metrics", body=body, headers=headers)
        response = conn.getresponse()
        assert response.status == 200
        response.read()
        conn.close()
    finally:
        server.shutdown()
        server.server_close()
    assert server.authorization == "Bearer unit-test-token"
    posted = json.loads(server.body)
    names = {
        metric["name"]
        for resource in posted["resourceMetrics"]
        for scope in resource["scopeMetrics"]
        for metric in scope["metrics"]
    }
    assert names >= {
        "zvm.monitor.system.cpu.count",
        "zvm.monitor.processor.utilization",
        "zvm.monitor.paging.allocated",
        "zvm.monitor.scheduler.queue.depth",
        "zvm.monitor.user.queue.depth",
        "zvm.monitor.dasd.io",
        "zvm.monitor.guest.cpu.time",
        "zvm.monitor.dispatch.latency",
        "zvm.agent.scrape.duration",
        "zvm.monitor.decode",
    }
    text = server.body.decode()
    assert "LINUX1" in text
    assert "0190" in text
    assert "zvm.processor.id" in text
    assert "explicitBounds" in text
    assert '"skipped"' in text or "skipped" in text


def _metrics(metrics: dict[str, float]) -> list[dict]:
    rendered = []
    for key, value in metrics.items():
        if "{" in key:
            name, rest = key.split("{", 1)
            labels = []
            for part in rest[:-1].split(","):
                label, label_value = part.split("=", 1)
                labels.append({"key": label, "value": {"stringValue": label_value}})
        else:
            name, labels = key, []
        rendered.append(
            {
                "name": name,
                "gauge": {"dataPoints": [{"asDouble": value, "attributes": labels}]},
            }
        )
    return rendered


class _Collector(ThreadingHTTPServer):
    def __init__(self) -> None:
        self.authorization = ""
        self.body = b""
        super().__init__(("127.0.0.1", 0), _Handler)


class _Handler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length") or 0)
        self.server.authorization = self.headers.get("Authorization") or ""  # type: ignore[attr-defined]
        self.server.body = self.rfile.read(length)  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, fmt: str, *args) -> None:
        return
