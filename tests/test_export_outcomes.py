# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""Refused, partly accepted, and late OTLP exports, against real servers."""

from __future__ import annotations

import socket
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace

import grpc
import pytest
import requests
from opentelemetry.exporter.otlp.proto.http import _common as http_common
from opentelemetry.proto.collector.metrics.v1 import metrics_service_pb2, metrics_service_pb2_grpc
from opentelemetry.sdk.metrics.export import (
    MetricExporter,
    MetricExportResult,
    PeriodicExportingMetricReader,
)

from zvm_otel_exporter import app as app_module
from zvm_otel_exporter.batch import ExporterStats, QueuedMetricExporter, RetryQueue
from zvm_otel_exporter.config import Config, OtlpConfig
from zvm_otel_exporter.models import Sample, Snapshot
from zvm_otel_exporter.otel import OtelRuntime, SnapshotStore, start_otel
from zvm_otel_exporter.transport import OutcomeRecorder, exporter_session

HTTP_STATUS = {"ok": 200, "partial": 200, "refuse": 400, "busy": 503, "redirect": 307}
CHECK = Path(__file__).parents[1] / ".github/scripts/check-local-identifiers.py"


def _response(answer: str):
    response = metrics_service_pb2.ExportMetricsServiceResponse()
    if answer == "partial":
        response.partial_success.rejected_data_points = 2
    return response


def _http(answers: list[str], seen: list[dict[str, str]] | None = None):
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if seen is not None:
                seen.append({name.lower(): value for name, value in self.headers.items()})
            answer = answers.pop(0)
            status = HTTP_STATUS[answer]
            body = _response(answer).SerializeToString() if status == 200 else b""
            self.send_response(status)
            if answer == "redirect":
                self.send_header("Location", "/again")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, _fmt: str, *_args) -> None:
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1], lambda: (server.shutdown(), server.server_close())


def _grpc(answers: list[str]):
    class Servicer(metrics_service_pb2_grpc.MetricsServiceServicer):
        def Export(self, request, context):  # noqa: ANN001, N802
            del request
            answer = answers.pop(0)
            if answer == "refuse":
                context.abort(grpc.StatusCode.INVALID_ARGUMENT, "no")
            if answer == "busy":
                context.abort(grpc.StatusCode.UNAVAILABLE, "later")
            return _response(answer)

    server = grpc.server(ThreadPoolExecutor(max_workers=2))
    metrics_service_pb2_grpc.add_MetricsServiceServicer_to_server(Servicer(), server)
    port = server.add_insecure_port("127.0.0.1:0")
    server.start()
    return port, lambda: server.stop(0).wait()


def _export(
    protocol: str,
    answers: list[str],
    batches: int,
    reload: bool = False,
    seen: list[dict[str, str]] | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[ExporterStats, list[str]]:
    """Send ``batches`` batches of three samples and return the counters."""

    port, stop = _http(answers, seen) if protocol == "http" else _grpc(answers)
    store = SnapshotStore()
    samples = tuple(Sample("zvm.exporter.up", 1.0, {"n": str(n)}) for n in range(3))
    store.update(Snapshot(samples=samples, up=True, stale=False, scraped_at=1))
    stats = ExporterStats()
    config = OtlpConfig(
        enabled=True,
        endpoint=f"http://127.0.0.1:{port}",
        protocol=protocol,
        insecure=True,
        headers=headers or {},
        timeout=5,
        backoff_initial=0.05,
        backoff_max=0.1,
    )
    runtime = start_otel(config, store, export_interval_ms=3_600_000, stats=stats)
    try:
        if reload:
            runtime.apply(config)
        for _ in range(batches):
            assert runtime.force_flush(8000)
        # Read before shutdown, which collects and sends once more.
        return _copy(stats), list(answers)
    finally:
        answers.append("ok")
        runtime.shutdown()
        stop()


def _copy(stats: ExporterStats) -> ExporterStats:
    copy = ExporterStats()
    _, copy.samples_exported, copy.samples_dropped, copy.buffer_depth = stats.snapshot()
    return copy


@pytest.mark.parametrize("protocol", ["http", "grpc"])
def test_a_refused_batch_does_not_block_the_next_one(protocol: str, caplog) -> None:
    stats, left = _export(protocol, ["refuse", "ok"], batches=2)
    assert left == []
    assert (stats.samples_dropped, stats.samples_exported, stats.buffer_depth) == (3, 3, 0)
    reason = "HTTP 400" if protocol == "http" else "gRPC INVALID_ARGUMENT"
    assert f"OTLP export refused ({reason}); dropped 3 samples" in caplog.text


def test_a_redirect_is_refused_and_not_followed(caplog) -> None:
    stats, left = _export("http", ["redirect", "ok"], batches=1)
    assert left == ["ok"]
    assert (stats.samples_dropped, stats.samples_exported, stats.buffer_depth) == (3, 0, 0)
    assert "OTLP export refused (HTTP 307); dropped 3 samples" in caplog.text


@pytest.mark.parametrize(
    "head",
    [
        "200 OK\r\nContent-Length: 1000",
        "200 OK\r\nConnection: close",
        "307 Moved\r\nLocation: /other\r\nContent-Length: 1000",
    ],
)
def test_a_slow_response_body_does_not_outlast_the_deadline(head: str) -> None:
    listener = socket.create_server(("127.0.0.1", 0))
    stop = threading.Event()

    def trickle() -> None:
        client, _ = listener.accept()
        with client:
            client.recv(65536)
            client.sendall(f"HTTP/1.1 {head}\r\n\r\n".encode())
            try:
                while not stop.wait(0.05):
                    client.sendall(b"x")
            except OSError:
                return

    threading.Thread(target=trickle, daemon=True).start()
    recorder = OutcomeRecorder()
    session = exporter_session("METRICS", dict, recorder)
    recorder.begin(0.5)
    ended: list[BaseException] = []

    def send() -> None:
        try:
            session.post(f"http://127.0.0.1:{listener.getsockname()[1]}/v1/metrics", data=b"")
        except requests.RequestException as exc:
            ended.append(exc)

    worker = threading.Thread(target=send, daemon=True)
    worker.start()
    worker.join(3)
    stop.set()
    listener.close()
    session.close()
    assert [type(exc) for exc in ended] == [requests.Timeout]


def test_a_slow_answer_from_a_provider_hook_does_not_outlast_the_deadline(monkeypatch) -> None:
    listener = socket.create_server(("127.0.0.1", 0))
    url = f"http://127.0.0.1:{listener.getsockname()[1]}/v1/metrics"
    stop = threading.Event()

    def serve() -> None:
        client, _ = listener.accept()
        with client:
            client.recv(65536)
            client.sendall(b"HTTP/1.1 401 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        client, _ = listener.accept()
        with client:
            client.recv(65536)
            client.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
            try:
                while not stop.wait(0.05):
                    client.sendall(b"x")
            except OSError:
                return

    def log_in_again(answer, **_kwargs):  # noqa: ANN001, ANN202
        return (
            requests.post(url, data=b"", stream=True, timeout=1)
            if answer.status_code == 401
            else None
        )

    provider = requests.Session()
    provider.hooks["response"].append(log_in_again)
    monkeypatch.setattr(
        "opentelemetry.exporter.otlp.proto.http._common._load_session_from_envvar",
        lambda *_: provider,
    )
    threading.Thread(target=serve, daemon=True).start()
    recorder = OutcomeRecorder()
    session = exporter_session("METRICS", dict, recorder)
    recorder.begin(0.5)
    ended: list[BaseException] = []

    def send() -> None:
        try:
            session.post(url, data=b"")
        except requests.RequestException as exc:
            ended.append(exc)

    worker = threading.Thread(target=send, daemon=True)
    worker.start()
    worker.join(3)
    stop.set()
    listener.close()
    session.close()
    assert [type(exc) for exc in ended] == [requests.Timeout]


@pytest.mark.parametrize("protocol", ["http", "grpc"])
def test_a_busy_collector_gets_the_same_batch_again(protocol: str) -> None:
    stats, left = _export(protocol, ["busy", "ok"], batches=1)
    assert left == []
    assert (stats.samples_dropped, stats.samples_exported) == (0, 3)


@pytest.mark.parametrize("protocol", ["http", "grpc"])
def test_partly_rejected_samples_are_counted_as_dropped(protocol: str) -> None:
    stats, left = _export(protocol, ["partial"], batches=1)
    assert left == []
    assert (stats.samples_dropped, stats.samples_exported) == (2, 1)


@pytest.mark.parametrize("protocol", ["http", "grpc"])
def test_a_reload_keeps_reporting_refused_and_rejected_samples(protocol: str) -> None:
    stats, left = _export(protocol, ["refuse", "partial"], batches=2, reload=True)
    assert left == []
    assert (stats.samples_dropped, stats.samples_exported) == (5, 1)


class _Slow(MetricExporter):
    def __init__(self, seconds: float) -> None:
        super().__init__()
        self.seconds = seconds
        self.started = threading.Event()
        self.done = threading.Event()
        self.closed = False

    def export(self, metrics_data, timeout_millis: float = 0, **_kwargs):  # noqa: ANN001
        self.started.set()
        time.sleep(self.seconds)
        self.done.set()
        return MetricExportResult.SUCCESS

    def force_flush(self, timeout_millis: float = 0) -> bool:
        return True

    def shutdown(self, timeout_millis: float = 0, **_kwargs) -> None:
        self.closed = True
        self.shutdown_millis = timeout_millis


def _queued(inner: _Slow) -> QueuedMetricExporter:
    return QueuedMetricExporter(inner, capacity=8, initial=0.05, maximum=0.1, timeout_millis=5000)


def test_shutdown_counts_every_batch_before_it_returns(caplog) -> None:
    inner = _Slow(0.6)
    exporter = _queued(inner)
    for _ in range(3):
        exporter._queue.push("batch", 1)
    assert inner.started.wait(2)
    began = time.monotonic()
    exporter.shutdown(timeout_millis=50)
    assert time.monotonic() - began < 0.4
    assert inner.closed
    assert exporter.stats.snapshot()[1:] == (0, 3, 0)
    assert "OTLP shutdown dropped 3 samples" in caplog.text
    assert inner.done.wait(2)
    time.sleep(0.05)
    assert exporter.stats.snapshot()[1:] == (0, 3, 0)


def test_the_last_sends_get_only_the_time_that_is_left() -> None:
    budgets: list[float | None] = []
    first = threading.Event()

    def send(_payload: object, budget: float | None) -> None:
        budgets.append(budget)
        first.set()
        time.sleep(0.1)

    queue = RetryQueue(8, send, ExporterStats(), initial=0.05, maximum=0.1)
    queue.push("a", 1)
    queue.push("b", 1)
    queue.start()
    assert first.wait(2)
    queue.shutdown(budget_s=0.5)
    assert budgets[0] is None
    assert budgets[1] is not None and 0 < budgets[1] <= 0.5


def test_shutdown_keeps_to_the_deadline_the_sdk_reader_passes() -> None:
    inner = _Slow(1.5)
    exporter = _queued(inner)
    reader = PeriodicExportingMetricReader(exporter, export_interval_millis=3_600_000)
    exporter._queue.push("batch", 1)
    assert inner.started.wait(2)
    began = time.monotonic()
    reader.shutdown(timeout_millis=300)
    assert time.monotonic() - began < 0.9
    assert inner.closed
    assert inner.shutdown_millis <= 300
    assert exporter.stats.snapshot()[1:] == (0, 1, 0)


GENERAL = "OTEL_PYTHON_EXPORTER_OTLP_HTTP_CREDENTIAL_PROVIDER"
METRICS = "OTEL_PYTHON_EXPORTER_OTLP_HTTP_METRICS_CREDENTIAL_PROVIDER"


class _ProviderAuth(requests.auth.AuthBase):
    def __init__(self, name: str) -> None:
        self.name = name

    def __call__(self, request):  # noqa: ANN001
        request.headers["X-Provider"] = self.name
        return request


@pytest.mark.parametrize(
    ("variables", "expected"),
    [
        ({}, None),
        ({METRICS: "metrics"}, "metrics"),
        ({GENERAL: "general", METRICS: "metrics"}, "general"),
    ],
)
def test_metrics_use_the_configured_credential_provider(monkeypatch, variables, expected) -> None:
    sessions = {}
    for name in ("general", "metrics"):
        sessions[name] = requests.Session()
        sessions[name].auth = _ProviderAuth(name)

    def entry_points(*, group: str, name: str):
        assert group == "opentelemetry_otlp_credential_provider"
        return [SimpleNamespace(load=lambda: lambda: sessions[name])]

    for variable in (GENERAL, METRICS):
        monkeypatch.delenv(variable, raising=False)
    for variable, name in variables.items():
        monkeypatch.setenv(variable, name)
    monkeypatch.setattr(http_common, "entry_points", entry_points)
    before = {name: dict(session.headers) for name, session in sessions.items()}
    seen: list[dict[str, str]] = []
    stats, left = _export("http", ["partial"], batches=1, seen=seen, headers={"X-Site": "a"})
    assert left == []
    assert (stats.samples_dropped, stats.samples_exported) == (2, 1)
    assert seen[0].get("x-provider") == expected
    assert seen[0]["x-site"] == "a"
    assert seen[0]["content-type"] == "application/x-protobuf"
    # A provider may share its session, so this exporter leaves it as it was.
    assert {name: dict(session.headers) for name, session in sessions.items()} == before


def test_a_missing_credential_provider_stops_the_metric_exporter(monkeypatch) -> None:
    monkeypatch.delenv(GENERAL, raising=False)
    monkeypatch.setenv(METRICS, "not-installed")
    with pytest.raises(RuntimeError, match="not-installed"):
        _export("http", [], batches=0)


def test_a_flush_uses_its_timeout_once() -> None:
    class Provider:
        def force_flush(self, timeout_millis: float) -> bool:
            time.sleep(timeout_millis / 1000)
            return True

    inner = _Slow(1.5)
    exporter = _queued(inner)
    exporter._queue.push("batch", 1)
    began = time.monotonic()
    assert not OtelRuntime(Provider(), exporter, None).force_flush(400)
    assert time.monotonic() - began < 0.7
    exporter.shutdown(timeout_millis=0)


def test_one_shot_output_includes_drops_from_the_final_flush(monkeypatch, capfdbinary) -> None:
    class Runtime:
        def __init__(self, stats: ExporterStats) -> None:
            self.stats = stats

        def force_flush(self) -> bool:
            return False

        def shutdown(self) -> None:
            self.stats.add_dropped(7)

    monkeypatch.setattr(app_module, "start_otel", lambda *_args, stats, **_kwargs: Runtime(stats))
    config = Config()
    config.otlp.enabled = True
    config.prometheus_enabled = True
    app = app_module.ExporterApp(config)
    monkeypatch.setattr(app, "_publish", lambda: Snapshot.empty())
    app.run_once()
    sys.stdout.flush()
    assert b"zvm_exporter_samples_dropped_total 7" in capfdbinary.readouterr().out


def test_the_identifier_check_reads_names_that_are_not_utf8(tmp_path: Path) -> None:
    subprocess.run(["git", "init", "-q", str(tmp_path)], check=True)
    (tmp_path / "plain.txt").write_text("fixture")
    with open(bytes(tmp_path) + b"/valid-\xff.txt", "w") as handle:
        handle.write("fixture")
    subprocess.run(["git", "add", "-A"], cwd=tmp_path, check=True)
    done = subprocess.run(
        [sys.executable, str(CHECK)], cwd=tmp_path, capture_output=True, text=True, check=False
    )
    assert done.returncode == 0, done.stderr
    assert "checked 2 tracked files" in done.stdout
