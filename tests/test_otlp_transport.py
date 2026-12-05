# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""OTLP headers, CA bundles, timeouts, and a reload that waits for the POST."""

from __future__ import annotations

import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from zvm_otel_exporter.config import ConfigError, OtlpConfig, load_config, resolve_headers
from zvm_otel_exporter.models import Sample, Snapshot
from zvm_otel_exporter.otel import SnapshotStore, build_metric_exporter, start_otel


def test_bearer_token_is_read_from_the_environment(monkeypatch, tmp_path: Path) -> None:
    monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "unit-test-token")
    ca = tmp_path / "ca.pem"
    ca.write_text("placeholder\n", encoding="utf-8")
    path = tmp_path / "config.yaml"
    path.write_text(
        "\n".join(
            [
                "feilong:",
                "  url: https://feilong.example:8080",
                "  admin_token: file-token-value",
                "exporters:",
                "  prometheus: false",
                "  otlp: true",
                "otlp:",
                "  endpoint: https://collector.example:4318",
                "  protocol: http",
                "  timeout: 4",
                f"  ca_file: {ca}",
                "  headers:",
                "    Authorization: bearer-env:ZVM_EXPORTER_OTLP_BEARER",
            ]
        ),
        encoding="utf-8",
    )
    config = load_config(type("Args", (), {"config": str(path)})(), environ={})
    assert config.otlp.headers["Authorization"] == "bearer-env:ZVM_EXPORTER_OTLP_BEARER"
    assert "unit-test-token" not in repr(config)
    assert resolve_headers(config.otlp.headers)["Authorization"] == "Bearer unit-test-token"
    exporter = build_metric_exporter(config.otlp)
    assert exporter._client._headers["authorization"] == "Bearer unit-test-token"
    assert exporter._client._timeout == 4
    assert exporter._client._transport._session.verify == str(ca)


def test_missing_bearer_variable_names_only_the_variable() -> None:
    with pytest.raises(ConfigError, match="ZVM_EXPORTER_OTLP_BEARER") as raised:
        resolve_headers(
            {"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
            environ={},
        )
    assert "Bearer" not in str(raised.value)


def test_grpc_exporter_accepts_a_ca_bundle_and_headers(monkeypatch, tmp_path: Path) -> None:
    monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "unit-test-token")
    ca = Path("/etc/ssl/certs/ca-certificates.crt")
    if not ca.is_file():
        pytest.skip("system CA bundle is not present")
    config = OtlpConfig(
        enabled=True,
        endpoint="https://localhost:4317",
        protocol="grpc",
        headers={"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
        insecure=False,
        timeout=3,
        ca_file=str(ca),
    )
    exporter = build_metric_exporter(config)
    assert exporter._headers == (("Authorization", "Bearer unit-test-token"),)
    assert exporter._credentials is not None
    assert exporter._insecure is False


def test_reload_waits_until_the_active_export_finishes(monkeypatch) -> None:
    monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "alpha-token")
    server = _Hold()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    config = OtlpConfig(
        enabled=True,
        endpoint=f"http://127.0.0.1:{port}",
        protocol="http",
        headers={"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
        insecure=True,
        timeout=8,
    )
    store = SnapshotStore()
    store.update(
        Snapshot(
            samples=(Sample("zvm.exporter.up", 1.0, {}),),
            up=True,
            stale=False,
            scraped_at=1,
        )
    )
    runtime = start_otel(config, store, export_interval_ms=3_600_000)
    try:

        def flush() -> None:
            assert runtime.force_flush()

        worker = threading.Thread(target=flush)
        worker.start()
        assert server.started.wait(5)
        monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "beta-token")
        applied = threading.Event()

        def reload() -> None:
            runtime.apply(
                OtlpConfig(
                    enabled=True,
                    endpoint=config.endpoint,
                    protocol="http",
                    headers=dict(config.headers),
                    insecure=True,
                    timeout=2,
                )
            )
            applied.set()

        reloader = threading.Thread(target=reload)
        reloader.start()
        reloader.join(0.4)
        assert not applied.is_set()
        server.release.set()
        worker.join(5)
        reloader.join(5)
        assert applied.is_set()
        assert runtime.force_flush()
    finally:
        server.release.set()
        runtime.shutdown()
        server.shutdown()
        server.server_close()
    assert server.authorizations[0] == "Bearer alpha-token"
    assert server.authorizations[-1] == "Bearer beta-token"


class _Hold(ThreadingHTTPServer):
    def __init__(self) -> None:
        self.authorizations: list[str] = []
        self.started = threading.Event()
        self.release = threading.Event()
        super().__init__(("127.0.0.1", 0), _HoldHandler)


class _HoldHandler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802
        server: _Hold = self.server  # type: ignore[assignment]
        server.authorizations.append(self.headers.get("Authorization") or "")
        length = int(self.headers.get("Content-Length") or 0)
        if len(server.authorizations) == 1:
            server.started.set()
            server.release.wait(5)
        self.rfile.read(length)
        payload = b""
        try:
            from opentelemetry.proto.collector.metrics.v1 import metrics_service_pb2

            payload = metrics_service_pb2.ExportMetricsServiceResponse().SerializeToString()
        except Exception:
            payload = b""
        self.send_response(200)
        self.send_header("Content-Type", "application/x-protobuf")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, fmt: str, *args) -> None:
        return
