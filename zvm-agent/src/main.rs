// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use zvm_agent::config::{self, AgentSettings};
use zvm_agent::contract::{self, Origin};
use zvm_agent::error::{Error, Result};
use zvm_agent::health::{self, Stats};
use zvm_agent::histogram::{Histogram, Temporality};
use zvm_agent::monitor::{DomainSet, MONREADER_ABSENT};
use zvm_agent::otlp;
use zvm_agent::queue::{self, Backoff, Batch, Ring};
use zvm_agent::signals;
use zvm_agent::snapshot::{self, Paths};

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("zvm-agent: {err}");
            ExitCode::from(1)
        }
    }
}

struct ExportOptions {
    queue_size: usize,
    backoff_initial: Duration,
    backoff_max: Duration,
    post_timeout: Duration,
    flush_timeout: Duration,
    health_addr: Option<String>,
}

fn run(args: Vec<String>) -> Result<()> {
    if args
        .iter()
        .any(|arg| arg == "--monreader" || arg == "--help" || arg == "-h")
    {
        if args.iter().any(|arg| arg == "--monreader") {
            return Err(Error::new(MONREADER_ABSENT));
        }
        println!("{}", help());
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("contract") {
        print_contract();
        return Ok(());
    }
    let mut paths = Paths::default();
    let mut once = false;
    let mut print = false;
    let mut endpoint = None;
    let mut interval = None;
    let mut config_path = None;
    let mut temporality = Temporality::Cumulative;
    let mut domains = DomainSet::all();
    let mut headers = Vec::new();
    let mut ca_file = None;
    let mut generate = None;
    let mut replay = None;
    let mut seed = 1_u64;
    let mut seed_set = false;
    let mut protocol = otlp::Protocol::Http;
    let mut max_series = 4096_usize;
    let mut metrics = false;
    let mut validate_config = false;
    let mut dump_schema = false;
    let mut export = ExportOptions {
        queue_size: 8,
        backoff_initial: Duration::from_secs(1),
        backoff_max: Duration::from_secs(60),
        post_timeout: Duration::from_secs(10),
        flush_timeout: Duration::from_secs(10),
        health_addr: None,
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--once" => once = true,
            "--print" => print = true,
            "--otlp-endpoint" => endpoint = Some(need(&args, &mut index, arg)?),
            "--interval" => {
                let seconds = whole(&need(&args, &mut index, arg)?, "--interval")?;
                if seconds == 0 {
                    return Err(Error::new("--interval must be at least 1 second"));
                }
                interval = Some(Duration::from_secs(seconds));
            }
            "--sysinfo" => paths.sysinfo = need(&args, &mut index, arg)?.into(),
            "--proc-root" => paths.proc_root = need(&args, &mut index, arg)?.into(),
            "--hypfs" => paths.hypfs = need(&args, &mut index, arg)?.into(),
            "--monitor-file" => paths.monitor_file = Some(need(&args, &mut index, arg)?.into()),
            "--monitor-frames" => paths.monitor_frames = Some(need(&args, &mut index, arg)?.into()),
            "--replay" => replay = Some(need(&args, &mut index, arg)?),
            "--generate-frames" => generate = Some(need(&args, &mut index, arg)?),
            "--seed" => {
                seed = whole(&need(&args, &mut index, arg)?, "--seed")?;
                seed_set = true;
            }
            "--host-name" => paths.host_name = need(&args, &mut index, arg)?,
            "--system-name" => paths.system_name = need(&args, &mut index, arg)?,
            "--guest-name" => paths.guest_name = need(&args, &mut index, arg)?,
            "--light" => paths.runtimes = false,
            "--queue-size" => {
                export.queue_size = whole(&need(&args, &mut index, arg)?, "--queue-size")? as usize
            }
            "--backoff-initial-ms" => {
                let millis = whole(&need(&args, &mut index, arg)?, "--backoff-initial-ms")?;
                export.backoff_initial = Duration::from_millis(millis);
            }
            "--backoff-max-ms" => {
                let millis = whole(&need(&args, &mut index, arg)?, "--backoff-max-ms")?;
                export.backoff_max = Duration::from_millis(millis);
            }
            "--otlp-timeout" => {
                let seconds = whole(&need(&args, &mut index, arg)?, "--otlp-timeout")?;
                export.post_timeout = Duration::from_secs(seconds);
            }
            "--otlp-header" => {
                let raw = need(&args, &mut index, arg)?;
                let (name, value) = raw.split_once('=').ok_or_else(|| {
                    Error::new(
                        "--otlp-header must be Name=value, Name=bearer-env:VARIABLE, or Name=bearer-file:PATH",
                    )
                })?;
                headers.push(otlp::Header::parse(name, value)?);
            }
            "--otlp-protocol" => {
                let value = need(&args, &mut index, arg)?;
                protocol = otlp::Protocol::parse(&value)
                    .ok_or_else(|| Error::new("--otlp-protocol must be http or grpc"))?;
            }
            "--max-series" => {
                let value = whole(&need(&args, &mut index, arg)?, "--max-series")?;
                if !(1..=100_000).contains(&value) {
                    return Err(Error::new("--max-series must be from 1 to 100000"));
                }
                max_series = value as usize;
            }
            "--metrics" => metrics = true,
            "--validate-config" => validate_config = true,
            "--dump-schema" => dump_schema = true,
            "--otlp-ca-file" => ca_file = Some(need(&args, &mut index, arg)?),
            "--flush-timeout" => {
                let seconds = whole(&need(&args, &mut index, arg)?, "--flush-timeout")?;
                export.flush_timeout = Duration::from_secs(seconds);
            }
            "--health-addr" => export.health_addr = Some(need(&args, &mut index, arg)?),
            "--config" => config_path = Some(need(&args, &mut index, arg)?),
            "--temporality" => {
                let value = need(&args, &mut index, arg)?;
                temporality = Temporality::parse(&value)
                    .ok_or_else(|| Error::new("--temporality must be cumulative or delta"))?;
            }
            "--domains" => domains = DomainSet::parse(&need(&args, &mut index, arg)?)?,
            other => {
                return Err(Error::new(format!("unknown argument {other}. {HELP_HINT}")));
            }
        }
        index += 1;
    }
    if dump_schema {
        if validate_config {
            return Err(Error::new("pass either --dump-schema or --validate-config"));
        }
        println!("{}", contract::schema_json());
        return Ok(());
    }
    if seed_set && (seed == 0 || generate.is_none()) {
        return Err(Error::new(
            "--seed must be at least 1 and requires --generate-frames",
        ));
    }
    if !validate_config {
        if let Some(path) = &generate {
            let bytes = zvm_agent::monitor::synthetic_capture(seed);
            std::fs::write(path, &bytes).map_err(|_| Error::new(format!("cannot write {path}")))?;
            eprintln!("zvm-agent: wrote {} monitor bytes to {path}", bytes.len());
            if replay.is_none() {
                return Ok(());
            }
        }
    }
    if replay.is_some() && (paths.monitor_file.is_some() || paths.monitor_frames.is_some()) {
        return Err(Error::new(
            "--replay replaces --monitor-file and --monitor-frames",
        ));
    }
    let replaying = replay.is_some();
    if let Some(path) = replay {
        paths.monitor_frames = Some(path.into());
    }
    if paths.monitor_file.is_some() && paths.monitor_frames.is_some() {
        return Err(Error::new(
            "pass either --monitor-file or --monitor-frames, not both",
        ));
    }
    let ca = match &ca_file {
        Some(path) => Some(otlp::CaBundle::load(path)?),
        None => None,
    };
    if export.queue_size == 0 || export.queue_size > 1024 {
        return Err(Error::new("--queue-size must be from 1 to 1024"));
    }
    if export.backoff_initial.is_zero() || export.backoff_max < export.backoff_initial {
        return Err(Error::new(
            "--backoff-initial-ms must be positive and not above --backoff-max-ms",
        ));
    }
    if export.post_timeout.is_zero() || export.flush_timeout.is_zero() {
        return Err(Error::new("timeouts must be at least 1 second"));
    }
    let mut live = AgentSettings {
        endpoint,
        batch_size: export.queue_size,
        flush_interval: interval.unwrap_or(Duration::from_secs(10)),
        temporality,
        domains,
        headers,
        ca,
        timeout: export.post_timeout,
        protocol,
        max_series,
        metrics,
    };
    if let Some(path) = &config_path {
        let overlay = config::load_file(Path::new(path), &live)?;
        // A replay runs once unless --interval asks for more.
        if overlay.flush_interval_set && !once && !replaying {
            interval = Some(overlay.settings.flush_interval);
        }
        live = overlay.settings;
    }
    if live.endpoint.is_none() && !validate_config {
        print = true;
    }
    if live.metrics && export.health_addr.is_none() {
        return Err(Error::new("--metrics requires --health-addr"));
    }
    if let Some(endpoint) = &live.endpoint {
        otlp::check_route(endpoint, live.protocol)?;
    }
    // Without an endpoint the snapshot is only printed, so no token is needed.
    if validate_config || live.endpoint.is_some() {
        otlp::check_headers(&live.headers)?;
    }
    if validate_config {
        eprintln!("zvm-agent: configuration ok");
        return Ok(());
    }
    paths.domains = live.domains;
    paths.max_series = live.max_series;
    signals::install();
    let stats = Arc::new(Stats::default());
    let health_server = match &export.health_addr {
        Some(addr) => {
            let server = health::spawn(addr, Arc::clone(&stats), live.metrics)?;
            eprintln!("zvm-agent: health http://{}/healthz", server.addr);
            if live.metrics {
                eprintln!("zvm-agent: metrics http://{}/metrics", server.addr);
            }
            Some(server)
        }
        None => None,
    };
    let mut ring = Ring::new(live.batch_size);
    let mut backoff = Backoff::new(export.backoff_initial, export.backoff_max);
    let mut unknown_starts = snapshot::UnknownStarts::default();
    let mut dispatch_hist = Histogram::dispatch();
    let mut scrape_hist = Histogram::scrape();
    let mut pause = live.flush_interval;
    let mut next_scrape = Instant::now();
    let mut next_export = Instant::now();
    let mut retrying = false;
    let mut failure = None;
    loop {
        if signals::stop_requested() {
            break;
        }
        if signals::take_reload() {
            reload_config(
                config_path.as_deref(),
                &mut live,
                &mut pause,
                &mut next_scrape,
                &mut next_export,
                &mut backoff,
                &mut paths,
                &mut ring,
                &mut unknown_starts,
                &mut dispatch_hist,
                &mut scrape_hist,
                &stats,
                export.health_addr.is_some(),
            );
            // An idle export waits for the next scrape, which may now be
            // sooner. A retry keeps its backoff.
            if !retrying {
                next_export = next_export.min(next_scrape);
            }
        }
        if Instant::now() >= next_scrape {
            let began = Instant::now();
            paths.domains = live.domains;
            let mut snapshot = match snapshot::collect(&paths) {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    // Batches from earlier scrapes still get their flush.
                    failure = Some(err);
                    break;
                }
            };
            stats.add_dropped(snapshot.cardinality_dropped());
            let elapsed = began.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
            stats.set_scrape_ns(elapsed);
            let now = snapshot::unix_nanos();
            for sample in &snapshot.dispatch_seconds {
                dispatch_hist.observe(*sample, now);
            }
            scrape_hist.observe(elapsed as f64 / 1_000_000_000.0, now);
            if live.domains.processor() {
                snapshot
                    .histograms
                    .push(dispatch_hist.view(live.temporality, now));
            }
            snapshot
                .histograms
                .push(scrape_hist.view(live.temporality, now));
            unknown_starts.apply(&mut snapshot, now, live.temporality);
            let body = otlp::metrics_json(&snapshot, now, live.temporality);
            if print {
                println!("{body}");
            }
            if live.endpoint.is_some() {
                let dropped = ring.push(Batch {
                    body,
                    samples: snapshot.points.len() as u64 + snapshot.histograms.len() as u64,
                });
                if dropped > 0 {
                    stats.add_dropped(dropped);
                    eprintln!("zvm-agent: OTLP queue dropped {dropped} samples");
                }
                stats.set_depth(ring.len() as u64);
            }
            next_scrape = Instant::now() + pause;
        }
        if once || interval.is_none() {
            if let Some(target) = live.export_target() {
                flush(
                    &mut ring,
                    &target,
                    &mut backoff,
                    export.flush_timeout,
                    &stats,
                    true,
                )?;
            }
            drop(health_server);
            return Ok(());
        }
        if let Some(target) = live.export_target() {
            if Instant::now() >= next_export {
                let progress = send_ready(&mut ring, &target, &stats);
                if progress.exported > 0 {
                    backoff.reset();
                }
                retrying = progress.failed;
                if progress.failed {
                    let delay = backoff.next();
                    next_export = Instant::now() + delay;
                    eprintln!("zvm-agent: OTLP export failed; retrying in {delay:?}");
                } else if ring.is_empty() {
                    backoff.reset();
                    next_export = next_scrape;
                } else {
                    backoff.reset();
                    next_export = Instant::now();
                }
            }
        }
        let wake = if live.endpoint.is_some() {
            next_scrape.min(next_export)
        } else {
            next_scrape
        };
        sleep_until(wake);
    }
    if let Some(target) = live.export_target() {
        flush(
            &mut ring,
            &target,
            &mut backoff,
            export.flush_timeout,
            &stats,
            false,
        )?;
    }
    drop(health_server);
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Print a response that ends a batch without storing all of it. The queue
/// drops that batch, so this line is the only record of why.
fn report_rejection(result: Result<()>) -> Result<()> {
    if let Err(err) = &result {
        if !err.retryable() {
            eprintln!("zvm-agent: {err}; not retrying");
        }
    }
    result
}

fn send_ready(
    ring: &mut Ring,
    target: &otlp::ExportTarget,
    stats: &Stats,
) -> queue::ExportProgress {
    let deadline = Instant::now() + target.timeout;
    let progress = queue::export_queued(
        ring,
        |body| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut limited = target.clone();
            limited.timeout = target.timeout.min(remaining);
            report_rejection(otlp::post_export(&limited, body))
        },
        signals::stop_requested,
        deadline,
    );
    stats.add_exported(progress.exported);
    stats.add_dropped(progress.dropped);
    stats.set_depth(ring.len() as u64);
    progress
}

fn flush(
    ring: &mut Ring,
    target: &otlp::ExportTarget,
    backoff: &mut Backoff,
    flush_timeout: Duration,
    stats: &Stats,
    strict: bool,
) -> Result<()> {
    let deadline = Instant::now() + flush_timeout;
    let mut undelivered: u64 = 0;
    while !ring.is_empty() && Instant::now() < deadline {
        let slice = target
            .timeout
            .min(deadline.saturating_duration_since(Instant::now()));
        if slice.is_zero() {
            break;
        }
        let progress = queue::export_queued(
            ring,
            |body| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(Error::new("flush deadline reached"));
                }
                let mut limited = target.clone();
                limited.timeout = target.timeout.min(remaining);
                report_rejection(otlp::post_export(&limited, body))
            },
            || false,
            deadline,
        );
        stats.add_exported(progress.exported);
        stats.add_dropped(progress.dropped);
        undelivered = undelivered.saturating_add(progress.dropped);
        stats.set_depth(ring.len() as u64);
        if progress.exported > 0 {
            backoff.reset();
        }
        if ring.is_empty() {
            break;
        }
        if !progress.failed {
            continue;
        }
        let delay = backoff
            .next()
            .min(deadline.saturating_duration_since(Instant::now()));
        if delay.is_zero() {
            break;
        }
        eprintln!("zvm-agent: OTLP export failed; retrying in {delay:?}");
        thread::sleep(delay);
    }
    let leftover = ring.take_samples();
    stats.add_dropped(leftover);
    stats.set_depth(0);
    undelivered = undelivered.saturating_add(leftover);
    if undelivered == 0 {
        return Ok(());
    }
    let message = format!("OTLP export failed; {undelivered} samples were not delivered");
    if strict {
        return Err(Error::new(message));
    }
    eprintln!("zvm-agent: {message}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reload_config(
    config_path: Option<&str>,
    live: &mut AgentSettings,
    pause: &mut Duration,
    next_scrape: &mut Instant,
    next_export: &mut Instant,
    backoff: &mut Backoff,
    paths: &mut Paths,
    ring: &mut Ring,
    unknown_starts: &mut snapshot::UnknownStarts,
    dispatch_hist: &mut Histogram,
    scrape_hist: &mut Histogram,
    stats: &Stats,
    has_health_addr: bool,
) {
    let Some(path) = config_path else {
        eprintln!("zvm-agent: SIGHUP ignored; pass --config to enable reload");
        return;
    };
    match config::load_file(Path::new(path), live).and_then(|overlay| {
        // Queued batches and cumulative counts belong to the first collector.
        if overlay.settings.endpoint != live.endpoint || overlay.settings.protocol != live.protocol
        {
            return Err(Error::new("restart to apply the new endpoint or protocol"));
        }
        if overlay.settings.metrics && !has_health_addr {
            return Err(Error::new("--metrics requires --health-addr"));
        }
        if let Some(endpoint) = &overlay.settings.endpoint {
            otlp::check_route(endpoint, overlay.settings.protocol)?;
            otlp::check_headers(&overlay.settings.headers)?;
        }
        Ok(overlay)
    }) {
        Ok(overlay) => {
            if overlay.settings.temporality != live.temporality {
                unknown_starts.reset_delta();
                let now = snapshot::unix_nanos();
                dispatch_hist.align_delta(now);
                scrape_hist.align_delta(now);
            }
            if overlay.settings.flush_interval != live.flush_interval {
                *next_scrape = Instant::now() + overlay.settings.flush_interval;
            }
            if overlay.settings.headers != live.headers || overlay.settings.ca != live.ca {
                backoff.reset();
                *next_export = Instant::now();
            }
            stats.set_serve_metrics(overlay.settings.metrics);
            ring.set_capacity(overlay.settings.batch_size);
            *live = overlay.settings;
            *pause = live.flush_interval;
            paths.domains = live.domains;
            paths.max_series = live.max_series;
            eprintln!(
                "zvm-agent: reloaded config (batch {}, interval {}ms, {}, domains {}, headers {}, timeout {}ms, {}, max_series {})",
                live.batch_size,
                live.flush_interval.as_millis(),
                live.temporality.name(),
                live.domains.names(),
                live.headers.len(),
                live.timeout.as_millis(),
                live.protocol.name(),
                live.max_series
            );
        }
        Err(err) => eprintln!("zvm-agent: config reload failed: {err}"),
    }
}

fn sleep_until(deadline: Instant) {
    while !signals::stop_requested() && !signals::reload_requested() && Instant::now() < deadline {
        let slice = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(200));
        if slice.is_zero() {
            break;
        }
        thread::sleep(slice);
    }
}

fn whole(text: &str, flag: &str) -> Result<u64> {
    text.parse()
        .map_err(|_| Error::new(format!("{flag} must be a whole number")))
}

fn need(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| Error::new(format!("{flag} needs a value")))
}

fn print_contract() {
    println!("name\torigin\tunit\tnote");
    for series in contract::contract() {
        let origin = match series.origin {
            Origin::GuestFile => "guest-file",
            Origin::MonitorFixture => "monitor-fixture",
            Origin::FeilongExporter => "feilong-exporter",
        };
        println!(
            "{}\t{origin}\t{}\t{}",
            series.name, series.unit, series.note
        );
    }
}

const HELP_HINT: &str = "Run zvm-agent --help.";

fn help() -> &'static str {
    "\
zvm-agent reads this Linux guest and exports OTLP metrics.

  zvm-agent [--once] [--print] [--otlp-endpoint http://host:4318]
            [--interval SECONDS] [--otlp-timeout SECONDS]
            [--otlp-protocol http|grpc] [--otlp-header Name=value]
            [--otlp-ca-file PATH] [--max-series N]
            [--queue-size N] [--backoff-initial-ms N] [--backoff-max-ms N]
            [--flush-timeout SECONDS] [--health-addr HOST:PORT] [--metrics]
            [--config PATH] [--validate-config] [--dump-schema]
            [--temporality cumulative|delta]
            [--domains guest,system,processor,storage,user,dasd]
            [--proc-root PATH] [--sysinfo PATH] [--hypfs PATH]
            [--monitor-file PATH] [--monitor-frames PATH]
            [--replay FILE] [--generate-frames FILE] [--seed N]
            [--host-name NAME] [--system-name NAME] [--guest-name USERID]
            [--light]
  zvm-agent contract

--proc-root defaults to /proc. Missing /proc/sysinfo and a missing hypfs
file are skipped. --monitor-file is a fixture of 'USERID MICROSECONDS' lines.
--monitor-frames is a file of synthetic monitor frames. Version 1 guest CPU
frames are 24 bytes. Version 2 frames add system, processor, storage, user,
and DASD domains. A truncated or unknown record is counted and does not hide
the next intact frame. --domains chooses which of those domains are exported.
Neither input reads /dev/monreader. --monreader is rejected.
--light skips the Java, Tomcat, WebLogic, and HTTP process scan and keeps the
guest file metrics.

OTLP batches sit in a bounded queue. A collector that is down is retried
with exponential backoff. SIGTERM and SIGINT flush that queue before exit.
SIGHUP reloads --config (batch size, flush interval, temporality, enabled
domains, headers, CA bundle, and timeout) without dropping batches already
queued and without restarting /healthz. A file with a new endpoint or
protocol is refused as a whole; restart instead. A request that has started keeps the
headers and timeout it copied at the start. --temporality is
cumulative or delta. Histograms use explicit buckets. Cumulative is the default.

--otlp-endpoint accepts http:// and https://. --otlp-protocol is http (OTLP
JSON, the default) or grpc (one unary MetricsService call). https:// verifies
the collector with the CA bundle from --otlp-ca-file or ca_file in --config,
or with the public roots when no bundle is set. --otlp-header is Name=value.
A value of env:VARIABLE or bearer-env:VARIABLE is read from the environment
when the request is sent. bearer-file:PATH is read from that file on every
request, so a token rotated on disk is picked up without a reload. gRPC
header names are lowercased. The token is not stored in the config file. The
same keys in --config are header.Name, ca_file, timeout_ms, protocol,
max_series, and metrics.

--max-series caps user, guest, processor, and DASD series from a capture.
Extra ids are counted on zvm.monitor.decode with state cardinality and are
not kept. --metrics serves GET /metrics as OpenMetrics next to /healthz and
requires --health-addr. --validate-config checks the config syntax, the CA
bundle, and that each header variable and bearer-file can be read, then
exits. --dump-schema prints the JSON metric catalog.

--replay FILE reads a binary capture and runs one export unless --interval is
set; flush_interval_ms in --config does not repeat it. --generate-frames FILE
writes a deterministic capture of every decoded domain. --seed selects that capture and defaults to 1. --replay does not open
/dev/monreader.

zvm.linux.cpu.time is /proc/stat. zvm.linux.hypfs.guest.cpu.time is DIAG 2FC.
zvm.monitor.guest.cpu.time is the fixture or the synthetic frames.
zvm.monitor.dispatch.latency and zvm.agent.scrape.duration are histograms.
zvm.guest.cpu.time stays in the Feilong exporter."
}
