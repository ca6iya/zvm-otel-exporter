# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""Process lifecycle: scrape loop, Prometheus server, and OTLP exporter."""

from __future__ import annotations

import logging
import os
import threading
import time

from zvm_otel_exporter.batch import ExporterStats
from zvm_otel_exporter.collector import Collector
from zvm_otel_exporter.config import Config, load_config
from zvm_otel_exporter.events import emit_log_records
from zvm_otel_exporter.feilong import FeilongClient
from zvm_otel_exporter.models import cap_series
from zvm_otel_exporter.otel import SnapshotStore, _shutdown_quiet, start_logs, start_otel
from zvm_otel_exporter.prometheus import render_prometheus
from zvm_otel_exporter.server import ExporterHTTPServer, serve

log = logging.getLogger(__name__)


class ExporterApp:
    def __init__(self, config: Config, args: object | None = None) -> None:
        self.config = config
        self._args = args
        self.stop = threading.Event()
        self.reload = threading.Event()
        self.store = SnapshotStore()
        self.stats = ExporterStats()
        self.client = FeilongClient(config.feilong, config.secrets())
        self.collector = Collector(self.client, config)
        self.httpd: ExporterHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self._otel = None
        self._logs = None
        self._closed = False

    def start(self) -> None:
        if self.config.otlp.enabled:
            interval_ms = max(1000, int(self.config.scrape_interval * 1000))
            self._otel = start_otel(
                self.config.otlp,
                self.store,
                interval_ms,
                self.collector.identity.resource_attributes(),
                self.stats,
            )
            log.info(
                "OTLP export enabled protocol=%s",
                self.config.otlp.protocol,
            )
            if self.config.events.enabled:
                self._logs = start_logs(
                    self.config.otlp,
                    self.collector.identity.resource_attributes(),
                )
        self._publish()
        if self.config.prometheus_enabled:
            self.httpd = serve(
                self.config.server.listen,
                self.config.server.port,
                self.store,
                self.stats,
                self.config.server.metrics_format,
            )
            log.info(
                "Prometheus endpoint http://%s:%s/metrics",
                self.config.server.listen,
                self.httpd.server_address[1],
            )
        self._thread = threading.Thread(target=self._loop, name="scrape", daemon=True)
        self._thread.start()

    def wait(self) -> None:
        while not self.stop.is_set():
            if self.reload.is_set():
                self.reload.clear()
                self.reload_config()
            self.stop.wait(0.2)

    def reload_config(self) -> None:
        """Re-read OTLP headers, timeout, and CA without touching the queue."""

        path = self._config_path()
        if not path:
            log.info("SIGHUP ignored; pass --config to enable reload")
            return
        metric = None
        logs = None
        try:
            loaded = load_config(self._args)
            if self._otel is not None:
                metric = self._otel.prepare(loaded.otlp)
            if self._logs is not None:
                logs = self._logs.prepare(loaded.otlp)
        except Exception as exc:
            _shutdown_quiet(metric)
            _shutdown_quiet(logs)
            log.error("config reload failed for %s (%s)", path, type(exc).__name__)
            return
        if self._otel is not None:
            self._otel.install(metric, loaded.otlp)
        if self._logs is not None:
            self._logs.install(logs, loaded.otlp)
        log.info(
            "reloaded OTLP config timeout=%s headers=%s ca=%s",
            loaded.otlp.timeout,
            len(loaded.otlp.headers),
            "set" if loaded.otlp.ca_file else "unset",
        )

    def _config_path(self) -> str | None:
        path = getattr(self._args, "config", None) if self._args is not None else None
        if path:
            return str(path)
        env_path = os.environ.get("ZVM_EXPORTER_CONFIG", "").strip()
        return env_path or None

    def run_once(self) -> int:
        """Collect once, flush OTLP, and write Prometheus text to stdout."""

        if self.config.otlp.enabled:
            self._otel = start_otel(
                self.config.otlp,
                self.store,
                export_interval_ms=3_600_000,
                resource_attributes=self.collector.identity.resource_attributes(),
                stats=self.stats,
            )
            if self.config.events.enabled:
                self._logs = start_logs(
                    self.config.otlp,
                    self.collector.identity.resource_attributes(),
                )
        snapshot = self._publish()
        if self._otel is not None:
            self._otel.force_flush()
        if self._logs is not None:
            self._logs.force_flush()
        if self.config.prometheus_enabled:
            import sys

            sys.stdout.buffer.write(render_prometheus(snapshot, self.stats))
        self.shutdown()
        return 0 if snapshot.up else 1

    def shutdown(self) -> None:
        if self._closed:
            return
        self._closed = True
        self.stop.set()
        if self.httpd is not None:
            self.httpd.shutdown()
            self.httpd.server_close()
            self.httpd = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None
        if self._otel is not None:
            self._otel.shutdown()
            self._otel = None
        if self._logs is not None:
            self._logs.shutdown()
            self._logs = None
        self.client.close()

    def _publish(self):
        started = time.perf_counter()
        try:
            snapshot = self.collector.collect()
        finally:
            self.stats.set_scrape_duration(time.perf_counter() - started)
        snapshot, omitted = cap_series(snapshot, self.config.max_series)
        if omitted:
            self.stats.add_dropped(omitted)
        self.store.update(snapshot)
        if self._logs is not None and self.collector.events.records:
            emit_log_records(self._logs.logger, self.collector.events.records)
        return snapshot

    def _loop(self) -> None:
        while not self.stop.wait(self.config.scrape_interval):
            try:
                self._publish()
            except Exception as exc:
                log.warning("scrape loop error: %s", exc)
