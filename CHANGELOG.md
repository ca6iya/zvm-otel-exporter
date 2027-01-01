# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Paging and spool totals (`allocated`, `used`, and `utilization` under `zvm.paging` and `zvm.spool`) from Feilong host info (`paging_total`, `paging_used`, `spool_total`, `spool_used`). The fields were added by feilong#995 and are planned for Feilong 1.6.7; Feilong fills them only with `use_smapi` set to False and privilege class D. They need no local vmcp. When vmcp is also on, Feilong's totals win; null or absent fields fall back to vmcp. `zvm.paging.rate` still needs vmcp. The fixture Feilong server returns the fields.
- `bearer-file:PATH` re-reads an OTLP bearer token on every export. `zvm-agent` can post OTLP/gRPC as well as OTLP/HTTP, with `h2` ALPN on TLS and header names lowercased on gRPC. Export deadlines cover the full TCP, TLS, and HTTP/2 exchange. `--max-series` caps user, guest, processor, and DASD series and counts omitted series in `zvm_exporter_samples_dropped_total`. `--metrics` serves an OpenMetrics `/metrics` document next to `/healthz`. `--validate-config` checks syntax, the endpoint, the CA bundle, and bearer token sources. `--dump-schema` prints the JSON metric catalog. A failed `SIGHUP` leaves the running exporter in place.
- OTLP exports accept custom headers, a CA bundle, and a request timeout. A header value of `bearer-env:VARIABLE` or `env:VARIABLE` is read from the environment when the request is sent. `SIGHUP` applies header, timeout, and CA changes after the in-flight export finishes. HTTP redirects are not followed, so headers stay with the configured collector. `zvm-agent --replay FILE` exports a binary capture, and `--generate-frames FILE` writes a deterministic capture of every decoded CP Monitor domain.
- `zvm-agent` decodes synthetic CP Monitor frames for system, processor, storage, user, and DASD domains. Truncated and unknown records are counted and do not hide the next intact frame. Dispatch and scrape latency are explicit-bucket histograms. `--temporality` selects cumulative or delta aggregation. `SIGHUP` reloads the batch size, flush interval, temporality, and enabled domains from `--config` without dropping the in-flight queue or restarting `/healthz`; a new endpoint needs a restart. `/dev/monreader` is still not opened.
- OTLP metric batches sit in a bounded queue and are retried with exponential backoff when the collector is down. `SIGTERM` and `SIGINT` flush the queue within a shutdown budget. Batches still queued when the budget expires are dropped and counted in `zvm_exporter_samples_dropped_total`. `/healthz` answers on the Prometheus port when that endpoint is enabled. `/metrics` adds `zvm_exporter_samples_exported_total`, `zvm_exporter_samples_dropped_total`, and `zvm_exporter_buffer_depth`. Scrape duration stays on the existing `zvm_exporter_scrape_duration_seconds` series.
- `zvm-agent` accepts synthetic CP Monitor frames (`--monitor-frames`) and skips malformed records. Recovered samples are retried through the same bounded queue while the collector is down. The queue holds `--queue-size` batches (default 8) and drops the oldest batch when it is full. Later batches still carry the current cumulative values. `/dev/monreader` is still not opened. `--health-addr` serves `/healthz` and the process metrics, including scrape duration.
- Optional state-change events. Off by default. The first scrape is a baseline. Later changes become OTLP logs and `zvm.events`, with a per-cycle cap and flap suppression. No extra Feilong or CP calls. A carried or incomplete scrape does not confirm a logon or logoff.
- `ROADMAP.md` for later collector and packaging work.
- A Docker Compose demo for the fixture Feilong server, the exporter, Prometheus, and Grafana. The fixture is synthetic. Image tags are pinned.
- `zvm-agent` process totals for Java, Tomcat, WebLogic, and an HTTP server: up, process count, CPU time, resident memory, and threads. Command lines are not labels. Heap and request rates are not collected. `--light` skips the process scan.
- Collector templates for Dynatrace, Grafana Cloud, and Splunk Observability Cloud. They are templates. No tokens, and none of them has been run against a live tenant. The Dynatrace template converts cumulative sums to delta, because Dynatrace does not ingest cumulative counters.
- Dynatrace alerts as anomaly detectors with DQL queries, in `dashboards/dynatrace/anomaly-detectors/`. The metric events for Dynatrace Classic stay until Dynatrace retires them.

### Changed

- CodeRabbit reviews non-draft pull requests to `main`. Generated dashboard JSON is excluded. The merge rule is in `CONTRIBUTING.md`.
- The Dynatrace examples use a platform token (`Bearer`, `openpipeline:metrics:ingest`). Access tokens still work on Classic and hybrid environments, and the README shows how.
- The Dynatrace diagnosis tiles query `dt.host.cpu.steal` and `dt.host.cpu.usage`, the names DQL uses, instead of the Classic `builtin:` names.

### Fixed

- The README no longer says that Dynatrace accepts OTLP over gRPC. It accepts HTTP only.
- Each vmcp command backs off on its own (#26). One failing command, such as `QUERY ALLOC` without class D, no longer delays `INDICATE LOAD` and the other `QUERY ALLOC` by up to 15 minutes. `zvm.vmcp.up`, `zvm.vmcp.cache_age`, `zvm.vmcp.command_duration`, and `zvm.vmcp.consecutive_failures` keep their names and alerts, now computed over the three commands. A failed command's last good samples are no longer served, neither by this collector nor from the stale snapshot, and the README now says so. Each wait starts when the command ends, and `zvm.vmcp.command_duration` adds up the last run of each command.
- A vmcp command that fails 1024 times in a row, about 11 days, no longer stops the collection with an overflow error.
- `QUERY ALLOC` parsing follows Feilong's parser, so `zvm.paging.*` and `zvm.spool.*` match Feilong's host info. An extent on a volume labeled `USABLE` was skipped as the usable summary line. A `SHARED` spool extent was summed. An extent line that did not parse lowered the total, and continuation lines without a volid were dropped. An exact `SUMMARY` is now kept, and abbreviated `SUMMARY` counts are replaced by the extent sums only when those sums round to them. Counts with `T`/`P` or decimal suffixes parse. A real z/VM 7.4 `QUERY ALLOC PAGE` response is a test fixture.
- `zvm.exporter.guest` is `VM00 Name`, the guest userid of this Linux. A higher VM level is an outer hypervisor. `zvm.hypervisor` stays `VM00 Control Program`.

## [0.2.0] - 2026-11-18

### Added

- `zvm.system.info` labels for the z/VM system, LPAR, and CPC. LPAR and CPC fields come from `/proc/sysinfo`. System and host names come from Feilong or an override. OTLP resource attributes use the same keys. `host.id` is not set.
- Dashboard pack under `dashboards/` for Grafana and Dynatrace, with alert rules and `docs/dashboards.md`.
- promtool unit tests for every Prometheus alert rule, run in CI with Prometheus 3.16.0.

### Fixed

- Grafana panel colors are per panel. Byte and count panels have no thresholds. Up, healthy, and CPU headroom treat a high value as good. Overcommit turns yellow at 1.0 and red at 1.5.
- Exporter process down is a separate alert from Feilong down and from SMAPI down. The process alert assumes the Prometheus job name `zvm-otel-exporter`.
- The LPAR dashboard variable is limited to the selected system and is applied to z/VM panels.
- `VM00 Name` is recorded as the exporter guest userid, not as the z/VM system name. `VM01` marks a second-level guest.
- Memory overcommit alerts are warning only. Dynatrace metric events drop the unsupported `severity` field and use the `:avg` fold.

## [0.1.0] - 2026-11-18

### Added

- Feilong REST collector for z/VM host, disk-pool, guest, virtual-switch, and SSI metrics.
- Prometheus exposition on port 9110 and OTLP export over gRPC or HTTP.
- Optional `vmcp` collector for paging, spool, and system CPU utilization.
- Fixture Feilong server and recorded `vmcp` output so tests run without a mainframe.
- Project governance files for a future Open Mainframe Project proposal.

[Unreleased]: https://github.com/ca6iya/zvm-otel-exporter/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/ca6iya/zvm-otel-exporter/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/ca6iya/zvm-otel-exporter/releases/tag/v0.1.0
