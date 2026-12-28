# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""OTLP headers, CA bundles, timeouts, and a reload that waits for the POST."""

from __future__ import annotations

import subprocess
import threading
from dataclasses import replace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from zvm_otel_exporter.app import ExporterApp
from zvm_otel_exporter.config import ConfigError, OtlpConfig, load_config, resolve_headers, validate
from zvm_otel_exporter.models import Sample, Snapshot
from zvm_otel_exporter.otel import SnapshotStore, build_metric_exporter, start_otel


def _write_ca(path: Path) -> None:
    subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            str(path.with_suffix(".key")),
            "-out",
            str(path),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=test-ca",
        ],
        check=True,
        capture_output=True,
    )


def test_bearer_token_is_read_from_the_environment(monkeypatch, tmp_path: Path) -> None:
    monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "unit-test-token")
    ca = tmp_path / "ca.pem"
    _write_ca(ca)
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
    assert config.otlp.timeout == 4
    assert config.otlp.ca_file == str(ca)
    build_metric_exporter(config.otlp)


def test_resolve_headers_rejects_whitespace_only_and_control_env_values() -> None:
    with pytest.raises(ConfigError):
        resolve_headers(
            {"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
            {"ZVM_EXPORTER_OTLP_BEARER": "   "},
        )
    with pytest.raises(ConfigError):
        resolve_headers(
            {"X-Api-Key": "env:ZVM_EXPORTER_OTLP_BEARER"},
            {"ZVM_EXPORTER_OTLP_BEARER": " \t "},
        )
    with pytest.raises(ConfigError) as exc_info:
        resolve_headers(
            {"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
            {"ZVM_EXPORTER_OTLP_BEARER": "leaked-secret\r\nInjected: 1"},
        )
    assert "leaked-secret" not in str(exc_info.value)


def test_a_non_pem_ca_bundle_is_rejected(tmp_path: Path) -> None:
    ca = tmp_path / "ca.pem"
    ca.write_text("not a certificate\n", encoding="utf-8")
    path = tmp_path / "config.yaml"
    path.write_text(
        "\n".join(
            [
                "feilong:",
                "  url: https://feilong.example:8080",
                "  admin_token: file-token-value",
                "exporters:",
                "  otlp: true",
                "otlp:",
                "  endpoint: https://collector.example:4318",
                "  protocol: http",
                f"  ca_file: {ca}",
            ]
        ),
        encoding="utf-8",
    )
    with pytest.raises(ConfigError, match="PEM") as raised:
        load_config(type("Args", (), {"config": str(path)})(), environ={})
    assert "not a certificate" not in str(raised.value)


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
    build_metric_exporter(config)


def test_grpc_sends_a_lowercase_authorization_header(monkeypatch) -> None:
    monkeypatch.setenv("ZVM_EXPORTER_OTLP_BEARER", "unit-test-token")
    import grpc
    from opentelemetry.proto.collector.metrics.v1 import (
        metrics_service_pb2,
        metrics_service_pb2_grpc,
    )

    class _Servicer(metrics_service_pb2_grpc.MetricsServiceServicer):
        def __init__(self) -> None:
            self.metadata: dict[str, str] = {}

        def Export(self, request, context):  # noqa: ANN001, N802
            del request
            self.metadata = {item.key: item.value for item in context.invocation_metadata()}
            return metrics_service_pb2.ExportMetricsServiceResponse()

    servicer = _Servicer()
    server = grpc.server(
        __import__("concurrent.futures", fromlist=["ThreadPoolExecutor"]).ThreadPoolExecutor(
            max_workers=2
        )
    )
    metrics_service_pb2_grpc.add_MetricsServiceServicer_to_server(servicer, server)
    port = server.add_insecure_port("127.0.0.1:0")
    server.start()
    config = OtlpConfig(
        enabled=True,
        endpoint=f"http://127.0.0.1:{port}",
        protocol="grpc",
        headers={"Authorization": "bearer-env:ZVM_EXPORTER_OTLP_BEARER"},
        insecure=True,
        timeout=5,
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
        assert runtime.force_flush()
    finally:
        runtime.shutdown()
        server.stop(0)
    assert servicer.metadata.get("authorization") == "Bearer unit-test-token"


def test_each_export_rereads_the_bearer_token(monkeypatch) -> None:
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
        server.release.set()
        worker.join(5)
        assert runtime.force_flush()
    finally:
        server.release.set()
        runtime.shutdown()
        server.shutdown()
        server.server_close()
    assert server.authorizations[0] == "Bearer alpha-token"
    assert server.authorizations[-1] == "Bearer beta-token"


def test_reload_reads_the_env_config_path(monkeypatch, tmp_path: Path, caplog) -> None:
    path = tmp_path / "config.yaml"
    path.write_text(
        "\n".join(
            [
                "feilong:",
                "  enabled: false",
                "vmcp:",
                "  enabled: true",
                "exporters:",
                "  prometheus: true",
                "  otlp: false",
            ]
        ),
        encoding="utf-8",
    )
    monkeypatch.setenv("ZVM_EXPORTER_CONFIG", str(path))
    config = load_config(type("Args", (), {})(), environ={"ZVM_EXPORTER_CONFIG": str(path)})
    app = ExporterApp(config, type("Args", (), {})())
    with caplog.at_level("INFO", logger="zvm_otel_exporter.app"):
        app.reload_config()
    assert "SIGHUP ignored" not in caplog.text
    assert "reloaded OTLP config" in caplog.text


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


def test_env_change_reaches_next_http_request(monkeypatch) -> None:
    from http.server import HTTPServer

    from opentelemetry.sdk.metrics.export import MetricsData

    from zvm_otel_exporter.otel import LiveOtlpExporter

    seen: list[tuple[str | None, str | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            seen.append((self.headers.get("Authorization"), self.headers.get("Content-Type")))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, _fmt: str, *_args) -> None:
            return

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    monkeypatch.setenv("TOK", "old")
    exporter = LiveOtlpExporter(
        OtlpConfig(
            enabled=True,
            protocol="http",
            endpoint=f"http://127.0.0.1:{server.server_address[1]}",
            headers={"Authorization": "bearer-env:TOK"},
        )
    )
    try:
        exporter.export(MetricsData(resource_metrics=[]))
        monkeypatch.setenv("TOK", "new")
        exporter.export(MetricsData(resource_metrics=[]))
    finally:
        exporter.shutdown()
        server.shutdown()
        server.server_close()
    assert [item[0] for item in seen] == ["Bearer old", "Bearer new"]
    assert all(item[1] == "application/x-protobuf" for item in seen)


def test_reload_validates_otlp_when_file_disables_otlp_and_rejects_url_credentials(
    tmp_path: Path, caplog
) -> None:
    path = tmp_path / "exporter.yaml"
    path.write_text(
        "\n".join(
            [
                "feilong:",
                "  enabled: false",
                "vmcp:",
                "  enabled: true",
                "exporters:",
                "  prometheus: true",
                "  otlp: true",
                "otlp:",
                "  protocol: http",
                "  endpoint: http://127.0.0.1:4318",
            ]
        ),
        encoding="utf-8",
    )
    args = type("Args", (), {"config": str(path)})()
    config = load_config(args)
    app = ExporterApp(config, args)
    app._otel = start_otel(config.otlp, app.store, export_interval_ms=3_600_000)
    try:
        path.write_text(
            "\n".join(
                [
                    "feilong:",
                    "  enabled: false",
                    "vmcp:",
                    "  enabled: true",
                    "exporters:",
                    "  prometheus: true",
                    "  otlp: false",
                    "otlp:",
                    "  protocol: http",
                    "  endpoint: ''",
                ]
            ),
            encoding="utf-8",
        )
        with caplog.at_level("ERROR", logger="zvm_otel_exporter.app"):
            app.reload_config()
        assert "config reload failed" in caplog.text
        assert app._otel.live._config.endpoint == "http://127.0.0.1:4318"
    finally:
        app._otel.shutdown()

    with pytest.raises(ConfigError, match="credentials"):
        validate(
            replace(
                config,
                otlp=replace(config.otlp, endpoint="http://user:secret-pass@127.0.0.1:4318"),
            )
        )
    with pytest.raises(ConfigError) as exc_info:
        validate(
            replace(
                config,
                otlp=replace(config.otlp, headers={"Bearer secret-header-leak": "1"}),
            )
        )
    assert "secret-header-leak" not in str(exc_info.value)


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
