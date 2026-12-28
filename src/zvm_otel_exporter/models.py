# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""In-memory metric samples shared by the Prometheus and OTLP exporters."""

from __future__ import annotations

import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field


@dataclass(frozen=True)
class Sample:
    """One observation of a catalog metric.

    Attribute values are strings so they are valid on both Prometheus labels
    and OpenTelemetry attributes. The numeric measurement is ``value``.
    """

    name: str
    value: float
    attributes: Mapping[str, str] = field(default_factory=dict)


@dataclass(frozen=True)
class Snapshot:
    """Result of one scrape, including exporter self-metrics.

    ``vmcp_cached_at`` is the monotonic time of the last vmcp command pass.
    Prometheus scrapes and OTLP exports recompute ``zvm.vmcp.cache_age`` from
    that timestamp so the age climbs between refreshes without another CP call.
    """

    samples: tuple[Sample, ...]
    up: bool
    stale: bool
    scraped_at: float
    vmcp_cached_at: float | None = None
    clock: Callable[[], float] | None = None

    @staticmethod
    def empty() -> Snapshot:
        return Snapshot(samples=(), up=False, stale=False, scraped_at=0.0)


_VARIABLE_LABELS = frozenset({"zvm.guest.id", "zvm.device.id", "zvm.volume.name"})


def cap_series(snapshot: Snapshot, max_series: int) -> tuple[Snapshot, int]:
    """Keep at most ``max_series`` samples.

    Guest, device, and volume series are the ones that grow with user and DASD
    ids. Those are dropped first. The return value is the capped snapshot and
    how many samples were omitted.
    """

    samples = list(snapshot.samples)
    if max_series < 1 or len(samples) <= max_series:
        return snapshot, 0
    steady: list[Sample] = []
    variable: list[Sample] = []
    for sample in samples:
        if _VARIABLE_LABELS.intersection(sample.attributes):
            variable.append(sample)
        else:
            steady.append(sample)
    # Collection order can change between scrapes; the kept series must not.
    variable.sort(key=lambda sample: (sample.name, sorted(sample.attributes.items())))
    room = max(0, max_series - len(steady))
    omitted = variable[room:]
    kept = steady + variable[:room]
    if len(kept) > max_series:
        omitted.extend(kept[max_series:])
        kept = kept[:max_series]
    capped = Snapshot(
        samples=tuple(kept),
        up=snapshot.up,
        stale=snapshot.stale,
        scraped_at=snapshot.scraped_at,
        vmcp_cached_at=snapshot.vmcp_cached_at,
        clock=snapshot.clock,
    )
    return capped, len(omitted)


def samples_for_export(snapshot: Snapshot) -> tuple[Sample, ...]:
    """Return samples with vmcp cache age evaluated at read time."""

    cached_at = snapshot.vmcp_cached_at
    if cached_at is None:
        return snapshot.samples
    clock = snapshot.clock or time.monotonic
    age = max(0.0, clock() - cached_at)
    return tuple(
        Sample(sample.name, age, sample.attributes)
        if sample.name == "zvm.vmcp.cache_age"
        else sample
        for sample in snapshot.samples
    )
