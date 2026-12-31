# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""HTTP server for /metrics and /health.

The process stays healthy when Feilong is down. Scrape failure is reported by
``zvm_exporter_up`` and by the ``feilong`` field of ``/health``, both of which
remain available.
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse

from zvm_otel_exporter.batch import ExporterStats
from zvm_otel_exporter.otel import SnapshotStore
from zvm_otel_exporter.prometheus import (
    CONTENT_TYPE,
    OPENMETRICS_CONTENT_TYPE,
    render_openmetrics,
    render_prometheus,
)


class ExporterHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def serve(
    listen: str,
    port: int,
    store: SnapshotStore,
    stats: ExporterStats | None = None,
    metrics_format: str = "prometheus",
) -> ExporterHTTPServer:
    handler = _handler_class(
        store,
        stats if stats is not None else ExporterStats(),
        metrics_format,
    )
    httpd = ExporterHTTPServer((listen, port), handler)
    thread = threading.Thread(target=httpd.serve_forever, name="http", daemon=True)
    thread.start()
    httpd.serve_thread = thread  # type: ignore[attr-defined]
    return httpd


def _handler_class(
    store: SnapshotStore, stats: ExporterStats, metrics_format: str
) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:  # noqa: N802
            path = urlparse(self.path).path
            if path == "/metrics":
                accept = ", ".join(self.headers.get_all("Accept", []))
                openmetrics = _select_openmetrics(accept, metrics_format)
                if openmetrics:
                    body = render_openmetrics(store.get(), stats)
                    self._send(200, body, OPENMETRICS_CONTENT_TYPE)
                else:
                    body = render_prometheus(store.get(), stats)
                    self._send(200, body, CONTENT_TYPE)
                return
            if path == "/healthz":
                self._send(200, b"ok\n", "text/plain; charset=utf-8")
                return
            if path == "/health":
                snapshot = store.get()
                payload = {
                    "status": "ok",
                    "feilong": "up" if snapshot.up else "down",
                    "stale": snapshot.stale,
                }
                self._send(200, json.dumps(payload).encode("utf-8"), "application/json")
                return
            if path == "/":
                body = b"zvm-otel-exporter\nmetrics: /metrics\nhealth: /health\nhealthz: /healthz\n"
                self._send(200, body, "text/plain; charset=utf-8")
                return
            self._send(404, b"not found\n", "text/plain; charset=utf-8")

        def _send(self, status: int, body: bytes, content_type: str) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, _format: str, *_args) -> None:
            return

    return Handler


# The versions this server writes. A range that asks for another one is skipped.
_VERSIONS = {"application/openmetrics-text": "1.0.0", "text/plain": "0.0.4"}


def _select_openmetrics(accept: str, metrics_format: str) -> bool:
    default_openmetrics = metrics_format == "openmetrics"
    if not accept or not accept.strip():
        return default_openmetrics
    openmetrics_q: float | None = None
    # The most specific range that covers text/plain decides its quality.
    plain: dict[str, float] = {}
    for raw_range in accept.split(","):
        parts = [part.strip() for part in raw_range.split(";") if part.strip()]
        if not parts:
            continue
        media_type = parts[0].lower()
        quality = 1.0
        version = None
        for param in parts[1:]:
            key, sep, val = param.partition("=")
            if sep and key.strip().lower() == "q":
                try:
                    parsed = float(val.strip())
                except ValueError:
                    parsed = 0.0
                quality = parsed if 0.0 <= parsed <= 1.0 else 0.0
            elif sep and key.strip().lower() == "version":
                version = val.strip().strip('"')
        if version is not None and version != _VERSIONS.get(media_type, version):
            continue
        if media_type == "application/openmetrics-text":
            openmetrics_q = quality if openmetrics_q is None else max(openmetrics_q, quality)
        elif media_type in ("text/plain", "text/*", "*/*"):
            plain[media_type] = max(plain.get(media_type, 0.0), quality)
    plain_q = plain.get("text/plain", plain.get("text/*", plain.get("*/*")))
    if openmetrics_q is not None:
        if openmetrics_q <= 0.0:
            return False
        if plain_q is not None and plain_q > openmetrics_q:
            return False
        return True
    if plain.get("text/plain", plain.get("text/*", 0.0)) > 0.0:
        return False
    return default_openmetrics
