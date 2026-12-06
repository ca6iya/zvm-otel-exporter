# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""Render a snapshot as Prometheus text exposition."""

from __future__ import annotations

from prometheus_client import CollectorRegistry, generate_latest
from prometheus_client.core import CounterMetricFamily, GaugeMetricFamily

from zvm_otel_exporter.batch import ExporterStats
from zvm_otel_exporter.catalog import CATALOG, prometheus_label, prometheus_name
from zvm_otel_exporter.models import Sample, Snapshot, samples_for_export

CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8"
OPENMETRICS_CONTENT_TYPE = "application/openmetrics-text; version=1.0.0; charset=utf-8"


class SnapshotCollector:
    """Prometheus collector that reads the latest snapshot."""

    def __init__(self, snapshot: Snapshot) -> None:
        self._snapshot = snapshot

    def collect(self):
        grouped: dict[str, list[Sample]] = {}
        for sample in samples_for_export(self._snapshot):
            grouped.setdefault(sample.name, []).append(sample)
        for name in sorted(grouped):
            defn = CATALOG[name]
            labels = [prometheus_label(label) for label in defn.labels]
            family_type = CounterMetricFamily if defn.type == "counter" else GaugeMetricFamily
            family = family_type(prometheus_name(defn), defn.description, labels=labels)
            ordered = sorted(
                grouped[name],
                key=lambda sample: tuple(
                    str(sample.attributes.get(label, "")) for label in defn.labels
                ),
            )
            for sample in ordered:
                values = [str(sample.attributes.get(label, "")) for label in defn.labels]
                family.add_metric(values, sample.value)
            yield family


def render_openmetrics(snapshot: Snapshot, stats: ExporterStats | None = None) -> bytes:
    """Prometheus text plus the OpenMetrics end marker."""

    body = render_prometheus(snapshot, stats)
    if not body.endswith(b"\n"):
        body += b"\n"
    return body + b"# EOF\n"


def render_prometheus(snapshot: Snapshot, stats: ExporterStats | None = None) -> bytes:
    registry = CollectorRegistry(auto_describe=False)
    registry.register(SnapshotCollector(snapshot))
    body = generate_latest(registry)
    if stats is not None:
        body += render_internal(stats)
    return body


def render_internal(stats: ExporterStats) -> bytes:
    _duration, exported, dropped, depth = stats.snapshot()
    text = (
        "# HELP zvm_exporter_samples_exported_total Samples the OTLP collector accepted.\n"
        "# TYPE zvm_exporter_samples_exported_total counter\n"
        f"zvm_exporter_samples_exported_total {exported:.1f}\n"
        "# HELP zvm_exporter_samples_dropped_total Samples dropped because the OTLP queue was full"
        " or shutdown ran out of time.\n"
        "# TYPE zvm_exporter_samples_dropped_total counter\n"
        f"zvm_exporter_samples_dropped_total {dropped:.1f}\n"
        "# HELP zvm_exporter_buffer_depth OTLP batches waiting for the collector.\n"
        "# TYPE zvm_exporter_buffer_depth gauge\n"
        f"zvm_exporter_buffer_depth {depth:.1f}\n"
    )
    return text.encode("utf-8")
