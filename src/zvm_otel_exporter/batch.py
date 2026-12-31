# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""Bounded OTLP queue with exponential backoff.

The periodic reader hands each export to this queue and returns. A single
drain thread sends the oldest batch. A collector that is down leaves the
batch queued. The oldest queued batch is dropped only when a newer one
will not fit, or when the collector refuses it for good. Shutdown sends what
is left, then gives up on the rest and logs how many samples that was.
"""

from __future__ import annotations

import copy
import logging
import threading
import time
from collections import deque
from collections.abc import Callable, Mapping
from dataclasses import dataclass, is_dataclass, replace
from typing import Any

from opentelemetry.sdk.metrics.export import MetricExporter, MetricExportResult

from zvm_otel_exporter.transport import ExportRefused, OutcomeRecorder

log = logging.getLogger(__name__)


@dataclass
class _Pending:
    payload: object
    samples: int
    seq: int


class ExporterStats:
    """Process counters for the Prometheus text endpoint."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.scrape_duration_seconds = 0.0
        self.samples_exported = 0
        self.samples_dropped = 0
        self.buffer_depth = 0

    def set_scrape_duration(self, seconds: float) -> None:
        with self._lock:
            self.scrape_duration_seconds = seconds

    def add_exported(self, samples: int) -> None:
        with self._lock:
            self.samples_exported += samples

    def add_dropped(self, samples: int) -> None:
        with self._lock:
            self.samples_dropped += samples

    def set_depth(self, depth: int) -> None:
        with self._lock:
            self.buffer_depth = depth

    def snapshot(self) -> tuple[float, int, int, int]:
        with self._lock:
            return (
                self.scrape_duration_seconds,
                self.samples_exported,
                self.samples_dropped,
                self.buffer_depth,
            )


class Backoff:
    """Doubles after each failure and resets after a successful send."""

    def __init__(self, initial: float, maximum: float) -> None:
        if not (0 < initial < float("inf") and initial <= maximum < float("inf")):
            raise ValueError("backoff initial must be positive and not above the maximum")
        self.initial = initial
        self.maximum = maximum
        self.current = initial

    def failure(self) -> float:
        delay = self.current
        self.current = min(self.maximum, self.current * 2)
        return delay

    def reset(self) -> None:
        self.current = self.initial


class RetryQueue:
    """Ring of pending batches. One drain thread owns the send calls.

    ``send`` gets the payload and the seconds left for it, or ``None`` when
    only its own timeout applies. It returns how many samples the collector
    rejected, and raises :class:`ExportRefused` when a resend is not allowed.
    """

    def __init__(
        self,
        capacity: int,
        send: Callable[[object, float | None], int | None],
        stats: ExporterStats,
        initial: float,
        maximum: float,
        sleeper: Callable[[float], None] | None = None,
    ) -> None:
        if capacity < 1:
            raise ValueError("queue capacity must be at least 1")
        self._capacity = capacity
        self._send = send
        self._stats = stats
        self._backoff = Backoff(initial, maximum)
        self._sleeper = sleeper or self._sleep_until_stop
        self._queue: deque[_Pending] = deque()
        self._seq = 0
        self._inflight: int | None = None
        self._cv = threading.Condition()
        self._stop = threading.Event()
        self._deadline = float("inf")
        self._last_delay = initial
        self._thread: threading.Thread | None = None
        self._closed = False

    def start(self) -> None:
        if self._thread is not None:
            return
        self._thread = threading.Thread(target=self._loop, name="otlp-queue", daemon=True)
        self._thread.start()

    def push(self, payload: object, samples: int) -> int:
        """Queue one batch. Return how many samples were dropped to make room."""

        if samples <= 0:
            return 0
        with self._cv:
            if self._closed:
                self._stats.add_dropped(samples)
                return samples
            dropped = self._make_room()
            if len(self._queue) >= self._capacity:
                self._stats.add_dropped(samples)
                self._stats.set_depth(len(self._queue))
                return dropped + samples
            self._seq += 1
            self._queue.append(_Pending(payload, samples, self._seq))
            self._stats.set_depth(len(self._queue))
            self._cv.notify()
        return dropped

    def wait_until_empty(self, budget_s: float) -> bool:
        deadline = time.monotonic() + budget_s
        with self._cv:
            while self._queue and time.monotonic() < deadline:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._cv.wait(timeout=min(0.05, remaining))
            return not self._queue

    def shutdown(self, budget_s: float = 10.0) -> None:
        """Send what is left for ``budget_s`` seconds, then drop the rest.

        Every batch is counted when this returns. A request still in flight
        counts as dropped, because its answer comes too late to matter.
        """

        with self._cv:
            if self._closed:
                return
            self._closed = True
            self._deadline = time.monotonic() + budget_s
            self._stop.set()
            self._cv.notify_all()
        if self._thread is not None:
            self._thread.join(timeout=budget_s)
            self._thread = None
        self._drop_leftovers()

    def _drop_leftovers(self) -> None:
        with self._cv:
            self._inflight = None
            samples = sum(item.samples for item in self._queue)
            self._queue.clear()
            self._stats.add_dropped(samples)
            self._stats.set_depth(0)
            self._cv.notify_all()
        if samples:
            log.warning("OTLP shutdown dropped %s samples that were not delivered", samples)

    def _sleep_until_stop(self, delay: float) -> None:
        self._stop.wait(delay)

    def _make_room(self) -> int:
        dropped = 0
        while len(self._queue) >= self._capacity:
            before = len(self._queue)
            victim = self._drop_one()
            if victim is None or len(self._queue) == before:
                break
            dropped += victim.samples
            self._stats.add_dropped(victim.samples)
        return dropped

    def _drop_one(self) -> _Pending | None:
        if not self._queue:
            return None
        if self._inflight is not None and self._queue[0].seq == self._inflight:
            if len(self._queue) == 1:
                return None
            inflight = self._queue.popleft()
            victim = self._queue.popleft()
            self._queue.appendleft(inflight)
            return victim
        return self._queue.popleft()

    def _loop(self) -> None:
        while not self._stop.is_set():
            item = self._next_item()
            if item is None:
                continue
            self._deliver(item)
        self._flush_remaining()

    def _next_item(self) -> _Pending | None:
        with self._cv:
            while not self._queue and not self._stop.is_set():
                self._cv.wait(timeout=0.5)
            if self._stop.is_set():
                return None
            item = self._queue[0]
            self._inflight = item.seq
            return item

    def _deliver(self, item: _Pending, pause: bool = True) -> bool:
        rejected = 0
        refused = None
        budget = self._deadline - time.monotonic()
        try:
            rejected = self._send(item.payload, None if budget == float("inf") else budget) or 0
        except ExportRefused as exc:
            refused = exc
            rejected = item.samples
        except Exception as exc:
            with self._cv:
                if self._inflight == item.seq:
                    self._inflight = None
            delay = self._backoff.failure()
            self._last_delay = delay
            log.warning(
                "OTLP export failed (%s); retrying in %.1fs",
                type(exc).__name__,
                delay,
            )
            if pause:
                self._sleeper(delay)
            return False
        with self._cv:
            if self._inflight == item.seq:
                self._inflight = None
            rejected = min(rejected, item.samples)
            if self._queue and self._queue[0].seq == item.seq:
                self._queue.popleft()
                self._stats.add_exported(item.samples - rejected)
                self._stats.add_dropped(rejected)
                self._stats.set_depth(len(self._queue))
            self._cv.notify_all()
        if refused is not None:
            log.error("OTLP export refused (%s); dropped %s samples", refused, rejected)
        elif rejected:
            log.warning("OTLP collector rejected %s of %s samples", rejected, item.samples)
        self._backoff.reset()
        return True

    def _flush_remaining(self) -> None:
        while time.monotonic() < self._deadline:
            with self._cv:
                if not self._queue:
                    return
                item = self._queue[0]
                self._inflight = item.seq
            if self._deliver(item, pause=False):
                continue
            remaining = self._deadline - time.monotonic()
            if remaining <= 0:
                break
            # failure() already advanced the schedule; sleep the delay it returned.
            time.sleep(min(self._last_delay, remaining))


def count_samples(metrics_data: object) -> int:
    """Count data points in an SDK MetricsData value."""

    total = 0
    for resource in getattr(metrics_data, "resource_metrics", ()):
        for scope in getattr(resource, "scope_metrics", ()):
            for metric in getattr(scope, "metrics", ()):
                points = getattr(getattr(metric, "data", None), "data_points", None)
                if points is not None:
                    total += len(points)
    return total


def _snapshot_metrics_data(metrics_data: object) -> object:
    if not is_dataclass(metrics_data) or not hasattr(metrics_data, "resource_metrics"):
        return copy.deepcopy(metrics_data)
    return replace(
        metrics_data,
        resource_metrics=tuple(
            _snapshot_resource_metrics(rm)
            for rm in getattr(metrics_data, "resource_metrics", ()) or ()
        ),
    )


def _snapshot_resource_metrics(resource_metrics: object) -> object:
    if not is_dataclass(resource_metrics):
        return copy.deepcopy(resource_metrics)
    return replace(
        resource_metrics,
        scope_metrics=tuple(
            _snapshot_scope_metrics(sm)
            for sm in getattr(resource_metrics, "scope_metrics", ()) or ()
        ),
    )


def _snapshot_scope_metrics(scope_metrics: object) -> object:
    if not is_dataclass(scope_metrics):
        return copy.deepcopy(scope_metrics)
    return replace(
        scope_metrics,
        metrics=tuple(
            _snapshot_metric(metric) for metric in getattr(scope_metrics, "metrics", ()) or ()
        ),
    )


def _snapshot_metric(metric: object) -> object:
    if not is_dataclass(metric):
        return copy.deepcopy(metric)
    return replace(metric, data=_snapshot_data(getattr(metric, "data", None)))


def _snapshot_data(data: object) -> object:
    if data is None or not is_dataclass(data) or not hasattr(data, "data_points"):
        return copy.deepcopy(data)
    return replace(
        data,
        data_points=tuple(
            _snapshot_point(point) for point in getattr(data, "data_points", ()) or ()
        ),
    )


def _snapshot_point(point: object) -> object:
    if not is_dataclass(point):
        return copy.deepcopy(point)
    updates: dict[str, object] = {}
    attrs = getattr(point, "attributes", None)
    if isinstance(attrs, Mapping):
        updates["attributes"] = {
            key: tuple(value) if isinstance(value, list) else value for key, value in attrs.items()
        }
    bucket_counts = getattr(point, "bucket_counts", None)
    if bucket_counts is not None:
        updates["bucket_counts"] = tuple(bucket_counts)
    explicit_bounds = getattr(point, "explicit_bounds", None)
    if explicit_bounds is not None:
        updates["explicit_bounds"] = tuple(explicit_bounds)
    exemplars = getattr(point, "exemplars", None)
    if exemplars is not None:
        updates["exemplars"] = tuple(exemplars)
    pos = getattr(point, "positive", None)
    if is_dataclass(pos):
        updates["positive"] = replace(pos, bucket_counts=tuple(getattr(pos, "bucket_counts", ())))
    neg = getattr(point, "negative", None)
    if is_dataclass(neg):
        updates["negative"] = replace(neg, bucket_counts=tuple(getattr(neg, "bucket_counts", ())))
    return replace(point, **updates)


class QueuedMetricExporter(MetricExporter):
    """MetricExporter that accepts batches into a :class:`RetryQueue`."""

    def __init__(
        self,
        inner: Any,
        capacity: int,
        initial: float,
        maximum: float,
        timeout_millis: int,
        stats: ExporterStats | None = None,
        sleeper: Callable[[float], None] | None = None,
        recorder: OutcomeRecorder | None = None,
    ) -> None:
        super().__init__(
            preferred_temporality=getattr(inner, "_preferred_temporality", None),
            preferred_aggregation=getattr(inner, "_preferred_aggregation", None),
        )
        self._inner: Any = inner
        self._recorder = recorder
        self._timeout_millis = timeout_millis
        self._closed = False
        self.stats = stats if stats is not None else ExporterStats()
        self._queue = RetryQueue(
            capacity,
            self._transmit,
            self.stats,
            initial,
            maximum,
            sleeper=sleeper,
        )
        self._queue.start()

    def export(
        self, metrics_data: object, timeout_millis: float = 10_000, **kwargs: object
    ) -> MetricExportResult:
        del timeout_millis, kwargs
        samples = count_samples(metrics_data)
        if samples <= 0:
            return MetricExportResult.SUCCESS
        dropped = self._queue.push(_snapshot_metrics_data(metrics_data), samples)
        if dropped:
            log.warning("OTLP queue dropped %s samples", dropped)
        return MetricExportResult.SUCCESS

    def set_timeout_millis(self, timeout_millis: int) -> None:
        self._timeout_millis = max(1, int(timeout_millis))

    def force_flush(self, timeout_millis: float = 10_000) -> bool:
        return self._queue.wait_until_empty(timeout_millis / 1000.0)

    def shutdown(
        self, timeout_millis: float = 30_000, timeout: float | None = None, **kwargs: object
    ) -> None:
        """Drain the queue and close the exporter within one deadline.

        The SDK's periodic reader passes its remaining milliseconds as ``timeout``.
        """

        if self._closed:
            return
        self._closed = True
        budget_s = max(0.0, (timeout_millis if timeout is None else timeout) / 1000.0)
        deadline = time.monotonic() + budget_s
        self._queue.shutdown(budget_s=budget_s)
        remaining = max(0.0, deadline - time.monotonic())
        try:
            self._inner.shutdown(timeout_millis=remaining * 1000.0, **kwargs)
        except Exception as exc:
            log.warning("OTLP exporter shutdown failed (%s)", type(exc).__name__)

    def _transmit(self, payload: object, budget_s: float | None = None) -> int:
        timeout = self._timeout_millis / 1000.0
        if budget_s is not None:
            timeout = max(0.0, min(timeout, budget_s))
        recorder = self._recorder
        if recorder is not None:
            recorder.begin(timeout)
        try:
            result = self._inner.export(payload, timeout_millis=timeout * 1000.0)
        except Exception:
            if recorder is not None and recorder.refusal is not None:
                raise ExportRefused(recorder.refusal) from None
            raise
        if result == MetricExportResult.SUCCESS:
            return recorder.rejected if recorder is not None else 0
        if recorder is not None:
            if recorder.refusal is not None:
                raise ExportRefused(recorder.refusal)
            if not recorder.attempted and not self._closed:
                raise ExportRefused("the SDK could not encode the batch")
        raise ConnectionError("OTLP export was not accepted")
