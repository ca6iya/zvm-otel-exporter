# SPDX-License-Identifier: Apache-2.0
"""vmcp parsing, caching, and the hard command budget."""

from __future__ import annotations

import os
import threading
import time
import tracemalloc
from importlib.resources import files

import pytest

from tests.helpers import make_config, sample_values
from zvm_otel_exporter.collector import Collector
from zvm_otel_exporter.config import VmcpConfig
from zvm_otel_exporter.feilong import FeilongClient
from zvm_otel_exporter.otel import SnapshotStore
from zvm_otel_exporter.otel import _callback as otel_callback
from zvm_otel_exporter.prometheus import render_prometheus
from zvm_otel_exporter.vmcp import (
    CommandResult,
    SubprocessRunner,
    VmcpSource,
    parse_alloc,
    parse_load,
)


def _fixture(name: str) -> str:
    return files("zvm_otel_exporter.fixtures.vmcp").joinpath(name).read_text(encoding="utf-8")


class Clock:
    def __init__(self) -> None:
        self.now = 1_000.0

    def __call__(self) -> float:
        return self.now


class FakeRunner:
    def __init__(self, outputs: dict[str, str], fail: set[str] | None = None) -> None:
        self.outputs = outputs
        self.fail = fail or set()
        self.calls: list[tuple[str, ...]] = []
        self.entered = threading.Event()
        self.release = threading.Event()
        self.hold = False

    def run(self, args: tuple[str, ...], timeout: float) -> CommandResult:
        self.calls.append(args)
        if self.hold:
            self.entered.set()
            self.release.wait(1)
        key = args[-1]
        if key in self.fail:
            return CommandResult(stdout="", returncode=1)
        return CommandResult(stdout=self.outputs.get(key, ""))


def _outputs() -> dict[str, str]:
    return {
        "PAGE": _fixture("query_alloc_page.txt"),
        "SPOOL": _fixture("query_alloc_spool.txt"),
        "LOAD": _fixture("indicate_load.txt"),
    }


def _source(runner: FakeRunner, clock: Clock, interval: float = 60) -> VmcpSource:
    return VmcpSource(
        VmcpConfig(enabled=True, interval=interval, timeout=5),
        runner=runner,
        clock=clock,
    )


def test_page_and_spool_prefer_exact_volume_sums() -> None:
    page = parse_alloc(_fixture("query_alloc_page.txt"))
    assert page is not None
    assert page.allocated == 7 * 600840 + 180
    assert page.used == 14812
    assert page.allocated != 4107 * 1024
    spool = parse_alloc(_fixture("query_alloc_spool.txt"))
    assert spool is not None
    assert spool.allocated == 600840 * 2 + 510660 + 323100 + 601020 * 2
    assert spool.used == 599500 + 508033 + 321442 + 43651 + 81642 + 588935
    assert spool.used != 2093 * 1024


def test_summary_fallback_and_indicate_load_shapes() -> None:
    summary = parse_alloc(_fixture("query_alloc_summary_only.txt"))
    assert summary == parse_alloc("SUMMARY 1000 250 25%\nUSABLE 800 200 25%\n")
    assert summary is not None
    assert (summary.allocated, summary.used) == (1000, 250)
    assert parse_alloc(_fixture("unauthorized.txt")) is None
    modern = parse_load(_fixture("indicate_load.txt"))
    assert modern is not None
    assert modern.utilization == 0.61
    assert modern.cpu_count == 3
    assert modern.paging_rate == 6
    legacy = parse_load(_fixture("indicate_load_legacy.txt"))
    assert legacy is not None
    assert legacy.utilization == 0.88
    assert legacy.cpu_count == 3
    assert legacy.paging_rate == 23


def test_cache_and_backoff_limit_cp_commands() -> None:
    clock = Clock()
    runner = FakeRunner(_outputs())
    source = _source(runner, clock)
    first = source.collect("OPNSTK2")
    assert len(runner.calls) == 3
    assert [call[-1] for call in runner.calls] == ["PAGE", "SPOOL", "LOAD"]
    assert first.ok is True
    assert sample_values(first, "zvm.paging.used") == [14812]
    assert sample_values(first, "zvm.system.cpu.utilization") == [0.61]
    assert sample_values(first, "zvm.paging.rate") == [6]
    names = {sample.name for sample in first.samples}
    assert not any("volume" in sample.attributes for sample in first.samples)
    assert "zvm.system.cpu.utilization" in names
    clock.now += 59
    source.collect("OPNSTK2")
    assert len(runner.calls) == 3
    clock.now += 1
    source.collect("OPNSTK2")
    assert len(runner.calls) == 6

    failing = FakeRunner(_outputs(), fail={"PAGE"})
    failed = _source(failing, clock)
    assert failed.collect("OPNSTK2").ok is False
    assert len(failing.calls) == 3
    # PAGE backs off to 120 seconds; SPOOL and LOAD keep their interval.
    clock.now += 60
    failed.collect("OPNSTK2")
    assert [call[-1] for call in failing.calls[3:]] == ["SPOOL", "LOAD"]
    clock.now += 60
    failed.collect("OPNSTK2")
    assert [call[-1] for call in failing.calls[5:]] == ["PAGE", "SPOOL", "LOAD"]


def _calls_of(runner: FakeRunner, key: str) -> int:
    return sum(1 for call in runner.calls if call[-1] == key)


def test_failing_command_does_not_delay_the_others() -> None:
    # A guest without class D: both QUERY ALLOC commands fail, INDICATE LOAD works.
    clock = Clock()
    runner = FakeRunner(_outputs(), fail={"PAGE", "SPOOL"})
    source = _source(runner, clock)
    first = source.collect("OPNSTK2")
    assert first.ok is False
    assert sample_values(first, "zvm.system.cpu.utilization") == [0.61]
    assert sample_values(first, "zvm.paging.used") == []
    assert sample_values(first, "zvm.spool.used") == []
    assert sample_values(first, "zvm.vmcp.up") == [0.0]
    assert sample_values(first, "zvm.vmcp.consecutive_failures") == [1.0]
    # Over 15 minutes LOAD runs every minute; the failing commands back off
    # 120, 240, 480 seconds, then stay at the 900-second cap.
    for _ in range(15):
        clock.now += 60
        reading = source.collect("OPNSTK2")
        assert sample_values(reading, "zvm.system.cpu.utilization") == [0.61]
    assert _calls_of(runner, "LOAD") == 16
    assert _calls_of(runner, "PAGE") == _calls_of(runner, "SPOOL") == 4
    assert sample_values(reading, "zvm.vmcp.consecutive_failures") == [4.0]
    clock.now += 900
    source.collect("OPNSTK2")
    assert _calls_of(runner, "PAGE") == 5


def test_a_command_may_fail_for_weeks() -> None:
    # A loaded interval is a float, and 2 ** 1024 does not fit in one.
    clock = Clock()
    runner = FakeRunner(_outputs(), fail={"PAGE", "SPOOL"})
    source = _source(runner, clock, interval=60.0)
    for _ in range(1100):
        reading = source.collect("OPNSTK2")
        clock.now += 900
    assert _calls_of(runner, "PAGE") == 1100
    assert sample_values(reading, "zvm.system.cpu.utilization") == [0.61]
    assert sample_values(reading, "zvm.vmcp.consecutive_failures") == [1100]


class SlowRunner(FakeRunner):
    """Commands in ``slow`` take 10 seconds and time out; the others take none."""

    def __init__(self, clock: Clock, slow: set[str]) -> None:
        super().__init__(_outputs(), fail=slow)
        self.clock = clock
        self.started: dict[str, list[float]] = {}

    def run(self, args: tuple[str, ...], timeout: float) -> CommandResult:
        self.started.setdefault(args[-1], []).append(self.clock.now)
        if args[-1] in self.fail:
            self.clock.now += 10
        return super().run(args, timeout)


def test_slow_commands_do_not_shorten_the_interval_of_the_next_one() -> None:
    clock = Clock()
    runner = SlowRunner(clock, {"PAGE", "SPOOL"})
    source = _source(runner, clock)
    for _ in range(60):
        source.collect("OPNSTK2")
        clock.now += 10
    for key, wait in (("PAGE", 120), ("LOAD", 60)):
        starts = runner.started[key]
        assert len(starts) > 2
        assert min(b - a for a, b in zip(starts, starts[1:], strict=False)) >= wait


def test_command_duration_keeps_a_slow_run_until_the_next_one() -> None:
    clock = Clock()
    source = _source(SlowRunner(clock, {"PAGE", "SPOOL"}), clock)
    for _ in range(20):
        reading = source.collect("OPNSTK2")
        assert sample_values(reading, "zvm.vmcp.command_duration") == [20]
        clock.now += 60


def test_collector_does_not_serve_old_values_of_a_failed_command() -> None:
    clock = Clock()
    runner = FakeRunner(_outputs())
    config = make_config("http://127.0.0.1:9")
    config.feilong.enabled = False
    config.vmcp.enabled = True
    client = FeilongClient(config.feilong, [])
    collector = Collector(client, config, vmcp=VmcpSource(config.vmcp, runner=runner, clock=clock))
    try:
        assert sample_values(collector.collect(), "zvm.paging.used") == [14812]
        runner.fail = {"PAGE"}
        clock.now += 60
        failed = collector.collect()
    finally:
        client.close()
    assert sample_values(failed, "zvm.paging.used") == []
    assert sample_values(failed, "zvm.system.cpu.utilization") == [0.61]
    assert sample_values(failed, "zvm.vmcp.up") == [0]
    assert sample_values(failed, "zvm.exporter.scrape.stale") == [0]


def test_command_recovers_and_its_series_return() -> None:
    clock = Clock()
    runner = FakeRunner(_outputs(), fail={"SPOOL"})
    source = _source(runner, clock)
    assert sample_values(source.collect("OPNSTK2"), "zvm.spool.used") == []
    runner.fail = set()
    clock.now += 60
    # SPOOL is still backing off (120 seconds); its series stay absent.
    reading = source.collect("OPNSTK2")
    assert sample_values(reading, "zvm.spool.used") == []
    assert reading.ok is False
    clock.now += 60
    reading = source.collect("OPNSTK2")
    assert reading.ok is True
    assert sample_values(reading, "zvm.spool.used") != []
    assert sample_values(reading, "zvm.vmcp.up") == [1.0]
    assert sample_values(reading, "zvm.vmcp.consecutive_failures") == [0.0]


def test_cache_age_is_the_oldest_command_result() -> None:
    clock = Clock()
    runner = FakeRunner(_outputs(), fail={"PAGE"})
    source = _source(runner, clock)
    source.collect("OPNSTK2")
    assert source.cached_at == clock.now
    clock.now += 60
    reading = source.collect("OPNSTK2")
    # SPOOL and LOAD ran now; PAGE last ran 60 seconds ago.
    assert source.cached_at == clock.now - 60
    assert sample_values(reading, "zvm.vmcp.cache_age") == [60.0]


def test_concurrent_collect_does_not_double_commands() -> None:
    clock = Clock()
    runner = FakeRunner(_outputs())
    runner.hold = True
    source = _source(runner, clock)
    results: list[int] = []

    def _run() -> None:
        reading = source.collect("OPNSTK2")
        results.append(len(reading.samples))

    first = threading.Thread(target=_run)
    first.start()
    assert runner.entered.wait(1)
    second = threading.Thread(target=_run)
    second.start()
    second.join(1)
    runner.release.set()
    first.join(1)
    assert len(runner.calls) == 3
    assert len(results) == 2


def test_hcp_error_rejects_mixed_summary() -> None:
    assert parse_alloc("HCPCFC003E Specified command is unknown\n") is None
    mixed = "HCPCFC003E Specified command is unknown\nSUMMARY 1000 250 25%\nReady;\n"
    assert parse_alloc(mixed) is None
    assert parse_load("HCPCFC003E Specified command is unknown\nAVGPROC-010% 02\n") is None
    informational = "HCPABC0123I Note only\nSUMMARY 1000 250 25%\n"
    parsed = parse_alloc(informational)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (1000, 250)


def test_subprocess_timeout_is_bounded(tmp_path) -> None:
    pidfile = tmp_path / "pid"
    program = tmp_path / "vmcp"
    program.write_text(f"#!/bin/sh\necho $$ > '{pidfile}'\nsleep 30\n", encoding="utf-8")
    program.chmod(0o755)
    started = time.monotonic()
    result = SubprocessRunner(str(program)).run(("QUERY", "ALLOC", "PAGE"), timeout=0.3)
    elapsed = time.monotonic() - started
    assert result.timed_out is True
    assert result.failed is True
    assert result.stdout == ""
    assert elapsed < 3
    pid = int(pidfile.read_text(encoding="utf-8"))
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)


def test_subprocess_output_cap_kills_and_stays_bounded(tmp_path) -> None:
    pidfile = tmp_path / "pid"
    counter = tmp_path / "count"
    program = tmp_path / "vmcp"
    program.write_text(
        "#!/bin/sh\n"
        f"echo $$ > '{pidfile}'\n"
        f"echo x >> '{counter}'\n"
        "dd if=/dev/zero bs=1048576 count=8 status=none\n",
        encoding="utf-8",
    )
    program.chmod(0o755)
    tracemalloc.start()
    result = SubprocessRunner(str(program)).run(("QUERY", "ALLOC", "PAGE"), timeout=5)
    _current, peak = tracemalloc.get_traced_memory()
    tracemalloc.stop()
    assert result.overflow is True
    assert result.failed is True
    assert result.stdout == ""
    assert peak < 1_048_576
    pid = int(pidfile.read_text(encoding="utf-8"))
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)

    clock = Clock()
    source = VmcpSource(
        VmcpConfig(enabled=True, command=str(program), interval=60, timeout=5),
        clock=clock,
    )
    reading = source.collect("OPNSTK2")
    assert reading.ok is False
    assert sample_values(reading, "zvm.vmcp.up") == [0.0]
    assert len(counter.read_text(encoding="utf-8").splitlines()) == 4
    clock.now += 30
    source.collect("OPNSTK2")
    assert len(counter.read_text(encoding="utf-8").splitlines()) == 4


def test_bounded_reader_parses_normal_output(tmp_path) -> None:
    program = tmp_path / "vmcp"
    program.write_text(
        "#!/bin/sh\nprintf '%s\\n' 'SUMMARY 1000 250 25%' 'Ready;'\n",
        encoding="utf-8",
    )
    program.chmod(0o755)
    result = SubprocessRunner(str(program)).run(("QUERY", "ALLOC", "PAGE"), timeout=2)
    assert result.failed is False
    parsed = parse_alloc(result.stdout)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (1000, 250)


def test_collector_exports_vmcp_through_prometheus(mock_feilong) -> None:
    config = make_config(mock_feilong.url)
    config.vmcp.enabled = True
    runner = FakeRunner(_outputs())
    clock = Clock()
    source = VmcpSource(config.vmcp, runner=runner, clock=clock)
    client = FeilongClient(config.feilong, config.secrets())
    try:
        snapshot = Collector(client, config, vmcp=source).collect()
        Collector(client, config, vmcp=source).collect()
    finally:
        client.close()
    text = render_prometheus(snapshot).decode()
    assert "zvm_paging_allocated_pages" in text
    assert "zvm_paging_used_pages" in text
    assert "zvm_spool_used_pages" in text
    assert "zvm_system_cpu_utilization" in text
    assert 'zvm_host_name="OPNSTK2"' in text
    assert len(runner.calls) == 3
    Collector(client, config, vmcp=source).collect()
    assert len(runner.calls) == 3


def _cache_age(payload: str) -> float:
    for line in payload.splitlines():
        if line.startswith("zvm_vmcp_cache_age_seconds"):
            return float(line.rsplit(" ", 1)[-1])
    raise AssertionError("zvm_vmcp_cache_age_seconds was not exported")


def test_cache_age_grows_between_scrapes_without_new_commands() -> None:
    clock = Clock()
    runner = FakeRunner(_outputs())
    config = make_config("http://127.0.0.1:9")
    config.feilong.enabled = False
    config.vmcp.enabled = True
    source = VmcpSource(config.vmcp, runner=runner, clock=clock)
    client = FeilongClient(config.feilong, [])
    try:
        snapshot = Collector(client, config, vmcp=source).collect()
    finally:
        client.close()
    assert len(runner.calls) == 3
    assert _cache_age(render_prometheus(snapshot).decode()) == pytest.approx(0.0)

    clock.now += 12.5
    assert _cache_age(render_prometheus(snapshot).decode()) == pytest.approx(12.5)
    clock.now += 7
    assert _cache_age(render_prometheus(snapshot).decode()) == pytest.approx(19.5)
    assert len(runner.calls) == 3

    store = SnapshotStore()
    store.update(snapshot)
    observations = list(otel_callback(store, "zvm.vmcp.cache_age", "gauge")(None))
    assert [item.value for item in observations] == pytest.approx([19.5])

    clock.now += 60
    client = FeilongClient(config.feilong, [])
    try:
        refreshed = Collector(client, config, vmcp=source).collect()
    finally:
        client.close()
    assert len(runner.calls) == 6
    assert _cache_age(render_prometheus(refreshed).decode()) == pytest.approx(0.0)
    clock.now += 5
    assert _cache_age(render_prometheus(refreshed).decode()) == pytest.approx(5.0)
    assert _cache_age(render_prometheus(snapshot).decode()) == pytest.approx(84.5)


def test_power_state_calls_are_capped(mock_feilong) -> None:
    from zvm_otel_exporter.collector import Collector as CollectorType

    config = make_config(mock_feilong.url, per_guest_limit=1)
    client = FeilongClient(config.feilong, config.secrets())
    try:
        snapshot = CollectorType(client, config).collect()
    finally:
        client.close()
    power_calls = [path for path in mock_feilong.requests if path.endswith("/power_state")]
    assert power_calls == ["/guests/CMSGUEST/power_state"]
    assert sample_values(snapshot, "zvm.guest.up", **{"zvm.guest.id": "LINUX01"}) == []
    assert sample_values(snapshot, "zvm.guest.cpu.time", **{"zvm.guest.id": "LINUX01"}) == [
        509530870 / 1_000_000
    ]


# QUERY ALLOC parity with Feilong's parser (openmainframeproject/feilong#995).

_ALLOC_HEADER = (
    "VOLID  RDEV      START        END  PAGES IN USE   PAGE USED\n"
    "------ ---- ---------- ---------- ------ ------ ------ ----\n"
)


def _alloc(rows: str, summary: str) -> str:
    return _ALLOC_HEADER + rows + summary


def test_real_zvm74_output_uses_exact_extent_sums() -> None:
    # Real z/VM 7.4 output from the review of feilong#995: both SUMMARY
    # counts are abbreviated (4890K = 5,007,360; 3402K = 3,483,648).
    parsed = parse_alloc(_fixture("query_alloc_page_zvm74.txt"))
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (10 * 500700, 3483256)


def test_extent_on_volume_labeled_usable_is_counted() -> None:
    text = _alloc(
        "PAG001 1100          1       3338 500700 100000 100000  20%\n"
        "USABLE 1101          1       3338 500700 200000 200000  40%\n",
        "SUMMARY                            978K   293K          29%\n"
        "USABLE                             978K   293K          29%\n",
    )
    parsed = parse_alloc(text)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (1001400, 300000)


def test_shared_spool_extent_keeps_summary() -> None:
    text = _alloc(
        "SPL001 2100          1       3338 500700 100000 100000  20%\n"
        "SPL002 2101          1       3338 500700 200000 200000  40% SHARED\n",
        "SUMMARY                            978K   293K          29%\n",
    )
    parsed = parse_alloc(text)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (978 * 1024, 293 * 1024)


def test_abbreviated_extent_keeps_summary() -> None:
    text = _alloc(
        "PAG001 1100          1      10016  1761K 100000 100000   6%\n",
        "SUMMARY                            1761K 100000           6%\n",
    )
    parsed = parse_alloc(text)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (1761 * 1024, 100000)


def test_unrecognized_extent_line_cannot_lower_summary() -> None:
    # The second extent line is garbled, so the sum of what was read is half
    # of SUMMARY and does not round to it. SUMMARY is kept.
    text = _alloc(
        "PAG001 1100          1       3338 500700 100000 100000  20%\nPAG002 ???? garbled\n",
        "SUMMARY                            978K   293K          29%\n",
    )
    parsed = parse_alloc(text)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (978 * 1024, 293 * 1024)


def test_exact_summary_wins_over_extents() -> None:
    text = _alloc(
        "PAG001 1100          1       3338 500700 100000 100000  20%\n",
        "SUMMARY                           600840 100001          17%\n",
    )
    parsed = parse_alloc(text)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (600840, 100001)


def test_continuation_and_not_found_extents() -> None:
    # Without vmcp, CP omits volid and rdev on a volume's later extents.
    text = _alloc(
        "PAG001 1100          1       1000 180000  10000  10000   6%\n"
        "                  1001       2000 180000  20000  20000  11% DR\n"
        "PAG009 1109          1       3338      0      0      0   0% NOT FOUND\n",
        "SUMMARY                            352K    30000           8%\n",
    )
    parsed = parse_alloc(text)
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (360000, 30000)


def test_no_summary_sums_extents_without_shared_or_not_found() -> None:
    rows = (
        "SPL001 2100          1       3338 500700 100000 100000  20%\n"
        "SPL002 2101          1       3338 500700 200000 200000  40% SHARED\n"
        "SPL003 2102          1       3338 500700      0      0   0% NOT FOUND\n"
    )
    parsed = parse_alloc(_alloc(rows, ""))
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (500700, 100000)


def test_no_summary_unreadable_extent_is_no_total() -> None:
    rows = (
        "SPL001 2100          1       3338 500700 100000 100000  20%\n"
        "SPL002 2101          1       3338      -      -      -   -\n"
    )
    assert parse_alloc(_alloc(rows, "")) is None


def test_no_summary_all_not_found_is_zero() -> None:
    rows = "PAG001 1100          1       3338      0      0      0   0% NOT FOUND\n"
    parsed = parse_alloc(_alloc(rows, ""))
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (0, 0)


def test_large_and_decimal_suffixes() -> None:
    parsed = parse_alloc("SUMMARY 2T 1.5G 75%\n")
    assert parsed is not None
    assert (parsed.allocated, parsed.used) == (2 * 1024**4, int(1.5 * 1024**3))


def _collect_with_vmcp(mock_feilong):
    config = make_config(mock_feilong.url)
    config.vmcp.enabled = True
    source = VmcpSource(config.vmcp, runner=FakeRunner(_outputs()), clock=Clock())
    client = FeilongClient(config.feilong, config.secrets())
    try:
        return Collector(client, config, vmcp=source).collect()
    finally:
        client.close()


def test_feilong_alloc_totals_win_over_vmcp(mock_feilong) -> None:
    host = mock_feilong.fixture["host"]
    snapshot = _collect_with_vmcp(mock_feilong)
    assert sample_values(snapshot, "zvm.paging.allocated") == [host["paging_total"]]
    assert sample_values(snapshot, "zvm.paging.used") == [host["paging_used"]]
    assert len(sample_values(snapshot, "zvm.paging.utilization")) == 1
    assert sample_values(snapshot, "zvm.spool.used") == [host["spool_used"]]
    # INDICATE LOAD stays on vmcp.
    assert sample_values(snapshot, "zvm.paging.rate") == [6]
    assert sample_values(snapshot, "zvm.system.cpu.utilization") == [0.61]


def test_vmcp_alloc_totals_used_when_feilong_fields_are_null(mock_feilong) -> None:
    host = mock_feilong.fixture["host"]
    host["paging_total"] = None
    host["paging_used"] = None
    snapshot = _collect_with_vmcp(mock_feilong)
    # Paging falls back to vmcp; spool still comes from Feilong.
    assert sample_values(snapshot, "zvm.paging.used") == [14812]
    assert sample_values(snapshot, "zvm.spool.used") == [host["spool_used"]]


def test_vmcp_totals_replace_stale_feilong_totals(mock_feilong) -> None:
    config = make_config(mock_feilong.url)
    config.vmcp.enabled = True
    clock = Clock()
    runner = FakeRunner(_outputs())
    source = VmcpSource(config.vmcp, runner=runner, clock=clock)
    client = FeilongClient(config.feilong, config.secrets())
    host = mock_feilong.fixture["host"]
    try:
        collector = Collector(client, config, vmcp=source)
        assert sample_values(collector.collect(), "zvm.paging.used") == [host["paging_used"]]
        client.close()
        collector.client = FeilongClient(make_config("http://127.0.0.1:9").feilong, [])
        runner.fail = {"SPOOL"}
        clock.now += 60
        down = collector.collect()
    finally:
        client.close()
        collector.client.close()
    assert sample_values(down, "zvm.exporter.up") == [0]
    assert sample_values(down, "zvm.exporter.scrape.stale") == [1]
    # Each series has one value: fresh from vmcp, or carried over from Feilong.
    assert sample_values(down, "zvm.paging.allocated") != [host["paging_total"]]
    assert sample_values(down, "zvm.paging.used") == [14812]
    assert len(sample_values(down, "zvm.paging.utilization")) == 1
    assert sample_values(down, "zvm.spool.used") == [host["spool_used"]]


def test_no_stale_utilization_beside_fresh_zero_totals(mock_feilong) -> None:
    config = make_config(mock_feilong.url)
    config.vmcp.enabled = True
    clock = Clock()
    runner = FakeRunner(_outputs())
    source = VmcpSource(config.vmcp, runner=runner, clock=clock)
    client = FeilongClient(config.feilong, config.secrets())
    try:
        collector = Collector(client, config, vmcp=source)
        assert len(sample_values(collector.collect(), "zvm.paging.utilization")) == 1
        client.close()
        collector.client = FeilongClient(make_config("http://127.0.0.1:9").feilong, [])
        runner.outputs["PAGE"] = "SUMMARY 0 0 0%\n"
        clock.now += 60
        down = collector.collect()
    finally:
        client.close()
        collector.client.close()
    assert sample_values(down, "zvm.paging.allocated") == [0]
    assert sample_values(down, "zvm.paging.used") == [0]
    assert sample_values(down, "zvm.paging.utilization") == []
    assert len(sample_values(down, "zvm.spool.utilization")) == 1
