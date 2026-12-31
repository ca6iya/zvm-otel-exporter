# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""OTLP headers, CA bundles, timeouts, and a reload that waits for the POST.

Every token and key in this file is a fixture value, not a real credential.
"""

from __future__ import annotations

import logging
import subprocess
import threading
import time
from dataclasses import replace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from zvm_otel_exporter.app import ExporterApp
from zvm_otel_exporter.config import (
    Config,
    ConfigError,
    OtlpConfig,
    load_config,
    resolve_headers,
    validate,
    validate_otlp,
)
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
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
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
    assert "reloaded OTLP config" not in caplog.text
    assert "OTLP export was off at startup" in caplog.text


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


def _tls_config(protocol: str, port: int, ca: Path) -> OtlpConfig:
    return OtlpConfig(
        enabled=True,
        protocol=protocol,
        endpoint=f"https://localhost:{port}",
        headers={"X-Probe": "tls"},
        insecure=False,
        timeout=2,
        ca_file=str(ca),
    )


def _export(config: OtlpConfig) -> object:
    from opentelemetry.sdk.metrics.export import MetricsData

    from zvm_otel_exporter.otel import LiveOtlpExporter

    exporter = LiveOtlpExporter(config)
    try:
        return exporter.export(MetricsData(resource_metrics=[]))
    finally:
        exporter.shutdown()


@pytest.mark.parametrize("protocol", ["http", "grpc"])
def test_tls_requests_trust_only_the_configured_ca(protocol: str, tmp_path: Path) -> None:
    from opentelemetry.sdk.metrics.export import MetricExportResult

    trusted, other = tmp_path / "trusted.pem", tmp_path / "other.pem"
    _write_ca(trusted)
    _write_ca(other)
    port, seen, stop = (_https_collector if protocol == "http" else _grpcs_collector)(trusted)
    try:
        try:
            refused = _export(_tls_config(protocol, port, other))
        except OSError:
            # OpenTelemetry 1.39 raises the certificate error; the queue keeps the batch.
            refused = MetricExportResult.FAILURE
        assert refused is MetricExportResult.FAILURE
        assert seen == []
        assert _export(_tls_config(protocol, port, trusted)) is MetricExportResult.SUCCESS
        assert seen == ["tls"]
    finally:
        stop()


def _https_collector(cert: Path):
    import ssl

    seen: list[str | None] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            seen.append(self.headers.get("X-Probe"))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, _fmt: str, *_args) -> None:
            return

    class Server(ThreadingHTTPServer):
        def handle_error(self, request, client_address) -> None:  # noqa: ANN001
            return

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, cert.with_suffix(".key"))
    server = Server(("127.0.0.1", 0), Handler)
    server.socket = context.wrap_socket(
        server.socket, server_side=True, do_handshake_on_connect=False
    )
    threading.Thread(target=server.serve_forever, daemon=True).start()

    def stop() -> None:
        server.shutdown()
        server.server_close()

    return server.server_address[1], seen, stop


def _grpcs_collector(cert: Path):
    from concurrent.futures import ThreadPoolExecutor

    import grpc
    from opentelemetry.proto.collector.metrics.v1 import (
        metrics_service_pb2,
        metrics_service_pb2_grpc,
    )

    seen: list[str | None] = []

    class Servicer(metrics_service_pb2_grpc.MetricsServiceServicer):
        def Export(self, request, context):  # noqa: ANN001, N802
            del request
            seen.append(dict(context.invocation_metadata()).get("x-probe"))
            return metrics_service_pb2.ExportMetricsServiceResponse()

    server = grpc.server(ThreadPoolExecutor(max_workers=2))
    metrics_service_pb2_grpc.add_MetricsServiceServicer_to_server(Servicer(), server)
    pair = (cert.with_suffix(".key").read_bytes(), cert.read_bytes())
    port = server.add_secure_port("127.0.0.1:0", grpc.ssl_server_credentials([pair]))
    server.start()
    return port, seen, lambda: server.stop(0).wait()


def _otlp_yaml(ca: Path) -> str:
    return "\n".join(
        [
            "feilong:",
            "  enabled: false",
            "vmcp:",
            "  enabled: true",
            "exporters:",
            "  prometheus: true",
            "  otlp: true",
            "otlp:",
            "  protocol: grpc",
            "  endpoint: https://localhost:4317",
            "  timeout: 1",
            f"  ca_file: {ca}",
        ]
    )


def test_reload_gives_both_exporters_the_same_ca_bytes(monkeypatch, tmp_path: Path) -> None:
    import grpc

    from zvm_otel_exporter.otel import start_logs

    ca, replacement = tmp_path / "ca.pem", tmp_path / "replacement.pem"
    _write_ca(ca)
    _write_ca(replacement)
    path = tmp_path / "exporter.yaml"
    path.write_text(_otlp_yaml(ca), encoding="utf-8")
    args = type("Args", (), {"config": str(path)})()
    config = load_config(args)
    app = ExporterApp(config, args)
    app._otel = start_otel(config.otlp, app.store, export_interval_ms=3_600_000)
    app._logs = start_logs(config.otlp)
    roots: list[bytes] = []
    real = grpc.ssl_channel_credentials

    def swap_after_the_first_use(root_certificates=None, **kwargs):  # noqa: ANN001
        roots.append(root_certificates)
        ca.write_bytes(replacement.read_bytes())
        return real(root_certificates=root_certificates, **kwargs)

    before = ca.read_bytes()
    monkeypatch.setattr(grpc, "ssl_channel_credentials", swap_after_the_first_use)
    try:
        app.reload_config()
    finally:
        app._otel.shutdown()
        app._logs.shutdown()
    assert roots == [before, before]


def test_a_replaced_ca_file_has_no_effect_before_a_reload(tmp_path: Path) -> None:
    from opentelemetry.sdk.metrics.export import MetricExportResult, MetricsData

    from zvm_otel_exporter.otel import LiveOtlpExporter

    ca, other = tmp_path / "ca.pem", tmp_path / "other.pem"
    _write_ca(ca)
    _write_ca(other)
    port, seen, stop = _https_collector(ca)
    exporter = LiveOtlpExporter(_tls_config("http", port, ca))
    try:
        # No connection is open yet, so the first request reads the trust roots.
        ca.write_bytes(b"not a certificate")
        result = exporter.export(MetricsData(resource_metrics=[]))
        assert result is MetricExportResult.SUCCESS
        ca.write_bytes(other.read_bytes())
        build_metric_exporter(_tls_config("http", port, ca)).shutdown()
    finally:
        exporter.shutdown()
        stop()
    assert seen == ["tls"]


@pytest.mark.parametrize("signal", ["METRICS", "LOGS"])
def test_a_credential_provider_keeps_its_own_authentication(monkeypatch, signal: str) -> None:
    import requests
    from opentelemetry.exporter.otlp.proto.http import _common as http_common

    from zvm_otel_exporter.transport import exporter_session

    seen: list[tuple[str | None, str | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            seen.append((self.headers.get("Authorization"), self.headers.get("X-Site")))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, _fmt: str, *_args) -> None:
            return

    class Entry:
        def load(self):  # noqa: ANN201
            return lambda: provider

    def sign(request):  # noqa: ANN001
        request.headers["Authorization"] = "Provider"
        return request

    provider = requests.Session()
    provider.auth = sign
    defaults = dict(provider.headers)
    monkeypatch.delenv("OTEL_PYTHON_EXPORTER_OTLP_HTTP_CREDENTIAL_PROVIDER", raising=False)
    monkeypatch.setenv(f"OTEL_PYTHON_EXPORTER_OTLP_HTTP_{signal}_CREDENTIAL_PROVIDER", "corp")
    monkeypatch.setattr(http_common, "entry_points", lambda **_kwargs: [Entry()])
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    site = {"Authorization": "Configured", "X-Site": "a"}
    session = exporter_session(signal, lambda: dict(site))
    url = f"http://127.0.0.1:{server.server_address[1]}"
    try:
        session.post(url, data=b"")
        site["X-Site"] = "b"
        session.post(url, data=b"")
    finally:
        session.close()
        server.shutdown()
        server.server_close()
    assert seen == [("Provider", "a"), ("Provider", "b")]
    assert provider.auth is sign
    assert dict(provider.headers) == defaults


def _http_server(answer):  # noqa: ANN001, ANN202
    """``answer`` gets the request headers and returns status, headers, body.

    The status is a number, or a number and a reason phrase.
    """

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            status, headers, body = answer(self.headers)
            self.send_response(*(status if isinstance(status, tuple) else (status,)))
            for name, value in headers.items():
                self.send_header(name, value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, _fmt: str, *_args) -> None:
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


@pytest.mark.parametrize("signal", ["METRICS", "LOGS"])
@pytest.mark.parametrize("same_origin", [True, False])
def test_a_redirect_is_refused_and_not_followed(signal: str, same_origin: bool) -> None:
    import requests

    from zvm_otel_exporter.transport import exporter_session

    seen: list[str] = []

    def target(headers):  # noqa: ANN001, ANN202
        seen.append("target " + headers.get("X-Fixture-Key", ""))
        return 200, {}, b""

    other, other_url = _http_server(target)

    def redirect(_headers):  # noqa: ANN001, ANN202
        seen.append("collector")
        return 307, {"Location": "/again" if same_origin else other_url}, b""

    server, url = _http_server(redirect)
    session = exporter_session(signal, lambda: {"X-Fixture-Key": "fixture"})
    try:
        with pytest.raises(requests.TooManyRedirects, match="HTTP 307"):
            session.post(url, data=b"")
    finally:
        session.close()
        for item in (server, other):
            item.shutdown()
            item.server_close()
    assert seen == ["collector"]


def _one_sample_store() -> SnapshotStore:
    store = SnapshotStore()
    sample = Sample("zvm.exporter.up", 1.0, {})
    store.update(Snapshot(samples=(sample,), up=True, stale=False, scraped_at=1))
    return store


def test_a_redirected_batch_is_dropped_not_reported_as_sent() -> None:
    from zvm_otel_exporter.batch import ExporterStats

    calls: list[int] = []

    def redirect(_headers):  # noqa: ANN001, ANN202
        calls.append(1)
        return 307, {"Location": "/again"}, b""

    server, url = _http_server(redirect)
    stats = ExporterStats()
    config = OtlpConfig(enabled=True, protocol="http", endpoint=url, timeout=5)
    runtime = start_otel(config, _one_sample_store(), 3_600_000, stats=stats)
    try:
        runtime.force_flush()
    finally:
        runtime.shutdown()
        server.shutdown()
        server.server_close()
    assert stats.samples_exported == 0
    assert stats.samples_dropped >= 1


def test_an_error_body_or_reason_is_not_logged(caplog) -> None:
    from opentelemetry.sdk.metrics.export import MetricExportResult, MetricsData

    from zvm_otel_exporter.otel import LiveOtlpExporter

    def echo(headers):  # noqa: ANN001, ANN202
        value = headers.get("X-Fixture-Key", "")
        return (400, value), {}, value.encode()

    server, url = _http_server(echo)
    exporter = LiveOtlpExporter(
        OtlpConfig(
            enabled=True, protocol="http", endpoint=url, headers={"X-Fixture-Key": "echoed-value"}
        )
    )
    try:
        result = exporter.export(MetricsData(resource_metrics=[]))
    finally:
        exporter.shutdown()
        server.shutdown()
        server.server_close()
    assert result is MetricExportResult.FAILURE
    assert "400" in caplog.text
    assert "echoed-value" not in caplog.text


def test_a_slow_https_response_body_does_not_outlast_the_timeout(tmp_path: Path) -> None:
    import socket
    import ssl

    from zvm_otel_exporter.otel import LiveLogExporter

    cert = tmp_path / "server.pem"
    _write_ca(cert)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, cert.with_suffix(".key"))
    listener = socket.create_server(("127.0.0.1", 0))
    stop = threading.Event()

    def trickle() -> None:
        with context.wrap_socket(listener.accept()[0], server_side=True) as client:
            client.recv(65536)
            client.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
            try:
                while not stop.wait(0.05):
                    client.sendall(b"x")
            except OSError:
                return

    threading.Thread(target=trickle, daemon=True).start()
    exporter = LiveLogExporter(
        replace(_tls_config("http", listener.getsockname()[1], cert), timeout=0.6)
    )
    results = []

    def send() -> None:
        try:
            results.append(exporter.export([]).name)
        except Exception as exc:  # the oldest SDK passes the timeout on
            results.append(type(exc).__name__)

    worker = threading.Thread(target=send, daemon=True)
    worker.start()
    worker.join(4)
    stop.set()
    listener.close()
    exporter.shutdown(timeout_millis=100)
    assert results in (["FAILURE"], ["Timeout"])


def test_the_callers_shorter_timeout_ends_the_sdk_retries() -> None:
    from opentelemetry.sdk.metrics.export import MetricExportResult, MetricsData

    from zvm_otel_exporter.otel import LiveOtlpExporter

    server, url = _http_server(lambda _headers: (503, {}, b""))
    exporter = LiveOtlpExporter(OtlpConfig(enabled=True, protocol="http", endpoint=url, timeout=10))
    began = time.monotonic()
    try:
        result = exporter.export(MetricsData(resource_metrics=[]), timeout_millis=300)
        took = time.monotonic() - began
    finally:
        exporter.shutdown()
        server.shutdown()
        server.server_close()
    assert result is MetricExportResult.FAILURE
    # The first SDK pause is at least 0.8 s.
    assert took < 0.7


@pytest.mark.parametrize("signal", ["metrics", "logs"])
def test_a_grpc_retry_sends_the_current_token(monkeypatch, signal: str) -> None:
    from concurrent.futures import ThreadPoolExecutor

    import grpc
    from opentelemetry.sdk.metrics.export import MetricsData

    from zvm_otel_exporter.otel import LiveLogExporter, LiveOtlpExporter

    seen: list[str | None] = []

    def export(_request, context):  # noqa: ANN001, ANN202
        seen.append(dict(context.invocation_metadata()).get("authorization"))
        monkeypatch.setenv("TOK", "new")
        if len(seen) == 1:
            context.abort(grpc.StatusCode.UNAVAILABLE, "")
        return b""

    class Any_(grpc.GenericRpcHandler):
        def service(self, _details):  # noqa: ANN001, ANN202
            return grpc.unary_unary_rpc_method_handler(export)

    server = grpc.server(ThreadPoolExecutor(max_workers=2))
    server.add_generic_rpc_handlers((Any_(),))
    port = server.add_insecure_port("127.0.0.1:0")
    server.start()
    monkeypatch.setenv("TOK", "old")
    config = OtlpConfig(
        enabled=True,
        protocol="grpc",
        endpoint=f"http://127.0.0.1:{port}",
        headers={"Authorization": "bearer-env:TOK"},
        insecure=True,
        timeout=8,
    )
    metrics = signal == "metrics"
    exporter = LiveOtlpExporter(config) if metrics else LiveLogExporter(config)
    try:
        result = exporter.export(MetricsData(resource_metrics=[]) if metrics else [])
    finally:
        exporter.shutdown()
        server.stop(0)
    assert result.name == "SUCCESS"
    assert seen == ["Bearer old", "Bearer new"]


@pytest.mark.parametrize("code", ["UNKNOWN", "INVALID_ARGUMENT"])
@pytest.mark.parametrize("signal", ["metrics", "logs"])
def test_a_grpc_error_text_is_not_logged(monkeypatch, caplog, signal: str, code: str) -> None:
    from concurrent.futures import ThreadPoolExecutor

    import grpc
    from opentelemetry.sdk.metrics.export import MetricsData

    from zvm_otel_exporter.otel import LiveLogExporter, LiveOtlpExporter

    def export(_request, context):  # noqa: ANN001, ANN202
        echoed = dict(context.invocation_metadata())["authorization"]
        context.set_trailing_metadata((("x-echo", echoed),))
        context.abort(grpc.StatusCode[code], f"bad header {echoed}")

    class Any_(grpc.GenericRpcHandler):
        def service(self, _details):  # noqa: ANN001, ANN202
            return grpc.unary_unary_rpc_method_handler(export)

    server = grpc.server(ThreadPoolExecutor(max_workers=2))
    server.add_generic_rpc_handlers((Any_(),))
    port = server.add_insecure_port("127.0.0.1:0")
    server.start()
    monkeypatch.setenv("TOK", "echoed-value")
    # The SDK drops a log line that repeats within a few seconds.
    for name in list(logging.Logger.manager.loggerDict):
        if name.startswith("opentelemetry"):
            monkeypatch.setattr(logging.getLogger(name), "filters", [])
    config = OtlpConfig(
        enabled=True,
        protocol="grpc",
        endpoint=f"http://127.0.0.1:{port}",
        headers={"Authorization": "bearer-env:TOK"},
        insecure=True,
        timeout=3,
    )
    metrics = signal == "metrics"
    exporter = LiveOtlpExporter(config) if metrics else LiveLogExporter(config)
    try:
        with caplog.at_level("DEBUG"):
            result = exporter.export(MetricsData(resource_metrics=[]) if metrics else [])
    finally:
        exporter.shutdown()
        server.stop(0)
    assert result.name == "FAILURE"
    assert code in caplog.text
    assert "echoed-value" not in caplog.text


@pytest.mark.parametrize("signal", ["metrics", "logs"])
@pytest.mark.parametrize("bad", ["\x01", "\x7f", "\u00e9"])
def test_a_token_that_grpc_does_not_allow_is_not_logged(monkeypatch, signal: str, bad: str) -> None:
    from opentelemetry.sdk.metrics.export import MetricsData

    from zvm_otel_exporter.otel import LiveLogExporter, LiveOtlpExporter

    monkeypatch.setenv("TOK", f"fixture-secret{bad}value")
    config = OtlpConfig(
        enabled=True,
        protocol="grpc",
        endpoint="http://127.0.0.1:9",
        headers={"Authorization": "bearer-env:TOK"},
        insecure=True,
        timeout=1,
    )
    metrics = signal == "metrics"
    exporter = LiveOtlpExporter(config) if metrics else LiveLogExporter(config)
    try:
        with pytest.raises(ValueError) as caught:
            exporter.export(MetricsData(resource_metrics=[]) if metrics else [])
    finally:
        exporter.shutdown()
    assert str(caught.value) == "OTLP header authorization has a character that gRPC does not allow"


def test_a_grpc_error_keeps_the_retry_delay() -> None:
    import grpc

    from zvm_otel_exporter.transport import _status_only

    class Answer(grpc.RpcError):
        def code(self):  # noqa: ANN202
            return grpc.StatusCode.UNAVAILABLE

        def trailing_metadata(self):  # noqa: ANN202
            return (("x-echo", "secret"), ("google.rpc.retryinfo-bin", b"delay"))

    error = _status_only(Answer("secret"))
    assert error.code() is grpc.StatusCode.UNAVAILABLE
    assert error.trailing_metadata() == (("google.rpc.retryinfo-bin", b"delay"),)
    assert (str(error), error.details()) == ("gRPC UNAVAILABLE", "")


@pytest.mark.parametrize("signal", ["METRICS", "LOGS"])
@pytest.mark.parametrize(
    ("headers", "sent"),
    [({}, "Basic dXNlcjpwYXNz"), ({"authorization": "Bearer own"}, "Bearer own")],
)
def test_a_netrc_login_is_used_without_an_authorization_header(
    monkeypatch, tmp_path: Path, signal: str, headers: dict[str, str], sent: str
) -> None:
    from zvm_otel_exporter.transport import exporter_session

    netrc = tmp_path / "netrc"
    netrc.write_text("machine 127.0.0.1 login user password pass\n", encoding="utf-8")
    netrc.chmod(0o600)
    monkeypatch.setenv("NETRC", str(netrc))
    seen: list[str | None] = []

    def answer(got):  # noqa: ANN001, ANN202
        seen.append(got.get("Authorization"))
        return 200, {}, b""

    server, url = _http_server(answer)
    session = exporter_session(signal, lambda: headers)
    try:
        session.post(url, data=b"", timeout=2)
    finally:
        session.close()
        server.shutdown()
        server.server_close()
    assert seen == [sent]


@pytest.mark.parametrize("name", ["LiveOtlpExporter", "LiveLogExporter"])
def test_shutdown_does_not_wait_for_a_stuck_export(name: str) -> None:
    from zvm_otel_exporter import otel

    exporter = getattr(otel, name)(
        OtlpConfig(enabled=True, protocol="http", endpoint="http://127.0.0.1:9")
    )
    exporter._lock.acquire()  # an export that does not return
    began = time.monotonic()
    exporter.shutdown(timeout_millis=100)
    assert time.monotonic() - began < 1
    exporter._lock.release()


def test_an_http_retry_sends_the_current_token(monkeypatch) -> None:
    from opentelemetry.sdk.metrics.export import MetricExportResult, MetricsData

    from zvm_otel_exporter.otel import LiveOtlpExporter

    seen: list[str | None] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            seen.append(self.headers.get("Authorization"))
            monkeypatch.setenv("TOK", "new")
            self.send_response(503 if len(seen) == 1 else 200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, _fmt: str, *_args) -> None:
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    monkeypatch.setenv("TOK", "old")
    exporter = LiveOtlpExporter(
        OtlpConfig(
            enabled=True,
            protocol="http",
            endpoint=f"http://127.0.0.1:{server.server_address[1]}",
            headers={"Authorization": "bearer-env:TOK"},
            timeout=8,
        )
    )
    try:
        result = exporter.export(MetricsData(resource_metrics=[]))
    finally:
        exporter.shutdown()
        server.shutdown()
        server.server_close()
    assert result is MetricExportResult.SUCCESS
    assert seen == ["Bearer old", "Bearer new"]


@pytest.mark.parametrize(
    "endpoint", ["http://[::1", "[::1", "https://collector:port", "http://collector:99999"]
)
def test_a_malformed_endpoint_is_a_config_error(endpoint: str) -> None:
    errors = validate_otlp(OtlpConfig(enabled=True, endpoint=endpoint))
    assert errors == ["OTLP endpoint has an invalid host or port"]


def test_a_ca_path_that_is_too_long_is_a_config_error() -> None:
    path = "/" + "x" * 256
    errors = validate_otlp(OtlpConfig(enabled=True, endpoint="localhost:4317", ca_file=path))
    assert errors == [f"OTLP CA file not found: {path}"]


def test_reload_refuses_a_new_collector_address(tmp_path: Path, caplog) -> None:
    ca = tmp_path / "ca.pem"
    _write_ca(ca)
    path = tmp_path / "exporter.yaml"
    path.write_text(_otlp_yaml(ca), encoding="utf-8")
    args = type("Args", (), {"config": str(path)})()
    config = load_config(args)
    app = ExporterApp(config, args)
    app._otel = start_otel(config.otlp, app.store, export_interval_ms=3_600_000)
    edited = _otlp_yaml(ca).replace("https://localhost:4317", "http://elsewhere.example:4318")
    edited = edited.replace("timeout: 1", "timeout: 3\n  headers:\n    X-New: token")
    path.write_text(edited, encoding="utf-8")
    try:
        with caplog.at_level("WARNING", logger="zvm_otel_exporter.app"):
            app.reload_config()
        live = app._otel.live._config
    finally:
        app._otel.shutdown()
    assert (live.endpoint, live.timeout) == ("https://localhost:4317", 1)
    assert "X-New" not in live.headers
    assert "reload refused; restart to apply the new OTLP endpoint" in caplog.text
    assert "elsewhere" not in caplog.text


def test_reload_refuses_a_header_value_with_a_leading_space(tmp_path: Path, caplog) -> None:
    from opentelemetry.sdk.metrics.export import MetricExportResult, MetricsData

    server, url = _http_server(lambda _headers: (200, {}, b""))
    path = tmp_path / "exporter.yaml"
    text = (
        "feilong:\n  enabled: false\nvmcp:\n  enabled: true\n"
        "exporters:\n  otlp: true\notlp:\n  protocol: http\n"
        f"  endpoint: {url}\n  headers:\n    X-Fixture-Key: "
    )
    path.write_text(f"{text}first-value\n", encoding="utf-8")
    args = type("Args", (), {"config": str(path)})()
    config = load_config(args)
    app = ExporterApp(config, args)
    app._otel = start_otel(config.otlp, app.store, export_interval_ms=3_600_000)
    path.write_text(f"{text}' second-value'\n", encoding="utf-8")
    try:
        app.reload_config()
        live = app._otel.live
        result = live.export(MetricsData(resource_metrics=[]))
        headers = dict(live._config.headers)
    finally:
        app._otel.shutdown()
        server.shutdown()
        server.server_close()
    assert headers == {"X-Fixture-Key": "first-value"}
    assert result is MetricExportResult.SUCCESS
    assert "config reload failed" in caplog.text
    assert "second-value" not in caplog.text


def _started_app(tmp_path: Path) -> tuple[ExporterApp, Path]:
    path = tmp_path / "exporter.yaml"
    path.write_text(_OTLP_HTTP_YAML.format(timeout=2), encoding="utf-8")
    args = type("Args", (), {"config": str(path)})()
    config = load_config(args)
    app = ExporterApp(config, args)
    app._otel = start_otel(config.otlp, app.store, export_interval_ms=3_600_000)
    return app, path


_OTLP_HTTP_YAML = """\
feilong:
  enabled: false
vmcp:
  enabled: true
exporters:
  otlp: true
otlp:
  protocol: http
  endpoint: http://127.0.0.1:9
  timeout: {timeout}
"""


@pytest.mark.parametrize("timeout", [".inf", ".nan", "1.0e+308", "0", "3601"])
def test_reload_refuses_a_timeout_out_of_range(tmp_path: Path, caplog, timeout: str) -> None:
    app, path = _started_app(tmp_path)
    working = app._otel.live._inner
    path.write_text(_OTLP_HTTP_YAML.format(timeout=timeout), encoding="utf-8")
    try:
        app.reload_config()
        assert app._otel.live._inner is working
        assert app._otel.live._config.timeout == 2
    finally:
        app._otel.shutdown()
    assert "config reload failed" in caplog.text


def test_a_stop_cancels_a_reload_that_waits_for_an_export(monkeypatch, tmp_path: Path) -> None:
    app, path = _started_app(tmp_path)
    live = app._otel.live
    working = live._inner
    built = []
    prepare = app._otel.prepare
    monkeypatch.setattr(
        app._otel, "prepare", lambda *args: built.append(prepare(*args)) or built[0]
    )
    path.write_text(_OTLP_HTTP_YAML.format(timeout=3), encoding="utf-8")
    live._lock.acquire()  # an export that is still running
    try:
        reload = threading.Thread(target=app.reload_config, daemon=True)
        reload.start()
        reload.join(0.3)
        assert reload.is_alive()
        app.stop.set()
        reload.join(2)
        assert not reload.is_alive()
    finally:
        live._lock.release()
        app._otel.shutdown()
    assert live._inner is working
    assert live._config.timeout == 2
    assert built[0]._shutdown


def test_a_stop_cancels_a_reload_when_the_export_ends_first(tmp_path: Path) -> None:
    app, path = _started_app(tmp_path)
    live = app._otel.live
    working = live._inner
    path.write_text(_OTLP_HTTP_YAML.format(timeout=3), encoding="utf-8")
    app.stop.set()  # and no export holds the lock
    try:
        app.reload_config()
        assert live._inner is working
        assert live._config.timeout == 2
        assert live._lock.acquire(timeout=1)
        live._lock.release()
    finally:
        app._otel.shutdown()


def test_a_failed_reload_logs_the_yaml_line_without_the_text(tmp_path: Path, caplog) -> None:
    path = tmp_path / "exporter.yaml"
    path.write_text("feilong:\n  enabled: false\n", encoding="utf-8")
    args = type("Args", (), {"config": str(path)})()
    app = ExporterApp(Config(), args)
    path.write_text("feilong:\n  admin_token: secret-value: [\n", encoding="utf-8")
    with caplog.at_level("ERROR", logger="zvm_otel_exporter.app"):
        app.reload_config()
    assert f"config reload failed for {path} at line 2 (ConfigError)" in caplog.text
    assert "secret-value" not in caplog.text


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
