# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0
"""In-process OTLP receivers, token files, reload, and the metric catalog.

``alpha-token``, ``beta-token``, and ``unit-test-token`` are synthetic
fixtures, not credentials.
"""

from __future__ import annotations

import http.client
import json
import ssl
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import grpc
import pytest
from opentelemetry.proto.collector.metrics.v1 import (
    metrics_service_pb2,
    metrics_service_pb2_grpc,
)

from tests.monitor_codec import decode_frames, project
from zvm_otel_exporter.app import ExporterApp
from zvm_otel_exporter.cli import main
from zvm_otel_exporter.config import Config, OtlpConfig, resolve_headers
from zvm_otel_exporter.mock import load_fixture
from zvm_otel_exporter.models import Sample, Snapshot, cap_series
from zvm_otel_exporter.monitor_frames import synthetic_capture
from zvm_otel_exporter.otel import SnapshotStore, start_otel
from zvm_otel_exporter.server import _select_openmetrics, serve
from zvm_otel_exporter.translate import guest_stat_samples, interface_samples


def test_dump_schema_and_validate_config(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    assert main(["--dump-schema"]) == 0
    catalog = json.loads(capsys.readouterr().out)
    names = {item["name"] for item in catalog["metrics"]}
    assert "zvm.guest.cpu.time" in names
    assert "zvm.host.info" in names
    token = tmp_path / "token"
    token.write_text("unit-test-token\n", encoding="utf-8")
    ca, _cert, _key = _write_certs(tmp_path)
    config = tmp_path / "config.yaml"
    config.write_text(
        "\n".join(
            [
                "feilong:",
                "  enabled: false",
                "vmcp:",
                "  enabled: true",
                "exporters:",
                "  prometheus: false",
                "  otlp: true",
                "otlp:",
                "  endpoint: https://collector.example:4317",
                "  protocol: grpc",
                f"  ca_file: {ca}",
                "  headers:",
                f"    Authorization: bearer-file:{token}",
            ]
        ),
        encoding="utf-8",
    )
    assert main(["--config", str(config), "--validate-config"]) == 0
    assert "configuration ok" in capsys.readouterr().err
    config.write_text(
        "\n".join(
            [
                "feilong:",
                "  enabled: false",
                "vmcp:",
                "  enabled: true",
                "exporters:",
                "  otlp: true",
                "otlp:",
                "  endpoint: https://collector.example:4317",
                "  headers:",
                f"    Authorization: bearer-file:{tmp_path / 'missing-token'}",
            ]
        ),
        encoding="utf-8",
    )
    assert main(["--config", str(config), "--validate-config"]) == 2
    err = capsys.readouterr().err
    assert "bearer token file" in err
    assert "unit-test-token" not in err


@pytest.mark.parametrize(
    ("header", "message"),
    [
        ("bearer-env:ZVM_TEST_UNSET", "ZVM_TEST_UNSET"),
        ("bearer-file:/" + "x" * 256, "bearer token file was not found"),
    ],
)
def test_validate_config_checks_the_token_source(
    header: str, message: str, monkeypatch, tmp_path: Path, capsys
) -> None:
    monkeypatch.delenv("ZVM_TEST_UNSET", raising=False)
    config = tmp_path / "config.yaml"
    config.write_text(
        "feilong:\n  enabled: false\nvmcp:\n  enabled: true\n"
        "exporters:\n  otlp: true\notlp:\n  endpoint: https://collector.example:4317\n"
        f"  headers:\n    Authorization: {header}\n",
        encoding="utf-8",
    )
    assert main(["--config", str(config), "--validate-config"]) == 2
    err = capsys.readouterr().err
    assert message in err
    assert "configuration ok" not in err


@pytest.mark.parametrize(
    ("accept", "openmetrics"),
    [
        ("application/openmetrics-text;q=0.8, text/plain;q=0.5, */*;q=1", True),
        ("*/*;q=1, text/*;q=0.5, application/openmetrics-text;q=0.8", True),
        ("application/openmetrics-text;q=0.5, */*;q=0.8", False),
        ("application/openmetrics-text;q=0.5, text/plain;q=0.8, */*;q=0.1", False),
    ],
)
def test_accept_uses_the_most_specific_range(accept: str, openmetrics: bool) -> None:
    assert _select_openmetrics(accept, "prometheus") is openmetrics


@pytest.mark.parametrize(
    ("accept", "openmetrics"),
    [
        ("application/openmetrics-text;version=0.0.1, text/plain;version=0.0.4;q=0.5", False),
        ("application/openmetrics-text;version=1.0.0, text/plain;version=0.0.4;q=0.5", True),
        ('application/openmetrics-text;version="1.0.0";q=0.5, text/plain;version=1.0.0', True),
        ("text/plain;version=0.0.4", False),
        ("text/*;q=0.5, */*;q=0.1", False),
        ("*/*", True),
        ("text/html, */*;q=0.8", True),
    ],
)
def test_accept_names_a_version_or_plain_text(accept: str, openmetrics: bool) -> None:
    assert _select_openmetrics(accept, "openmetrics") is openmetrics


def test_the_capped_series_do_not_depend_on_collection_order() -> None:
    samples = [Sample("zvm.guest.power.state", 1.0, {"zvm.guest.id": f"G{n}"}) for n in range(6)]
    kept = set()
    for order in (samples, samples[::-1], samples[3:] + samples[:3]):
        snapshot = Snapshot(samples=tuple(order), up=True, stale=False, scraped_at=1)
        capped, omitted = cap_series(snapshot, 2)
        assert omitted == 4
        kept.add(tuple(sample.attributes["zvm.guest.id"] for sample in capped.samples))
    assert kept == {("G0", "G1")}


def test_the_cap_keeps_the_exporter_health_and_other_fixed_series() -> None:
    fixed = [Sample("zvm.exporter.up", 0.0, {}), Sample("zvm.exporter.scrape.stale", 1.0, {})]
    fixed += [Sample("zvm.ssi.member.state", 1.0, {"zvm.ssi.member": n}) for n in ("A", "B")]
    guests = [Sample("zvm.guest.power.state", 1.0, {"zvm.guest.id": f"G{n}"}) for n in range(3)]
    snapshot = Snapshot(samples=(*guests, *fixed), up=False, stale=True, scraped_at=1)
    capped, omitted = cap_series(snapshot, 1)
    assert omitted == 2
    assert capped.samples == (*fixed, guests[0])


def _guests(count: int) -> list[Sample]:
    stats = {f"G{n:03}": load_fixture()["stats"]["LINUX01"] for n in range(count)}
    fields = ("nic_rx", "nic_fr_rx", "nic_fr_rx_err", "nic_fr_rx_dsc")
    counters = {name: 1 for field in fields for name in (field, field.replace("_rx", "_tx"))}
    nics = {name: [{"nic_vdev": vdev, **counters} for vdev in ("0600", "0700")] for name in stats}
    return guest_stat_samples("LPAR", stats) + interface_samples("LPAR", nics)


def test_the_default_cap_fits_the_default_guest_limit() -> None:
    config = Config()
    samples = _guests(config.feilong.max_guests)
    snapshot = Snapshot(samples=tuple(samples), up=True, stale=False, scraped_at=1)
    capped, omitted = cap_series(snapshot, config.max_series)
    assert omitted == 0
    assert capped is snapshot


def test_the_cap_drops_guests_and_not_metrics() -> None:
    samples = _guests(6)
    each = len(samples) // 6
    volume = Sample("zvm.disk_pool.volume.free", 1.0, {"zvm.volume.name": "VOL1"})
    snapshot = Snapshot(samples=(*samples, volume), up=True, stale=False, scraped_at=1)
    capped, omitted = cap_series(snapshot, 1 + 2 * each)
    assert omitted == 4 * each
    assert volume in capped.samples
    kept = [sample for sample in samples if sample.attributes["zvm.guest.id"] in {"G000", "G001"}]
    assert sorted(map(repr, capped.samples)) == sorted(map(repr, [*kept, volume]))


def test_the_cap_logs_how_many_samples_it_omits(caplog: pytest.LogCaptureFixture) -> None:
    config = Config(max_series=2)
    config.feilong.enabled = False
    app = ExporterApp(config)
    samples = [Sample("zvm.guest.up", 1.0, {"zvm.guest.id": f"G{n}"}) for n in range(5)]
    snapshot = Snapshot(samples=tuple(samples), up=True, stale=False, scraped_at=1)
    app.collector.collect = lambda: snapshot  # type: ignore[method-assign]
    try:
        with caplog.at_level("WARNING"):
            app._publish()
    finally:
        app.shutdown()
    assert "max_series 2 reached; 3 samples omitted" in caplog.text


def test_separate_accept_fields_are_read_together() -> None:
    httpd = serve("127.0.0.1", 0, SnapshotStore())
    try:
        connection = http.client.HTTPConnection("127.0.0.1", httpd.server_address[1], timeout=5)
        connection.putrequest("GET", "/metrics")
        connection.putheader("Accept", "text/plain;q=0")
        connection.putheader("Accept", "application/openmetrics-text;q=1")
        connection.endheaders()
        response = connection.getresponse()
        response.read()
        connection.close()
        assert response.headers["Content-Type"].startswith("application/openmetrics-text")
    finally:
        httpd.shutdown()
        httpd.server_close()


@pytest.mark.parametrize("value", ["many", "true", "100.9", ".inf"])
def test_a_max_series_that_is_not_a_number_is_a_config_error(
    monkeypatch, tmp_path: Path, capsys, value: str
) -> None:
    config = tmp_path / "config.yaml"
    config.write_text(f"feilong:\n  enabled: false\nmax_series: {value}\n", encoding="utf-8")
    assert main(["--config", str(config), "--validate-config"]) == 2
    assert "max_series must be a whole number" in capsys.readouterr().err
    monkeypatch.setenv("ZVM_EXPORTER_MAX_SERIES", "many")
    assert main(["--validate-config"]) == 2
    assert "ZVM_EXPORTER_MAX_SERIES must be a whole number" in capsys.readouterr().err


def test_http_rereads_a_bearer_file(tmp_path: Path) -> None:
    token = tmp_path / "token"
    token.write_text("alpha-token\n", encoding="utf-8")
    server = _Collector()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    config = OtlpConfig(
        enabled=True,
        endpoint=f"http://127.0.0.1:{port}/v1/metrics",
        protocol="http",
        headers={"Authorization": f"bearer-file:{token}"},
        insecure=True,
        timeout=5,
    )
    runtime = _runtime(config)
    try:
        assert runtime.force_flush()
        token.write_text("beta-token\n", encoding="utf-8")
        assert runtime.force_flush()
    finally:
        runtime.shutdown()
        server.shutdown()
        server.server_close()
    assert server.authorizations[0] == "Bearer alpha-token"
    assert server.authorizations[-1] == "Bearer beta-token"


def test_https_replay_posts_every_domain(tmp_path: Path) -> None:
    ca, cert, key = _write_certs(tmp_path)
    token = tmp_path / "token"
    token.write_text("unit-test-token\n", encoding="utf-8")
    raw = synthetic_capture(1)
    guest = raw[-24:]
    parsed = decode_frames(raw[:-24] + b"\xff\xfe junk" + guest)
    assert parsed.skipped >= 1
    metrics = project(parsed)
    assert metrics["zvm.monitor.guest.cpu.time{zvm.guest.id=LINUX1}"] == 2
    body = json.dumps({"resourceMetrics": [{"scopeMetrics": [{"metrics": _metrics(metrics)}]}]})
    headers = resolve_headers({"Authorization": f"bearer-file:{token}"})
    server = _TlsCollector(cert, key)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    try:
        import http.client

        context = ssl.create_default_context(cafile=str(ca))
        conn = http.client.HTTPSConnection("localhost", port, timeout=5, context=context)
        conn.request("POST", "/v1/metrics", body=body, headers=headers)
        response = conn.getresponse()
        assert response.status == 200
        response.read()
        conn.close()
    finally:
        server.shutdown()
        server.server_close()
    assert server.authorization == "Bearer unit-test-token"
    posted = server.body.decode()
    for name in (
        "zvm.monitor.system.cpu.count",
        "zvm.monitor.processor.utilization",
        "zvm.monitor.paging.allocated",
        "zvm.monitor.user.queue.depth",
        "zvm.monitor.dasd.io",
        "LINUX1",
        "0190",
    ):
        assert name in posted


def test_grpc_tls_lowercases_a_bearer_file(tmp_path: Path) -> None:
    ca, cert, key = _write_certs(tmp_path)
    token = tmp_path / "token"
    token.write_text("unit-test-token\n", encoding="utf-8")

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
    credentials = grpc.ssl_server_credentials([(key.read_bytes(), cert.read_bytes())])
    port = server.add_secure_port("127.0.0.1:0", credentials)
    server.start()
    config = OtlpConfig(
        enabled=True,
        endpoint=f"https://localhost:{port}",
        protocol="grpc",
        headers={"X-Scope": "kept", "Authorization": f"bearer-file:{token}"},
        insecure=False,
        timeout=5,
        ca_file=str(ca),
    )
    runtime = _runtime(config)
    try:
        assert runtime.force_flush()
    finally:
        runtime.shutdown()
        server.stop(0)
    assert servicer.metadata.get("authorization") == "Bearer unit-test-token"
    assert servicer.metadata.get("x-scope") == "kept"
    assert "Authorization" not in servicer.metadata


def test_failed_reload_keeps_the_exporter(tmp_path: Path, caplog: pytest.LogCaptureFixture) -> None:
    token = tmp_path / "token"
    token.write_text("alpha-token\n", encoding="utf-8")
    server = _Collector()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    port = server.server_address[1]
    config_path = tmp_path / "config.yaml"
    config_path.write_text(_otlp_config(port, token), encoding="utf-8")
    args = type("Args", (), {"config": str(config_path)})()
    loaded = __import__("zvm_otel_exporter.config", fromlist=["load_config"]).load_config(
        args, environ={}
    )
    app = ExporterApp(loaded, args)
    app._otel = start_otel(loaded.otlp, app.store, export_interval_ms=3_600_000)
    app.store.update(
        Snapshot(samples=(Sample("zvm.exporter.up", 1.0, {}),), up=True, stale=False, scraped_at=1)
    )
    config_path.write_text(
        "\n".join(
            [
                "feilong:",
                "  enabled: false",
                "vmcp:",
                "  enabled: true",
                "exporters:",
                "  otlp: true",
                "otlp:",
                "  endpoint: http://127.0.0.1:9/v1/metrics",
                "  protocol: http",
                f"  ca_file: {tmp_path / 'missing-ca.pem'}",
                "  headers:",
                f"    Authorization: bearer-file:{tmp_path / 'missing-token'}",
            ]
        ),
        encoding="utf-8",
    )
    try:
        with caplog.at_level("ERROR"):
            app.reload_config()
        assert "config reload failed" in caplog.text
        token.write_text("beta-token\n", encoding="utf-8")
        assert app._otel.force_flush()
    finally:
        app.shutdown()
        server.shutdown()
        server.server_close()
    assert server.authorizations[-1] == "Bearer beta-token"


def test_openmetrics_and_the_series_cap() -> None:
    samples = [Sample("zvm.host.info", 1.0, {"zvm.host.name": "LPAR"})]
    samples.extend(
        Sample("zvm.guest.cpu.time", float(index), {"zvm.guest.id": f"GUEST{index}"})
        for index in range(6)
    )
    snapshot, omitted = cap_series(
        Snapshot(samples=tuple(samples), up=True, stale=False, scraped_at=1),
        3,
    )
    assert omitted == 3
    assert len(snapshot.samples) == 4
    assert snapshot.samples[0].name == "zvm.host.info"
    store = SnapshotStore()
    store.update(snapshot)
    httpd = serve("127.0.0.1", 0, store, metrics_format="openmetrics")
    try:
        import urllib.request

        port = httpd.server_address[1]
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/metrics", timeout=2) as response:
            body = response.read().decode()
            assert response.headers["Content-Type"].startswith("application/openmetrics-text")
        assert body.rstrip().endswith("# EOF")
        from prometheus_client.openmetrics.parser import text_string_to_metric_families

        families = {family.name: family for family in text_string_to_metric_families(body)}
        assert "zvm_guest_cpu_time_seconds" in families
        assert "zvm_exporter_samples_exported" in families
        assert "zvm_exporter_samples_dropped" in families
        assert "series cap" in families["zvm_exporter_samples_dropped"].documentation

        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/metrics",
            headers={"Accept": "application/openmetrics-text;q=0, text/plain;version=0.0.4;q=1"},
        )
        with urllib.request.urlopen(req, timeout=2) as response:
            prom_body = response.read().decode()
            assert response.headers["Content-Type"].startswith("text/plain")
            assert "series cap" in prom_body
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=2) as response:
            assert response.read() == b"ok\n"
    finally:
        httpd.shutdown()
        httpd.server_close()


def test_bearer_file_validation_includes_bearer_prefix_and_dropped_description(
    tmp_path: Path,
) -> None:
    from zvm_otel_exporter.config import ConfigError, _bearer_file_errors

    over_token = tmp_path / "over-token"
    over_token.write_text("a" * 4090 + "\n", encoding="utf-8")
    assert _bearer_file_errors("Authorization", str(over_token))
    with pytest.raises(ConfigError):
        resolve_headers({"Authorization": f"bearer-file:{over_token}"})

    valid_token = tmp_path / "valid-token"
    valid_token.write_text("a" * 4089 + "\n", encoding="utf-8")
    assert not _bearer_file_errors("Authorization", str(valid_token))
    assert (
        len(resolve_headers({"Authorization": f"bearer-file:{valid_token}"})["Authorization"])
        == 4096
    )


def _runtime(config: OtlpConfig):
    store = SnapshotStore()
    store.update(
        Snapshot(samples=(Sample("zvm.exporter.up", 1.0, {}),), up=True, stale=False, scraped_at=1)
    )
    return start_otel(config, store, export_interval_ms=3_600_000)


def _otlp_config(port: int, token: Path) -> str:
    return "\n".join(
        [
            "feilong:",
            "  enabled: false",
            "vmcp:",
            "  enabled: true",
            "exporters:",
            "  prometheus: false",
            "  otlp: true",
            "otlp:",
            f"  endpoint: http://127.0.0.1:{port}/v1/metrics",
            "  protocol: http",
            "  insecure: true",
            "  timeout: 5",
            "  headers:",
            f"    Authorization: bearer-file:{token}",
        ]
    )


def _metrics(metrics: dict[str, float]) -> list[dict[str, object]]:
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
            {"name": name, "gauge": {"dataPoints": [{"asDouble": value, "attributes": labels}]}}
        )
    return rendered


def _write_certs(directory: Path) -> tuple[Path, Path, Path]:
    ca = directory / "ca.pem"
    ca_key = directory / "ca.key"
    cert = directory / "server.pem"
    key = directory / "server.key"
    csr = directory / "server.csr"
    ext = directory / "server.ext"
    ext.write_text(
        "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n",
        encoding="utf-8",
    )
    subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            str(ca_key),
            "-out",
            str(ca),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=test-ca",
        ],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [
            "openssl",
            "req",
            "-newkey",
            "rsa:2048",
            "-keyout",
            str(key),
            "-out",
            str(csr),
            "-nodes",
            "-subj",
            "/CN=localhost",
        ],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [
            "openssl",
            "x509",
            "-req",
            "-in",
            str(csr),
            "-CA",
            str(ca),
            "-CAkey",
            str(ca_key),
            "-CAcreateserial",
            "-out",
            str(cert),
            "-days",
            "1",
            "-extfile",
            str(ext),
        ],
        check=True,
        capture_output=True,
    )
    return ca, cert, key


class _Collector(ThreadingHTTPServer):
    def __init__(self) -> None:
        self.authorizations: list[str] = []
        self.authorization = ""
        self.body = b""
        super().__init__(("127.0.0.1", 0), _Handler)


class _TlsCollector(_Collector):
    def __init__(self, cert: Path, key: Path) -> None:
        super().__init__()
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        self.socket = context.wrap_socket(self.socket, server_side=True)


class _Handler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802
        server: _Collector = self.server  # type: ignore[assignment]
        length = int(self.headers.get("Content-Length") or 0)
        server.body = self.rfile.read(length)
        server.authorization = self.headers.get("Authorization") or ""
        server.authorizations.append(server.authorization)
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, fmt: str, *args: object) -> None:
        return
