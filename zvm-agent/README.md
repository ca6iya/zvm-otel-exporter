# zvm-agent

In-process reader for one Linux guest. It aggregates `/proc`, `/proc/sysinfo`, and (on z/VM) the s390 hypfs `diag_2fc` file, then exports OTLP. An optional text fixture stands in for CP Monitor user CPU until a test LPAR can supply real monitor records.

This crate does not call Feilong or SMAPI, and it does not open `/dev/monreader`. `zvm-otel-exporter` remains the Feilong forwarder.

CPU seconds from different sources keep different names:

| Metric | Source | What a second means |
| --- | --- | --- |
| `zvm.linux.cpu.time` | `/proc/stat` | Time this Linux charged, including `cpu.state=steal` |
| `zvm.linux.hypfs.guest.cpu.time` | hypfs `diag_2fc` `used_cpu` | Hypervisor CPU time for a guest this virtual machine may query |
| `zvm.linux.runtime.cpu.time` | `/proc/PID/stat` | Current sum for the running processes of one `runtime`; a gauge, not a counter |
| `zvm.monitor.guest.cpu.time` | `--monitor-file` or `--monitor-frames` | Cumulative microseconds from a fixture or a synthetic version 1 frame, not from CP Monitor |
| `zvm.monitor.system.cpu.count` | `--monitor-frames` system domain | Logical CPU count |
| `zvm.monitor.system.cpu.utilization` | `--monitor-frames` system domain | Utilization ratio |
| `zvm.monitor.processor.utilization` | `--monitor-frames` processor domain | Per-processor ratio, label `zvm.processor.id` |
| `zvm.monitor.paging.allocated` | `--monitor-frames` storage domain | Paging pages allocated |
| `zvm.monitor.paging.used` | `--monitor-frames` storage domain | Paging pages in use |
| `zvm.monitor.paging.rate` | `--monitor-frames` storage domain | Pages per second |
| `zvm.monitor.paging.utilization` | `--monitor-frames` storage domain | Used divided by allocated |
| `zvm.monitor.scheduler.queue.depth` | `--monitor-frames` user domain | `dispatch`, `eligible`, or `dormant` |
| `zvm.monitor.user.queue.depth` | `--monitor-frames` user domain | Per-userid depth |
| `zvm.monitor.dasd.io` | `--monitor-frames` DASD domain | I/O operations per second, label `zvm.device.id` |
| `zvm.monitor.dasd.throughput` | `--monitor-frames` DASD domain | Bytes per second |
| `zvm.monitor.dispatch.latency` | processor frames | Explicit-bucket histogram, seconds |
| `zvm.agent.scrape.duration` | each snapshot | Explicit-bucket histogram, seconds |
| `zvm.monitor.decode` | `--monitor-frames` or `--monitor-file` | Counts for `skipped`, `truncated`, `unknown`, `disabled`, and `cardinality` |
| `zvm.guest.cpu.time` | Feilong, other process | Not emitted here |

`zvm-agent contract` prints that split.

## Run

Fixture data, no hypervisor:

```bash
cargo run --manifest-path zvm-agent/Cargo.toml -- --once --print \
  --proc-root zvm-agent/fixtures/proc \
  --sysinfo zvm-agent/fixtures/sysinfo.txt \
  --monitor-file zvm-agent/fixtures/monitor.txt
```

This guest's own `/proc`, and OTLP to a collector that speaks HTTP:

```bash
cargo run --manifest-path zvm-agent/Cargo.toml -- --interval 10 \
  --otlp-endpoint http://127.0.0.1:4318
```

`--otlp-endpoint` is `http://` or `https://`. Header values cross the network in clear text on `http://`, so use `https://` for a token unless the collector is on this host. `--otlp-protocol grpc` sends one unary OTLP call; the default `http` posts OTLP JSON. With no endpoint, the process prints one OTLP JSON document and exits.

`--sysinfo` defaults to `/proc/sysinfo`. A missing file is skipped. `VM00` is the hypervisor closest to this Linux. `VM00 Name` becomes `zvm.exporter.guest` and `VM00 Control Program` becomes `zvm.hypervisor`. A higher VM level is an outer hypervisor, not this guest. The userid is not copied into `zvm.system.name`. Pass `--system-name` and `--host-name` when those are known. `--guest-name` overrides the userid from sysinfo.

CPU counters from `/proc/stat` keep their absolute values. Their OTLP start time is `btime`, which is when those counters reset. Disk, network, hypfs, and monitor counters can reset without a reboot, so the first sample in the process is an offset and later samples export the increase. A raw value below the previous sample starts a new interval at 0. A one-shot print of those series is therefore 0. The absolute microseconds stay in the fixture file.

`--monitor-file` must be a regular file. A read that would pass its cap returns an error instead of a short parse.

`--hypfs` defaults to `/sys/kernel/debug/s390_hypfs/diag_2fc`. The file is the kernel image of DIAGNOSE X'2FC': a 64-byte big-endian header, then `struct diag2fc_data` records (112 bytes in Linux 6.12). `used_cpu` is treated as microseconds. `guest_name` is IBM037. A record shorter than 112 bytes is rejected. A missing file is skipped.

The monitor fixture is one `USERID MICROSECONDS` pair per line. `#` starts a comment. `--monitor-frames` reads synthetic frames, not IBM monitor records. Version 1 guest CPU frames are 24 bytes: length, magic `0xA7`, version, domain, record, microseconds, and a space-padded userid. Version 2 frames are length-prefixed and end with a checksum. The domains are system (`0x10`), processor (`0x11`), storage (`0x12`), user (`0x13`), and DASD (`0x14`). The byte layout is in [`schema/monitor_domains.json`](schema/monitor_domains.json). A truncated record, a checksum failure, or an unknown type increments `zvm.monitor.decode` and the scan continues, so a later intact frame is kept. `--domains` limits which domains are exported (`guest,system,processor,storage,user,dasd`, or `all`). Do not pass both monitor inputs. `--monreader` exits with an error. Nothing in this crate opens `/dev/monreader`.

`--temporality cumulative` is the default. `delta` exports the increase since the previous sample for counters and for the two latency histograms. Histogram bounds are explicit, in seconds: 0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, and 5. With `delta`, a batch that is dropped or refused takes its increase with it; later points do not make it up. Keep `cumulative` when that loss matters.

`--config` is a `key = value` file. `SIGHUP` reads it again and applies `batch_size`, `flush_interval_ms`, `temporality`, `domains`, `timeout_ms`, `ca_file`, `max_series`, `metrics`, and `header.Name` together. A file that does not parse leaves the previous settings in place. Batches already in the queue stay there, including when the new batch size is smaller. The collector stays the one chosen at startup, because queued batches, cumulative counts, and tokens belong to it: a file with a new `endpoint` or `protocol` is refused as a whole, and adding, changing, or removing the endpoint takes a restart. `/healthz` is not restarted. A POST that has started keeps the headers and timeout copied at its start. See `fixtures/reload.conf`.

`header.Authorization = bearer-env:ZVM_AGENT_OTLP_TOKEN` reads that variable when the request is sent. `bearer-file:PATH` reads the file on every request, so a rotated token is used without another reload. `env:NAME` sends the variable as the whole value. `headers =` with an empty value clears the list. `ca_file` is a PEM bundle for `https://` endpoints. With no bundle, the process uses the system trust store. The bundle is read at startup and on `SIGHUP`, so replacing the file has no effect before a reload. A header line cannot contain `#`; put such a value in a variable. A file that replaces an `https://` `--otlp-endpoint` with `http://` is refused unless it also lists the headers or clears them. `timeout_ms` is the per-request budget. `protocol` is `http` or `grpc`. gRPC calls a fixed route, so an endpoint with a path, including `/v1/metrics`, is refused. gRPC header names are lowercased. `max_series` limits user, guest, processor, and DASD series from one capture. `metrics` is `true` or `false`.

`--replay FILE` reads a binary capture of synthetic frames and exports one snapshot unless `--interval` is set; `flush_interval_ms` in `--config` does not repeat it. `--generate-frames FILE` writes a deterministic capture of the system, processor, storage, user, and DASD domains. `--seed` defaults to 1. Neither command opens `/dev/monreader`.

OTLP batches are kept in a bounded queue (`--queue-size`, default 8). A full queue drops the oldest batch. A collector that resets or refuses the connection is retried with exponential backoff (`--backoff-initial-ms`, `--backoff-max-ms`). `SIGTERM` and `SIGINT` flush the queue before exit (`--flush-timeout`, default 10 seconds). A batch the collector refuses for good (for example HTTP 401), or stores only in part, is not retried; the reason is printed. Samples that could not be delivered are counted and the one-shot path exits non-zero.

`--health-addr HOST:PORT` serves `GET /healthz` (`ok`). `--metrics` also serves `GET /metrics` as OpenMetrics, with `zvm_exporter_scrape_duration_seconds`, `zvm_exporter_samples_exported_total`, `zvm_exporter_samples_dropped_total`, and `zvm_exporter_buffer_depth`. The listener is off unless `--health-addr` is set. `--validate-config` checks the file, the endpoint, the CA bundle, and that every header variable is set and every token file is readable, then exits. Run it with the environment of the service. `--dump-schema` prints the JSON metric catalog. `--max-series` defaults to 4096.

The same collect pass classifies processes on this guest. `runtime=java` is a JVM that is not Tomcat or WebLogic. `runtime=tomcat` matches Catalina. `runtime=weblogic` matches `weblogic.Server`. `runtime=http` matches `httpd`, `nginx`, or `apache2`. Each runtime exports whether it is up, the process count, the current CPU seconds of those processes, resident memory from `VmRSS`, and thread count. CPU seconds are a gauge and drop when a process exits. The command line is used only to classify and is not a label. A process that exits during the scan is skipped, and so is a zombie. `up` is 0 only when the agent could see every process. When some are hidden from its user (`/proc` mounted with `hidepid`), or when it cannot rule that out, a runtime it did see has `up` 1 and no totals, and the others have no series. If the process list itself cannot be read, no runtime series are exported. The agent logs the reason once, and again when it changes. Run it as root with `CAP_SYS_PTRACE` (a container may drop it), or in the group that the mount's `gid=` option names (`hidepid=4` ignores it), to see every process. The group is not enough in a user namespace that maps group numbers, such as a rootless container: totals can still be left out there, so give the agent `CAP_SYS_PTRACE` or run it outside that namespace. `--light` skips that scan. CPU, memory, disk, network, sysinfo, hypfs, and the monitor fixture still export. Heap size, sessions, and HTTP request rates are not available from `/proc`.

## Tests

```bash
cargo test --manifest-path zvm-agent/Cargo.toml
```

The suite includes a live read of `/proc/stat` when that file exists. It does not claim a z/VM result. `diag_2fc` is tested with a constructed big-endian fixture.
