# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""OTLP queue overflow, retry backoff, and /healthz."""

from __future__ import annotations

import json
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.request
from argparse import Namespace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest
from opentelemetry.sdk.metrics.export import MetricExportResult

from zvm_otel_exporter.batch import Backoff, ExporterStats, QueuedMetricExporter, RetryQueue
from zvm_otel_exporter.config import ConfigError, load_config
from zvm_otel_exporter.otel import SnapshotStore
from zvm_otel_exporter.server import serve


class _Metric:
    def __init__(self, samples: int) -> None:
        self.data = type("Data", (), {"data_points": [object()] * samples})()


class _Scope:
    def __init__(self, samples: int) -> None:
        self.metrics = [_Metric(samples)]


class _Resource:
    def __init__(self, samples: int) -> None:
        self.scope_metrics = [_Scope(samples)]


class _Metrics:
    def __init__(self, samples: int) -> None:
        self.resource_metrics = [_Resource(samples)]


def _wait(predicate, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.01)
    raise AssertionError("timed out")


def test_backoff_doubles_and_resets() -> None:
    backoff = Backoff(0.05, 0.2)
    assert backoff.failure() == pytest.approx(0.05)
    assert backoff.failure() == pytest.approx(0.1)
    assert backoff.failure() == pytest.approx(0.2)
    assert backoff.failure() == pytest.approx(0.2)
    backoff.reset()
    assert backoff.failure() == pytest.approx(0.05)


def test_scrape_duration_is_only_the_catalog_series() -> None:
    from zvm_otel_exporter.models import Sample, Snapshot
    from zvm_otel_exporter.prometheus import render_prometheus

    stats = ExporterStats()
    stats.set_scrape_duration(1.5)
    snapshot = Snapshot(
        samples=(Sample("zvm.exporter.scrape.duration", 0.25, {}),),
        up=True,
        stale=False,
        scraped_at=1,
    )
    text = render_prometheus(snapshot, stats).decode()
    assert text.count("# TYPE zvm_exporter_scrape_duration_seconds") == 1
    assert "zvm_exporter_scrape_duration_seconds" in text
    assert "zvm_exporter_samples_exported_total" in text


def test_in_flight_batch_does_not_let_the_queue_grow() -> None:
    started = threading.Event()
    release = threading.Event()

    def send(_payload: object, _budget: float | None) -> None:
        started.set()
        assert release.wait(2)

    stats = ExporterStats()
    queue = RetryQueue(capacity=1, send=send, stats=stats, initial=0.01, maximum=0.04)
    queue.start()
    try:
        assert queue.push("active", 3) == 0
        assert started.wait(2)
        assert queue.push("extra", 5) == 5
        _duration, exported, dropped, depth = stats.snapshot()
        assert exported == 0
        assert dropped == 5
        assert depth == 1
    finally:
        release.set()
        queue.shutdown(budget_s=1)


def test_queue_drops_the_oldest_batch_when_full() -> None:
    stats = ExporterStats()
    queue = RetryQueue(
        capacity=2,
        send=lambda _payload: None,
        stats=stats,
        initial=0.01,
        maximum=0.04,
    )
    assert queue.push("oldest", 3) == 0
    assert queue.push("middle", 5) == 0
    assert queue.push("newest", 7) == 3
    duration, exported, dropped, depth = stats.snapshot()
    assert duration == 0
    assert exported == 0
    assert dropped == 3
    assert depth == 2


def test_retries_use_exponential_backoff_until_the_send_succeeds() -> None:
    attempts: list[str] = []
    sleeps: list[float] = []

    def send(payload: object, _budget: float | None) -> None:
        attempts.append(str(payload))
        if len(attempts) < 3:
            raise ConnectionError("collector down")

    stats = ExporterStats()
    queue = RetryQueue(
        capacity=4,
        send=send,
        stats=stats,
        initial=0.05,
        maximum=0.2,
        sleeper=sleeps.append,
    )
    queue.start()
    try:
        queue.push("monitor-batch", 4)
        _wait(lambda: stats.snapshot()[1] == 4, 2)
    finally:
        queue.shutdown(budget_s=1)
    assert attempts == ["monitor-batch", "monitor-batch", "monitor-batch"]
    assert sleeps[:2] == pytest.approx([0.05, 0.1])
    assert stats.snapshot()[2:] == (0, 0)


def test_local_collector_reset_then_accepts_the_queued_batch() -> None:
    ready = threading.Event()
    port: dict[str, int] = {}

    def serve_once() -> None:
        listener = socket.socket()
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("127.0.0.1", 0))
        listener.listen(2)
        listener.settimeout(5)
        port["n"] = listener.getsockname()[1]
        ready.set()
        first, _addr = listener.accept()
        first.recv(1024)
        first.close()
        second, _addr = listener.accept()
        second.settimeout(2)
        chunks = b""
        while b"\r\n\r\n" not in chunks:
            piece = second.recv(1024)
            if not piece:
                break
            chunks += piece
        second.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        second.close()
        listener.close()

    thread = threading.Thread(target=serve_once, daemon=True)
    thread.start()
    assert ready.wait(2)

    def send(payload: object, _budget: float | None) -> None:
        body = payload if isinstance(payload, bytes) else str(payload).encode()
        with socket.create_connection(("127.0.0.1", port["n"]), timeout=2) as sock:
            sock.settimeout(2)
            request = (
                f"POST /v1/metrics HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n"
            ).encode() + body
            sock.sendall(request)
            response = sock.recv(256)
        if not response.startswith(b"HTTP/1.1 2"):
            raise ConnectionError("collector rejected the batch")

    sleeps: list[float] = []
    stats = ExporterStats()
    queue = RetryQueue(
        capacity=4,
        send=send,
        stats=stats,
        initial=0.02,
        maximum=0.08,
        sleeper=sleeps.append,
    )
    queue.start()
    try:
        queue.push(b"monitor", 2)
        _wait(lambda: stats.snapshot()[1] == 2, 3)
    finally:
        queue.shutdown(budget_s=1)
    thread.join(timeout=2)
    assert stats.snapshot()[2] == 0
    assert sleeps[0] == pytest.approx(0.02)


class _FakeInner:
    def __init__(self) -> None:
        self.calls = 0
        self.shut = False

    def export(self, metrics_data: object, timeout_millis: int = 1000, **_kwargs: object):
        del timeout_millis
        self.calls += 1
        if self.calls < 3:
            return MetricExportResult.FAILURE
        assert metrics_data.resource_metrics
        return MetricExportResult.SUCCESS

    def shutdown(self, timeout_millis: float = 1000, **_kwargs: object) -> None:
        del timeout_millis
        self.shut = True


def test_wrapper_retries_a_refusing_exporter() -> None:
    inner = _FakeInner()
    sleeps: list[float] = []
    exporter = QueuedMetricExporter(
        inner,
        capacity=4,
        initial=0.01,
        maximum=0.08,
        timeout_millis=1000,
        sleeper=sleeps.append,
    )
    try:
        assert exporter.export(_Metrics(6)) == MetricExportResult.SUCCESS
        assert exporter.force_flush(timeout_millis=2000)
    finally:
        exporter.shutdown(timeout_millis=1000)
    assert inner.calls == 3
    assert inner.shut is True
    assert exporter.stats.snapshot()[1:] == (6, 0, 0)
    assert sleeps[:2] == pytest.approx([0.01, 0.02])


def test_wrapper_snapshots_real_sdk_metrics_data_without_deepcopying_locks(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import copy

    from opentelemetry.attributes import BoundedAttributes
    from opentelemetry.sdk.metrics.export import (
        AggregationTemporality,
        Gauge,
        Metric,
        MetricsData,
        NumberDataPoint,
        ResourceMetrics,
        ScopeMetrics,
        Sum,
    )
    from opentelemetry.sdk.resources import Resource
    from opentelemetry.sdk.util.instrumentation import InstrumentationScope

    monkeypatch.delattr(BoundedAttributes, "__deepcopy__", raising=False)
    resource = Resource.create({"service.name": "zvm-otel-exporter", "zvm.lpar.name": "ZVMLPAR1"})
    scope = InstrumentationScope("zvm-otel-exporter", "0.2.0", attributes={"scope.attr": "v"})
    point_attrs = {"zvm.guest.id": "LINUX1"}
    points = [
        NumberDataPoint(
            attributes=point_attrs,
            start_time_unix_nano=10,
            time_unix_nano=20,
            value=1.5,
        )
    ]
    metrics = [
        Metric(
            name="zvm.guest.cpu.time",
            description="Guest CPU seconds",
            unit="s",
            data=Sum(
                data_points=points,
                aggregation_temporality=AggregationTemporality.CUMULATIVE,
                is_monotonic=True,
            ),
        ),
        Metric(
            name="zvm.exporter.up",
            description="Exporter up",
            unit="1",
            data=Gauge(
                data_points=[
                    NumberDataPoint(
                        attributes=BoundedAttributes(attributes={"host.name": "host1"}),
                        start_time_unix_nano=10,
                        time_unix_nano=20,
                        value=1,
                    )
                ]
            ),
        ),
    ]
    payload = MetricsData(
        resource_metrics=[
            ResourceMetrics(
                resource=resource,
                scope_metrics=[ScopeMetrics(scope=scope, metrics=metrics, schema_url="")],
                schema_url="",
            )
        ]
    )
    with pytest.raises(TypeError):
        copy.deepcopy(payload)

    received: list[MetricsData] = []

    class _CaptureInner:
        def export(self, metrics_data: MetricsData, timeout_millis: int = 1000, **_kwargs: object):
            del timeout_millis
            received.append(metrics_data)
            return MetricExportResult.SUCCESS

        def shutdown(self, timeout_millis: float = 1000, **_kwargs: object) -> None:
            del timeout_millis

    exporter = QueuedMetricExporter(
        _CaptureInner(),
        capacity=4,
        initial=0.01,
        maximum=0.04,
        timeout_millis=1000,
    )
    try:
        assert exporter.export(payload) == MetricExportResult.SUCCESS
        point_attrs["zvm.guest.id"] = "MUTATED"
        points.clear()
        metrics.clear()
        assert exporter.force_flush(timeout_millis=2000)
    finally:
        exporter.shutdown(timeout_millis=1000)

    assert len(received) == 1
    sent = received[0]
    assert sent.resource_metrics[0].resource is resource
    assert sent.resource_metrics[0].scope_metrics[0].scope is scope
    sent_metrics = sent.resource_metrics[0].scope_metrics[0].metrics
    assert len(sent_metrics) == 2
    sent_point = sent_metrics[0].data.data_points[0]
    assert dict(sent_point.attributes) == {"zvm.guest.id": "LINUX1"}
    assert exporter.stats.snapshot()[1:] == (2, 0, 0)


def test_healthz_and_internal_metrics() -> None:
    stats = ExporterStats()
    stats.set_scrape_duration(0.25)
    stats.add_exported(3)
    stats.add_dropped(1)
    stats.set_depth(2)
    httpd = serve("127.0.0.1", 0, SnapshotStore(), stats)
    port = httpd.server_address[1]
    try:
        health = urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz").read()
        assert health == b"ok\n"
        body = urllib.request.urlopen(f"http://127.0.0.1:{port}/metrics").read().decode()
        assert body.count("# TYPE zvm_exporter_scrape_duration_seconds") == 0
        assert "zvm_exporter_samples_exported_total 3.0" in body
        assert "zvm_exporter_samples_dropped_total 1.0" in body
        assert "zvm_exporter_buffer_depth 2.0" in body
        index = urllib.request.urlopen(f"http://127.0.0.1:{port}/").read()
        assert b"/healthz" in index
    finally:
        httpd.shutdown()
        httpd.server_close()


class _Hold(ThreadingHTTPServer):
    def __init__(self) -> None:
        self.bodies: list[bytes] = []
        super().__init__(("127.0.0.1", 0), _HoldHandler)


class _HoldHandler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802
        from opentelemetry.proto.collector.metrics.v1 import metrics_service_pb2

        length = int(self.headers.get("Content-Length") or 0)
        self.server.bodies.append(self.rfile.read(length))  # type: ignore[attr-defined]
        response = metrics_service_pb2.ExportMetricsServiceResponse().SerializeToString()
        self.send_response(200)
        self.send_header("Content-Type", "application/x-protobuf")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)

    def log_message(self, fmt: str, *args) -> None:
        return


def test_sigterm_flushes_queued_otlp(mock_feilong) -> None:
    receiver = _Hold()
    thread = threading.Thread(target=receiver.serve_forever, daemon=True)
    thread.start()
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        listen = probe.getsockname()[1]
    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "zvm_otel_exporter",
            "--feilong-url",
            mock_feilong.url,
            "--feilong-admin-token",
            "test-admin-token",
            "--no-verify-tls",
            "--otlp",
            "--otlp-protocol",
            "http",
            "--otlp-endpoint",
            f"http://127.0.0.1:{receiver.server_address[1]}",
            "--scrape-interval",
            "30",
            "--listen",
            "127.0.0.1",
            "--port",
            str(listen),
            "--log-level",
            "INFO",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    err: list[str] = []

    def _drain() -> None:
        if proc.stderr is not None:
            err.append(proc.stderr.read())

    drain = threading.Thread(target=_drain, daemon=True)
    drain.start()
    try:
        deadline = time.monotonic() + 20
        health = b""
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            try:
                health = urllib.request.urlopen(
                    f"http://127.0.0.1:{listen}/healthz", timeout=1
                ).read()
                break
            except OSError:
                time.sleep(0.1)
        assert health == b"ok\n"
        proc.send_signal(signal.SIGTERM)
        assert proc.wait(timeout=20) == 0
        assert receiver.bodies
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        receiver.shutdown()
        receiver.server_close()
        drain.join(timeout=2)
        assert "test-admin-token" not in "".join(err)


def test_queue_size_is_bounded(tmp_path: Path) -> None:
    path = tmp_path / "config.yaml"
    path.write_text(
        "feilong:\n  url: https://feilong.example\n  admin_token: token-value\n"
        "otlp:\n  enabled: true\n  endpoint: http://127.0.0.1:4317\n  queue_size: 0\n",
        encoding="utf-8",
    )
    with pytest.raises(ConfigError, match="queue size"):
        load_config(Namespace(config=str(path)), environ={})
    path.write_text(
        "feilong:\n  url: https://feilong.example\n  admin_token: token-value\n"
        "otlp:\n  enabled: true\n  endpoint: http://127.0.0.1:4317\n  queue_size: 8\n",
        encoding="utf-8",
    )
    config = load_config(
        Namespace(config=str(path)),
        environ={
            "ZVM_EXPORTER_OTLP_QUEUE_SIZE": "4",
            "ZVM_EXPORTER_OTLP_BACKOFF_INITIAL": "0.5",
            "ZVM_EXPORTER_OTLP_BACKOFF_MAX": "2",
        },
    )
    assert config.otlp.queue_size == 4
    assert config.otlp.backoff_initial == 0.5
    assert config.otlp.backoff_max == 2.0
    path.write_text(
        "feilong:\n  url: https://feilong.example\n  admin_token: token-value\n"
        "otlp:\n  enabled: true\n  endpoint: http://127.0.0.1:4317\n  backoff_initial: .inf\n",
        encoding="utf-8",
    )
    with pytest.raises(ConfigError, match="finite"):
        load_config(Namespace(config=str(path)), environ={})


def test_health_stays_a_json_document() -> None:
    stats = ExporterStats()
    httpd = serve("127.0.0.1", 0, SnapshotStore(), stats)
    port = httpd.server_address[1]
    try:
        payload = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/health").read())
    finally:
        httpd.shutdown()
        httpd.server_close()
    assert payload["status"] == "ok"
    assert payload["feilong"] == "down"
