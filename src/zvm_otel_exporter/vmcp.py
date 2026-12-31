# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""Local z/VM paging, spool, and system CPU via the ``vmcp`` command.

Three CP commands run, sequentially, each at most once per ``vmcp.interval``.
Each command has its own schedule: one that fails backs off on its own and
the others keep their interval.

* ``QUERY ALLOC PAGE`` (privilege class D)
* ``QUERY ALLOC SPOOL`` (privilege class D)
* ``INDICATE LOAD`` (privilege class G)

Nothing else is issued. There is no per-guest fan-out and no CP Monitor.
Prometheus scrapes read the cached samples and do not start a new command.
"""

from __future__ import annotations

import fcntl
import logging
import os
import re
import signal
import subprocess
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass
from select import select
from typing import IO

from zvm_otel_exporter.config import VmcpConfig
from zvm_otel_exporter.models import Sample

log = logging.getLogger(__name__)

_MAX_OUTPUT = 64 * 1024
_BACKOFF_CAP = 900.0
_PAGE_COMMAND = ("QUERY", "ALLOC", "PAGE")
_SPOOL_COMMAND = ("QUERY", "ALLOC", "SPOOL")
_LOAD_COMMAND = ("INDICATE", "LOAD")
_COMMANDS = (
    ("page", _PAGE_COMMAND),
    ("spool", _SPOOL_COMMAND),
    ("load", _LOAD_COMMAND),
)

# QUERY ALLOC parsing follows Feilong's parser (openmainframeproject/feilong#995)
# so both report the same totals. CP abbreviates large counts with a suffix
# (4890K) and rounds them; the base is 1024.
_NO_RESULT = {
    "page": "paging totals",
    "spool": "spool totals",
    "load": "AVGPROC value",
}
_ALLOC_SUFFIX = {"": 1, "K": 1024, "M": 1024**2, "G": 1024**3, "T": 1024**4, "P": 1024**5}
_ALLOC_COUNT = re.compile(r"(\d+(?:\.\d+)?)([KMGTP])?\Z", re.IGNORECASE)
_VOLID = re.compile(r"[A-Z0-9@#$]{1,6}\Z", re.IGNORECASE)
_RDEV = re.compile(r"[0-9A-F]{1,4}\Z", re.IGNORECASE)
_ALLOC_FLAGS = frozenset({"DR", "D", "ACT", "DUMP", "SHARED"})
_ALLOC_TOTAL_LINES = frozenset({"SUMMARY", "USABLE", "DRAINING"})
_AVGPROC = re.compile(
    r"AVGPROC\s*-\s*(\d+(?:\.\d+)?)\s*%(?:\s+(\d+))?",
    re.IGNORECASE,
)
_PAGING_RATE = re.compile(r"PAGING\s*-\s*(\d+)\s*/\s*SEC", re.IGNORECASE)
# CP message id, matching Feilong: module letters, a 3- or 4-digit number, then
# severity E, I, or W. Only E rejects the command output.
_HCP_MESSAGE = re.compile(r"HCP[A-Z0-9]*\d{3,4}([EIW])", re.IGNORECASE)


@dataclass(frozen=True)
class CommandResult:
    stdout: str
    returncode: int = 0
    timed_out: bool = False
    not_found: bool = False
    overflow: bool = False

    @property
    def failed(self) -> bool:
        return self.not_found or self.timed_out or self.overflow or self.returncode != 0


@dataclass(frozen=True)
class AllocStats:
    allocated: int
    used: int


@dataclass(frozen=True)
class _AllocCount:
    value: int
    exact: bool
    unit: int


@dataclass(frozen=True)
class _AllocExtent:
    total: _AllocCount | None
    used: _AllocCount | None
    shared: bool
    not_found: bool


@dataclass
class _CommandState:
    """Schedule and health of one vmcp command."""

    next_run: float = 0.0
    last_run: float = 0.0
    duration: float = 0.0
    failures: int = 0
    ok: bool = False


@dataclass(frozen=True)
class LoadStats:
    utilization: float
    cpu_count: int | None
    paging_rate: int | None


@dataclass(frozen=True)
class VmcpReading:
    samples: tuple[Sample, ...]
    ok: bool


class SubprocessRunner:
    """Run ``vmcp`` with a hard timeout and a capped capture buffer."""

    def __init__(self, command: str) -> None:
        self._command = command

    def run(self, args: tuple[str, ...], timeout: float) -> CommandResult:
        try:
            proc = subprocess.Popen(
                [self._command, *args],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                bufsize=0,
                start_new_session=True,
            )
        except FileNotFoundError:
            return CommandResult(stdout="", not_found=True, returncode=127)
        except OSError:
            return CommandResult(stdout="", returncode=126)
        stdout, _stderr, timed_out, overflow = _capture_bounded(proc, timeout)
        if timed_out or overflow:
            returncode = _reap(proc, kill=True)
            return CommandResult(
                stdout="",
                returncode=returncode if returncode is not None else 124,
                timed_out=timed_out,
                overflow=overflow,
            )
        returncode = _reap(proc, kill=False)
        text = stdout.decode("utf-8", errors="replace")
        return CommandResult(stdout=text, returncode=0 if returncode is None else returncode)


class VmcpSource:
    """Cached paging, spool, and system CPU samples."""

    def __init__(
        self,
        config: VmcpConfig,
        runner: SubprocessRunner | None = None,
        clock: Callable[[], float] | None = None,
    ) -> None:
        self._config = config
        self._runner = runner or SubprocessRunner(config.command)
        self._clock = clock or time.monotonic
        self._lock = threading.Lock()
        self._states = {name: _CommandState() for name, _args in _COMMANDS}
        self._page: AllocStats | None = None
        self._spool: AllocStats | None = None
        self._load: LoadStats | None = None

    @property
    def cached_at(self) -> float | None:
        """Monotonic time of the oldest command result, or None before every command ran.

        Each command has its own schedule, so this is the last run of the
        command that ran longest ago, and ``zvm.vmcp.cache_age`` is the age of
        the oldest result.
        """

        runs = [state.last_run for state in self._states.values()]
        if min(runs) <= 0:
            return None
        return min(runs)

    @property
    def clock(self) -> Callable[[], float]:
        return self._clock

    def collect(self, host: str) -> VmcpReading:
        now = self._clock()
        if not self._lock.acquire(blocking=False):
            return self._reading(host, now)
        try:
            if any(now >= state.next_run for state in self._states.values()):
                self._refresh(now)
            return self._reading(host, now)
        finally:
            self._lock.release()

    def _refresh(self, now: float) -> None:
        """Run the commands that are due, each on its own schedule.

        A command that fails, returns a CP error, or does not parse backs off
        on its own (``interval * 2**failures``, capped), and its samples are
        dropped until it succeeds again. The other commands keep their
        interval, so a missing class D privilege does not slow ``INDICATE
        LOAD``. Each wait starts when that command ends, so a slow command does
        not shorten the interval of the next one.
        """

        for name, args in _COMMANDS:
            state = self._states[name]
            if now < state.next_run:
                continue
            started = self._clock()
            ok = self._run_command(name, args)
            state.last_run = self._clock()
            state.duration = max(0.0, state.last_run - started)
            if ok:
                state.failures = 0
                state.ok = True
                state.next_run = state.last_run + self._config.interval
            else:
                state.failures += 1
                state.ok = False
                # Any interval is past the cap long before 10 doublings, and an
                # unlimited power is too large for a float after 1023 failures.
                delay = min(self._config.interval * 2 ** min(state.failures, 10), _BACKOFF_CAP)
                state.next_run = state.last_run + max(delay, self._config.interval)

    def _run_command(self, name: str, args: tuple[str, ...]) -> bool:
        """Run one command and store its parsed result, or None on failure."""

        result = self._runner.run(args, self._config.timeout)
        reason = _failure_reason(result)
        if reason is None and _cp_error(result.stdout):
            reason = "cp error"
        text = ""
        if reason is not None:
            log.warning("vmcp %s failed: %s", " ".join(args), reason)
        else:
            text = result.stdout
        if name == "load":
            self._load = parse_load(text)
            parsed = self._load is not None
        else:
            stats = parse_alloc(text)
            if name == "page":
                self._page = stats
            else:
                self._spool = stats
            parsed = stats is not None
        if reason is None and not parsed:
            log.warning("vmcp %s returned no %s", " ".join(args), _NO_RESULT[name])
        return reason is None and parsed

    @property
    def _ok(self) -> bool:
        return all(state.ok for state in self._states.values())

    @property
    def _failures(self) -> int:
        return max(state.failures for state in self._states.values())

    @property
    def _duration(self) -> float:
        return sum(state.duration for state in self._states.values())

    @property
    def _last_run(self) -> float:
        return self.cached_at or 0.0

    def _reading(self, host: str, now: float) -> VmcpReading:
        label = host or self._config.host_name or "local"
        attributes = {"zvm.host.name": label}
        samples: list[Sample] = []
        if self._page is not None:
            samples.extend(_alloc_samples("zvm.paging", self._page, attributes))
        if self._spool is not None:
            samples.extend(_alloc_samples("zvm.spool", self._spool, attributes))
        if self._load is not None:
            samples.append(Sample("zvm.system.cpu.utilization", self._load.utilization, attributes))
            if self._load.cpu_count is not None:
                samples.append(
                    Sample("zvm.system.cpu.count", float(self._load.cpu_count), attributes)
                )
            if self._load.paging_rate is not None:
                samples.append(Sample("zvm.paging.rate", float(self._load.paging_rate), attributes))
        age = 0.0 if self._last_run <= 0 else max(0.0, now - self._last_run)
        samples.extend(
            (
                Sample("zvm.vmcp.up", 1.0 if self._ok else 0.0, attributes),
                Sample("zvm.vmcp.cache_age", age, attributes),
                Sample("zvm.vmcp.command_duration", self._duration, attributes),
                Sample("zvm.vmcp.consecutive_failures", float(self._failures), attributes),
            )
        )
        return VmcpReading(tuple(samples), self._ok)


def parse_alloc(text: str) -> AllocStats | None:
    """Parse ``QUERY ALLOC PAGE`` or ``QUERY ALLOC SPOOL``.

    Totals come from CP's SUMMARY line. When SUMMARY is abbreviated (for
    example 4890K for 5,007,000 pages), the exact sums of the extents are
    used instead, but only when every counted extent is exact, no extent is
    SHARED (SUMMARY may or may not include another SSI member's spool), and
    the sums round to SUMMARY within one suffix unit, so a line the parser
    did not recognize cannot lower the totals. Without a SUMMARY line the
    extents are summed, leaving out SHARED and NOT FOUND extents. These are
    the rules of Feilong's parser, so the two sources agree.
    """

    if not text.strip() or _cp_error(text):
        return None
    summary: tuple[_AllocCount, _AllocCount] | None = None
    extents: list[_AllocExtent] = []
    for raw in text.splitlines():
        parts = raw.split()
        if not parts:
            continue
        data, shared, not_found = _split_alloc_flags(parts)
        # A row with a volume label, a device number, and six values is an
        # extent, even on a volume labeled USABLE (a valid label).
        if len(data) >= 8 and _VOLID.match(data[0]) and _RDEV.match(data[1]):
            fields = data[2:8]
        else:
            first = parts[0].upper()
            if first in ("EXTENT", "VOLID") or first.startswith("-"):
                continue
            if first in _ALLOC_TOTAL_LINES:
                if first == "SUMMARY" and summary is None:
                    summary = _summary_counts(parts[1:])
                continue
            # A continuation line repeats no volid or rdev.
            if len(data) < 6 or _alloc_count(data[0]) is None:
                continue
            fields = data[0:6]
        extents.append(
            _AllocExtent(_alloc_count(fields[2]), _alloc_count(fields[3]), shared, not_found)
        )
    if summary is not None:
        total, used = summary
        exact = _exact_extent_sums(extents, total, used)
        return exact if exact is not None else AllocStats(total.value, used.value)
    return _sum_extents(extents)


def parse_load(text: str) -> LoadStats | None:
    """Parse ``INDICATE LOAD``. Per-processor lines are ignored."""

    if not text.strip() or _cp_error(text):
        return None
    avg = _AVGPROC.search(text)
    if avg is None:
        return None
    percent = float(avg.group(1))
    if percent < 0 or percent > 100:
        return None
    count = int(avg.group(2)) if avg.group(2) else None
    rate_match = _PAGING_RATE.search(text)
    rate = int(rate_match.group(1)) if rate_match else None
    return LoadStats(percent / 100.0, count, rate)


def _alloc_samples(prefix: str, stats: AllocStats, attributes: dict[str, str]) -> list[Sample]:
    samples = [
        Sample(f"{prefix}.allocated", float(stats.allocated), attributes),
        Sample(f"{prefix}.used", float(stats.used), attributes),
    ]
    if stats.allocated > 0:
        ratio = min(1.0, stats.used / stats.allocated)
        samples.append(Sample(f"{prefix}.utilization", ratio, attributes))
    return samples


def _split_alloc_flags(parts: list[str]) -> tuple[list[str], bool, bool]:
    """Strip trailing flag words. Returns the value tokens, SHARED, NOT FOUND."""

    data = list(parts)
    not_found = len(data) >= 2 and data[-2].upper() == "NOT" and data[-1].upper() == "FOUND"
    if not_found:
        data = data[:-2]
    shared = False
    while data and data[-1].upper() in _ALLOC_FLAGS:
        shared = shared or data[-1].upper() == "SHARED"
        data.pop()
    return data, shared, not_found


def _alloc_count(token: str) -> _AllocCount | None:
    match = _ALLOC_COUNT.match(token)
    if match is None:
        return None
    number, suffix = match.group(1), (match.group(2) or "").upper()
    unit = _ALLOC_SUFFIX[suffix]
    try:
        value = int(float(number) * unit) if "." in number else int(number) * unit
    except OverflowError:
        return None
    return _AllocCount(value, exact=not suffix and "." not in number, unit=unit)


def _summary_counts(tokens: list[str]) -> tuple[_AllocCount, _AllocCount] | None:
    counts = [
        count
        for token in tokens
        if not token.endswith("%") and (count := _alloc_count(token)) is not None
    ]
    if len(counts) < 2:
        return None
    return counts[0], counts[1]


def _rounds_to(exact: int, count: _AllocCount) -> bool:
    """True when ``exact`` is within one suffix unit of a printed count."""

    return abs(exact - count.value) < count.unit


def _exact_extent_sums(
    extents: list[_AllocExtent], total: _AllocCount, used: _AllocCount
) -> AllocStats | None:
    """Exact extent sums in place of an abbreviated SUMMARY, or None to keep it."""

    if total.exact and used.exact:
        return None
    total_sum = 0
    used_sum = 0
    counted = False
    for extent in extents:
        if extent.shared:
            return None
        if extent.not_found:
            continue
        if extent.total is None or extent.used is None:
            return None
        if not (extent.total.exact and extent.used.exact):
            return None
        total_sum += extent.total.value
        used_sum += extent.used.value
        counted = True
    if not counted or not (_rounds_to(total_sum, total) and _rounds_to(used_sum, used)):
        return None
    return AllocStats(total_sum, used_sum)


def _sum_extents(extents: list[_AllocExtent]) -> AllocStats | None:
    """Totals when CP printed no SUMMARY line."""

    total = 0
    used = 0
    summed = False
    for extent in extents:
        if extent.shared or extent.not_found:
            continue
        if extent.total is None or extent.used is None:
            # Dropping an unreadable extent would understate the host total.
            return None
        total += extent.total.value
        used += extent.used.value
        summed = True
    if summed:
        return AllocStats(total, used)
    if extents and all(extent.not_found for extent in extents):
        return AllocStats(0, 0)
    return None


def _cp_error(text: str) -> bool:
    """True when CP emitted an error-severity HCP message."""

    return any(match.group(1).upper() == "E" for match in _HCP_MESSAGE.finditer(text))


def _failure_reason(result: CommandResult) -> str | None:
    if result.not_found:
        return "vmcp program not found"
    if result.overflow:
        return "output exceeded 64 KiB"
    if result.timed_out:
        return "timeout"
    if result.returncode != 0:
        return f"exit {result.returncode}"
    return None


def _capture_bounded(
    proc: subprocess.Popen[bytes], timeout: float
) -> tuple[bytes, bytes, bool, bool]:
    """Read stdout and stderr until EOF, the timeout, or the byte cap.

    Each stream keeps at most ``_MAX_OUTPUT`` bytes. One extra read detects
    overflow, and that extra byte is not stored. The caller reaps ``proc``.
    """

    deadline = time.monotonic() + timeout
    stdout = bytearray()
    stderr = bytearray()
    streams: dict[int, tuple[IO[bytes], bytearray]] = {}
    for stream, buf in ((proc.stdout, stdout), (proc.stderr, stderr)):
        if stream is None:
            continue
        _set_nonblocking(stream.fileno())
        streams[stream.fileno()] = (stream, buf)
    while streams:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return bytes(stdout), bytes(stderr), True, False
        readable, _, _ = select(list(streams), [], [], remaining)
        if not readable:
            return bytes(stdout), bytes(stderr), True, False
        for fd in readable:
            stream, buf = streams[fd]
            try:
                chunk = os.read(fd, 8192)
            except BlockingIOError:
                continue
            if not chunk:
                streams.pop(fd, None)
                stream.close()
                continue
            room = _MAX_OUTPUT - len(buf)
            if room <= 0 or len(chunk) > room:
                return bytes(stdout), bytes(stderr), False, True
            buf.extend(chunk)
    return bytes(stdout), bytes(stderr), False, False


def _set_nonblocking(fd: int) -> None:
    flags = fcntl.fcntl(fd, fcntl.F_GETFL)
    fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)


def _reap(proc: subprocess.Popen[bytes], *, kill: bool) -> int | None:
    """Stop the process group when asked, then wait so it cannot stay a zombie."""

    if kill and proc.poll() is None:
        _kill_group(proc)
    for stream in (proc.stdout, proc.stderr):
        if stream is not None and not stream.closed:
            stream.close()
    try:
        return proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        _kill_group(proc)
        return proc.wait(timeout=5)


def _kill_group(proc: subprocess.Popen[bytes]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        return
    except PermissionError:
        proc.kill()
