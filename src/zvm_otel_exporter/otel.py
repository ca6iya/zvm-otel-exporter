# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""OpenTelemetry metrics export over OTLP/gRPC and OTLP/HTTP.

Instruments are observable gauges and counters. Callbacks read the latest
scrape snapshot, so Prometheus and OTLP publish the same numbers.
"""

from __future__ import annotations

import inspect
import logging
import os
import ssl
import tempfile
import threading
import time
from collections.abc import Callable, Iterable
from dataclasses import dataclass, replace
from urllib.parse import urlsplit, urlunsplit

from opentelemetry.exporter.otlp.proto.grpc.metric_exporter import (
    OTLPMetricExporter as GrpcExporter,
)
from opentelemetry.metrics import CallbackOptions, Observation
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import MetricExporter, PeriodicExportingMetricReader
from opentelemetry.sdk.resources import Resource

from zvm_otel_exporter import __version__
from zvm_otel_exporter.batch import ExporterStats, QueuedMetricExporter
from zvm_otel_exporter.catalog import CATALOG
from zvm_otel_exporter.config import (
    ConfigError,
    OtlpConfig,
    resolve_headers,
    validate_otlp,
)
from zvm_otel_exporter.models import samples_for_export
from zvm_otel_exporter.transport import OutcomeRecorder, exporter_session, wrap_grpc

log = logging.getLogger(__name__)


class SnapshotStore:
    """Thread-safe holder for the latest scrape."""

    def __init__(self) -> None:
        import threading

        self._lock = threading.Lock()
        from zvm_otel_exporter.models import Snapshot

        self._snapshot = Snapshot.empty()

    def update(self, snapshot) -> None:  # noqa: ANN001
        with self._lock:
            self._snapshot = snapshot

    def get(self):  # noqa: ANN201
        with self._lock:
            return self._snapshot


@dataclass
class OtelRuntime:
    provider: MeterProvider
    exporter: QueuedMetricExporter
    live: LiveOtlpExporter

    def force_flush(self, timeout_millis: int = 10000) -> bool:
        deadline = time.monotonic() + timeout_millis / 1000
        collected = self.provider.force_flush(timeout_millis=timeout_millis)
        remaining = max(0.0, deadline - time.monotonic())
        drained = self.exporter.force_flush(timeout_millis=remaining * 1000)
        return collected is not False and drained

    def shutdown(self) -> None:
        self.provider.shutdown()

    def prepare(self, config: OtlpConfig, ca: CaBundle | None = None):
        return build_metric_exporter(config, ca, self.live.recorder)

    def install(self, inner, config: OtlpConfig, stop: threading.Event | None = None) -> bool:
        """Swap a prepared exporter after the in-flight export returns.

        When ``stop`` is set first, the prepared exporter is closed instead
        and the result is false.
        """

        installed = self.live.install(inner, config, stop)
        if installed:
            self.exporter.set_timeout_millis(max(1, int(config.timeout * 1000)))
        return installed

    def apply(self, config: OtlpConfig) -> None:
        self.install(self.prepare(config), config)


def logs_endpoint(endpoint: str, protocol: str) -> str:
    """Same normalization as metrics, with the ``/v1/logs`` path."""

    raw = metrics_endpoint(endpoint, protocol)
    return raw.replace("/v1/metrics", "/v1/logs")


@dataclass
class LogRuntime:
    provider: object
    logger: object
    live: LiveLogExporter

    def force_flush(self, timeout_millis: int = 10000) -> bool:
        return self.provider.force_flush(timeout_millis=timeout_millis)

    def shutdown(self) -> None:
        self.provider.shutdown()

    def prepare(self, config: OtlpConfig, ca: CaBundle | None = None):
        return build_log_exporter(config, ca)

    def install(self, inner, config: OtlpConfig, stop: threading.Event | None = None) -> bool:
        return self.live.install(inner, config, stop)

    def apply(self, config: OtlpConfig) -> None:
        self.install(self.prepare(config), config)


def start_logs(
    config: OtlpConfig,
    resource_attributes: dict[str, str] | None = None,
) -> LogRuntime:
    """OTLP logs for state-change events. Uses the SDK already installed."""

    from opentelemetry.sdk._logs import LoggerProvider
    from opentelemetry.sdk._logs.export import BatchLogRecordProcessor

    live = LiveLogExporter(config)
    exporter = live
    provider = LoggerProvider(
        resource=Resource.create(
            {
                "service.name": "zvm-otel-exporter",
                "service.version": __version__,
                **{key: value for key, value in (resource_attributes or {}).items() if value},
            }
        )
    )
    provider.add_log_record_processor(BatchLogRecordProcessor(exporter))
    logger = provider.get_logger("zvm-otel-exporter", __version__)
    return LogRuntime(provider, logger, live)


def metrics_endpoint(endpoint: str, protocol: str) -> str:
    """Normalize an OTLP endpoint.

    HTTP exporters need the signal path ``/v1/metrics``. A base URL such as
    ``https://{env}.live.dynatrace.com/api/v2/otlp`` receives that suffix.
    gRPC endpoints gain an ``http://`` scheme when the caller passed host:port.
    """

    raw = endpoint.strip()
    if "://" not in raw:
        raw = "http://" + raw
    if protocol == "grpc":
        return raw
    parts = urlsplit(raw)
    path = parts.path.rstrip("/")
    if not path.endswith("/v1/metrics"):
        path = f"{path}/v1/metrics" if path else "/v1/metrics"
    return urlunsplit((parts.scheme, parts.netloc, path, parts.query, ""))


def start_otel(
    config: OtlpConfig,
    store: SnapshotStore,
    export_interval_ms: int,
    resource_attributes: dict[str, str] | None = None,
    stats: ExporterStats | None = None,
) -> OtelRuntime:
    recorder = OutcomeRecorder()
    live = LiveOtlpExporter(config, recorder)
    exporter = QueuedMetricExporter(
        live,
        capacity=config.queue_size,
        initial=config.backoff_initial,
        maximum=config.backoff_max,
        timeout_millis=max(1, int(config.timeout * 1000)),
        stats=stats,
        recorder=recorder,
    )
    reader = PeriodicExportingMetricReader(
        exporter,
        export_interval_millis=export_interval_ms,
    )
    provider = MeterProvider(
        metric_readers=[reader],
        resource=Resource.create(
            {
                "service.name": "zvm-otel-exporter",
                "service.version": __version__,
                **{key: value for key, value in (resource_attributes or {}).items() if value},
            }
        ),
    )
    meter = provider.get_meter("zvm-otel-exporter", __version__)
    _register(meter, store)
    return OtelRuntime(provider, exporter, live)


class LiveOtlpExporter(MetricExporter):
    """Metric exporter whose headers and timeout can change between calls.

    ``export`` holds the lock for the whole POST. ``apply`` waits for that
    lock, so a reload does not change a request that has already started and
    does not drop the queue in front of this exporter.
    """

    def __init__(self, config: OtlpConfig, recorder: OutcomeRecorder | None = None) -> None:
        inner = build_metric_exporter(config, recorder=recorder)
        super().__init__(
            preferred_temporality=getattr(inner, "_preferred_temporality", None),
            preferred_aggregation=getattr(inner, "_preferred_aggregation", None),
        )
        self._lock = threading.Lock()
        self._config = replace(config, headers=dict(config.headers))
        self._inner = inner
        # The queue reads this recorder, so every replacement must use it too.
        self.recorder = recorder

    def export(self, metrics_data, timeout_millis: float | None = None, **kwargs):  # noqa: ANN001
        """Export within the configured timeout, or the caller's shorter one."""

        del kwargs
        with self._lock:
            timeout = self._config.timeout
            if timeout_millis is not None:
                timeout = min(timeout, max(0.0, timeout_millis / 1000.0))
            _limit_timeout(self._inner, timeout)
            return self._inner.export(metrics_data, timeout_millis=timeout * 1000.0)

    def force_flush(self, timeout_millis: float = 10_000) -> bool:
        with self._lock:
            result = self._inner.force_flush(timeout_millis=timeout_millis)
        return result is not False

    def shutdown(self, timeout_millis: float = 30_000, **kwargs) -> None:
        del kwargs
        _shutdown_within(self._lock, lambda: self._inner, timeout_millis)

    def install(self, inner, config: OtlpConfig, stop: threading.Event | None = None) -> bool:
        if not _acquire_unless(self._lock, stop):
            _shutdown_quiet(inner)
            return False
        try:
            previous = self._inner
            self._inner = inner
            self._config = replace(config, headers=dict(config.headers))
        finally:
            self._lock.release()
        _shutdown_quiet(previous)
        return True


class LiveLogExporter:
    """Log exporter with the same reload rule as :class:`LiveOtlpExporter`."""

    def __init__(self, config: OtlpConfig) -> None:
        self._lock = threading.Lock()
        self._config = replace(config, headers=dict(config.headers))
        self._inner = build_log_exporter(config)

    def export(self, batch):  # noqa: ANN001
        with self._lock:
            return self._inner.export(batch)

    def shutdown(self, timeout_millis: float = 30_000, **kwargs) -> None:
        del kwargs
        _shutdown_within(self._lock, lambda: self._inner, timeout_millis)

    def force_flush(self, timeout_millis: float = 10_000) -> bool:
        with self._lock:
            result = self._inner.force_flush(timeout_millis=timeout_millis)
        return result is not False

    def install(self, inner, config: OtlpConfig, stop: threading.Event | None = None) -> bool:
        if not _acquire_unless(self._lock, stop):
            _shutdown_quiet(inner)
            return False
        try:
            previous = self._inner
            self._inner = inner
            self._config = replace(config, headers=dict(config.headers))
        finally:
            self._lock.release()
        _shutdown_quiet(previous)
        return True


class CaBundle:
    """The CA bytes one exporter trusts, read from ``ca_file`` once.

    The HTTP clients take a path and open it for every new connection. They
    get the path of this private copy, so replacing the configured file has
    no effect before a reload accepts it. The copy lives as long as the object.
    """

    def __init__(self, source: str) -> None:
        try:
            with open(source, "rb") as handle:
                self.data = handle.read(_CA_LIMIT + 1)
        except OSError:
            raise ConfigError(f"OTLP CA bundle could not be read: {source}") from None
        if len(self.data) > _CA_LIMIT:
            raise ConfigError(f"OTLP CA bundle is larger than 1 MiB: {source}")
        if hasattr(os, "memfd_create"):
            # In memory, so a read-only container does not need a temporary directory.
            self._copy = os.fdopen(os.memfd_create("otlp-ca"), "wb")
            self.path = f"/proc/self/fd/{self._copy.fileno()}"
        else:
            self._copy = tempfile.NamedTemporaryFile(prefix="otlp-ca-")  # noqa: SIM115
            self.path = self._copy.name
        self._copy.write(self.data)
        self._copy.flush()
        try:
            ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).load_verify_locations(cafile=self.path)
        except (OSError, ssl.SSLError):
            raise ConfigError(f"OTLP CA bundle is not a PEM certificate: {source}") from None


_CA_LIMIT = 1024 * 1024


def read_ca_bundle(config: OtlpConfig) -> CaBundle | None:
    return CaBundle(config.ca_file) if config.ca_file else None


def build_metric_exporter(
    config: OtlpConfig,
    ca: CaBundle | None = None,
    recorder: OutcomeRecorder | None = None,
):
    """OTLP metric client with resolved headers, timeout, and CA bundle.

    ``ca`` is the bundle the caller already read from ``config.ca_file``.
    ``recorder`` tells the queue how the collector answered.
    """

    errors = validate_otlp(config)
    if errors:
        raise ConfigError("; ".join(errors))
    if ca is None:
        ca = read_ca_bundle(config)
    headers = _transport_headers(resolve_headers(config.headers), config.protocol)
    endpoint = metrics_endpoint(config.endpoint, config.protocol)
    if config.protocol == "grpc":
        insecure, credentials = _grpc_security(config, endpoint, ca)
        exporter = GrpcExporter(
            endpoint=endpoint,
            insecure=insecure,
            credentials=credentials,
            headers=headers or None,
            timeout=config.timeout,
        )
        wrap_grpc(exporter, lambda: resolve_headers(config.headers), recorder)
        return exporter
    from opentelemetry.exporter.otlp.proto.http.metric_exporter import (
        OTLPMetricExporter as HttpExporter,
    )

    exporter = HttpExporter(
        endpoint=endpoint,
        headers=headers or None,
        timeout=config.timeout,
        certificate_file=ca.path if ca else None,
        session=exporter_session("METRICS", lambda: resolve_headers(config.headers), recorder),
    )
    exporter._zvm_ca = ca  # keeps the private copy open
    return exporter


def build_log_exporter(config: OtlpConfig, ca: CaBundle | None = None):
    errors = validate_otlp(config)
    if errors:
        raise ConfigError("; ".join(errors))
    if ca is None:
        ca = read_ca_bundle(config)
    headers = _transport_headers(resolve_headers(config.headers), config.protocol)
    endpoint = logs_endpoint(config.endpoint, config.protocol)
    if config.protocol == "grpc":
        from opentelemetry.exporter.otlp.proto.grpc._log_exporter import OTLPLogExporter

        insecure, credentials = _grpc_security(config, endpoint, ca)
        exporter = OTLPLogExporter(
            endpoint=endpoint,
            insecure=insecure,
            credentials=credentials,
            headers=headers or None,
            timeout=config.timeout,
        )
        wrap_grpc(exporter, lambda: resolve_headers(config.headers))
        return exporter
    from opentelemetry.exporter.otlp.proto.http._log_exporter import (
        OTLPLogExporter as HttpLogExporter,
    )

    exporter = HttpLogExporter(
        endpoint=endpoint,
        headers=headers or None,
        timeout=config.timeout,
        certificate_file=ca.path if ca else None,
        session=exporter_session("LOGS", lambda: resolve_headers(config.headers)),
    )
    exporter._zvm_ca = ca  # keeps the private copy open
    return exporter


def _grpc_security(config: OtlpConfig, endpoint: str, ca: CaBundle | None):
    insecure = config.insecure or endpoint.startswith("http://")
    if ca is not None and not insecure:
        import grpc

        return False, grpc.ssl_channel_credentials(root_certificates=ca.data)
    return insecure, None


def _transport_headers(headers: dict[str, str], protocol: str) -> dict[str, str]:
    if protocol == "grpc":
        return {name.lower(): value for name, value in headers.items()}
    return dict(headers)


def _limit_timeout(exporter: object, seconds: float) -> None:
    """Set how long the SDK may take for one export, with its retries.

    The SDK reads this only from its own attribute and ignores the argument of
    ``export``. Newer versions keep it on the HTTP client inside the exporter.
    """

    for holder in (exporter, getattr(exporter, "_client", None)):
        if hasattr(holder, "_timeout"):
            holder._timeout = seconds


def _call_shutdown(exporter: object, timeout_millis: float) -> None:
    shutdown = getattr(exporter, "shutdown", None)
    if shutdown is None:
        return
    try:
        parameters = inspect.signature(shutdown).parameters
    except (TypeError, ValueError):
        shutdown()
        return
    if "timeout_millis" in parameters:
        shutdown(timeout_millis=timeout_millis)
    else:
        shutdown()


def _acquire_unless(lock: threading.Lock, stop: threading.Event | None) -> bool:
    """Take the lock, or give up once ``stop`` is set."""

    if stop is None:
        return lock.acquire()
    while not lock.acquire(timeout=0.1):
        if stop.is_set():
            return False
    if stop.is_set():
        lock.release()
        return False
    return True


def _shutdown_within(
    lock: threading.Lock, current: Callable[[], object], timeout_millis: float
) -> None:
    """Close the exporter within the deadline, also when an export is stuck.

    An export that is still running after the deadline is abandoned.
    """

    deadline = time.monotonic() + max(0.0, timeout_millis) / 1000.0
    held = lock.acquire(timeout=max(0.0, timeout_millis) / 1000.0)
    try:
        _call_shutdown(current(), max(0.0, deadline - time.monotonic()) * 1000.0)
    finally:
        if held:
            lock.release()


def _shutdown_quiet(exporter: object | None) -> None:
    if exporter is None:
        return
    try:
        _call_shutdown(exporter, 1000)
    except Exception as exc:
        log.warning("OTLP exporter shutdown failed (%s)", type(exc).__name__)


def _register(meter, store: SnapshotStore) -> None:
    for defn in CATALOG.values():
        callback = _callback(store, defn.name, defn.type)

        if defn.type == "counter":
            meter.create_observable_counter(
                defn.name,
                callbacks=[callback],
                description=defn.description,
                unit=defn.unit,
            )
        else:
            meter.create_observable_gauge(
                defn.name,
                callbacks=[callback],
                description=defn.description,
                unit=defn.unit,
            )


def _callback(store: SnapshotStore, name: str, instrument_type: str):
    def observe(_options: CallbackOptions) -> Iterable[Observation]:
        snapshot = store.get()
        for sample in samples_for_export(snapshot):
            if sample.name != name:
                continue
            if instrument_type == "counter" and sample.value < 0:
                continue
            yield Observation(sample.value, dict(sample.attributes))

    return observe
