// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::contract::{
    self, AGENT_UP, HYPFS_GUEST_CPU_TIME, HYPFS_GUEST_MEMORY_LIMIT, HYPFS_GUEST_MEMORY_USAGE,
    LINUX_CPU_TIME, LINUX_DISK_IO, LINUX_MEMORY_LIMIT, LINUX_MEMORY_USAGE, LINUX_NETWORK_IO,
    LINUX_SYSTEM_INFO, MONITOR_DASD_IO, MONITOR_DASD_THROUGHPUT, MONITOR_DECODE,
    MONITOR_GUEST_CPU_TIME, MONITOR_PAGING_ALLOCATED, MONITOR_PAGING_RATE, MONITOR_PAGING_USED,
    MONITOR_PAGING_UTILIZATION, MONITOR_PROCESSOR_UTILIZATION, MONITOR_SCHEDULER_QUEUE,
    MONITOR_SYSTEM_CPU_COUNT, MONITOR_SYSTEM_CPU_UTILIZATION, MONITOR_USER_QUEUE, RUNTIME_CPU_TIME,
    RUNTIME_MEMORY, RUNTIME_PROCESSES, RUNTIME_THREADS, RUNTIME_UP,
};
use crate::error::{Error, Result};
use crate::histogram::{HistogramSeries, Temporality};
use crate::hypfs;
use crate::monitor;
use crate::procfs;
use crate::runtime;
use crate::sysinfo::{self, SYSINFO_CAP};

/// `/proc` files can list every device. 1 MiB is enough for a guest and still bounded.
const PROC_CAP: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Gauge,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub name: &'static str,
    pub description: &'static str,
    pub unit: &'static str,
    pub kind: Kind,
    pub attributes: Vec<(String, String)>,
    pub value: f64,
    /// Cumulative start, Unix nanoseconds. `0` means the source reset is unknown
    /// and [`UnknownStarts`] must rebase the point before export.
    pub start_unix_nano: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub resource: Vec<(String, String)>,
    pub points: Vec<Point>,
    pub histograms: Vec<HistogramSeries>,
    /// Dispatch latencies, in seconds, from processor frames in this scrape.
    pub dispatch_seconds: Vec<f64>,
}

impl Snapshot {
    /// Series dropped during this scrape because `--max-series` was reached.
    pub fn cardinality_dropped(&self) -> u64 {
        self.points
            .iter()
            .find(|point| {
                point.name == MONITOR_DECODE
                    && point.attributes.iter().any(|(key, value)| {
                        key == "zvm.monitor.decode.state" && value == "cardinality"
                    })
            })
            .map(|point| point.value as u64)
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug)]
pub struct Paths {
    pub sysinfo: PathBuf,
    pub proc_root: PathBuf,
    pub hypfs: PathBuf,
    pub monitor_file: Option<PathBuf>,
    pub monitor_frames: Option<PathBuf>,
    pub domains: monitor::DomainSet,
    pub host_name: String,
    pub system_name: String,
    pub guest_name: String,
    pub arch: String,
    /// Maximum user, guest, processor, and DASD series kept from one capture.
    pub max_series: usize,
    /// When false, skip the Java, Tomcat, WebLogic, and HTTP process scan.
    pub runtimes: bool,
}

pub const DEFAULT_MAX_SERIES: usize = 4096;

impl Default for Paths {
    fn default() -> Self {
        Self {
            sysinfo: PathBuf::from("/proc/sysinfo"),
            proc_root: PathBuf::from("/proc"),
            hypfs: PathBuf::from("/sys/kernel/debug/s390_hypfs/diag_2fc"),
            monitor_file: None,
            monitor_frames: None,
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: std::env::consts::ARCH.to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: true,
        }
    }
}

struct RuntimeRow {
    totals: runtime::RuntimeTotals,
    /// False when only `up` is known, because some processes were not visible.
    measured: bool,
}

/// The runtimes to export. A zero that was not measured is left out: after an
/// incomplete scan only a runtime that was seen is reported, as up.
fn runtime_rows(proc_root: &Path) -> Vec<RuntimeRow> {
    static REPORTED: Mutex<Option<String>> = Mutex::new(None);
    let (rows, problem) = match runtime::scan(proc_root) {
        Ok(scan) => {
            let complete = scan.complete;
            let rows = scan
                .totals
                .into_iter()
                .filter(|totals| complete || totals.processes > 0)
                .map(|totals| RuntimeRow {
                    totals,
                    measured: complete,
                })
                .collect();
            let problem = (!complete).then(|| {
                "some processes may be hidden from this user; runtime totals are not exported"
                    .to_string()
            });
            (rows, problem)
        }
        Err(err) => (
            Vec::new(),
            Some(format!("{err}; runtime series are not exported")),
        ),
    };
    let mut reported = REPORTED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(problem) = new_problem(&mut reported, problem) {
        eprintln!("zvm-agent: {problem}");
    }
    rows
}

/// The problem to log: once per change of the reason, not once per scrape.
fn new_problem(reported: &mut Option<String>, problem: Option<String>) -> Option<String> {
    if *reported == problem {
        return None;
    }
    reported.clone_from(&problem);
    problem
}

pub fn collect(paths: &Paths) -> Result<Snapshot> {
    let stat_text = read_text(&paths.proc_root.join("stat"), PROC_CAP)?;
    let meminfo = read_text(&paths.proc_root.join("meminfo"), PROC_CAP)?;
    let diskstats = read_text(&paths.proc_root.join("diskstats"), PROC_CAP)?;
    let netdev = read_text(&paths.proc_root.join("net/dev"), PROC_CAP)?;
    let stat = procfs::parse_stat(&stat_text)?;
    let cpus = stat.cpus;
    let boot_ns = stat
        .btime_seconds
        .map(|seconds| seconds.saturating_mul(1_000_000_000))
        .unwrap_or(0);
    let memory = procfs::parse_meminfo(&meminfo)?;
    let disks = procfs::parse_diskstats(&diskstats)?;
    let nics = procfs::parse_netdev(&netdev)?;

    let mut identity = if paths.sysinfo.is_file() {
        sysinfo::parse_sysinfo(&read_text(&paths.sysinfo, SYSINFO_CAP)?)
    } else {
        std::collections::BTreeMap::new()
    };
    if !paths.guest_name.is_empty() {
        identity.insert("exporter_guest".to_string(), clip(&paths.guest_name));
    }
    let mut resource = Vec::new();
    push_attr(&mut resource, "host.arch", &paths.arch);
    push_attr(&mut resource, "service.name", "zvm-agent");
    push_attr(&mut resource, "host.name", &paths.host_name);
    push_attr(&mut resource, "zvm.host.name", &paths.host_name);
    push_attr(&mut resource, "zvm.system.name", &paths.system_name);
    for (field, key) in [
        ("lpar_name", "zvm.lpar.name"),
        ("lpar_number", "zvm.lpar.number"),
        ("cpc_type", "zvm.cpc.type"),
        ("cpc_model", "zvm.cpc.model"),
        ("cpc_sequence", "zvm.cpc.sequence"),
        ("cpc_plant", "zvm.cpc.plant"),
        ("hypervisor", "zvm.hypervisor"),
        ("exporter_guest", "zvm.exporter.guest"),
        ("vm_level", "zvm.vm.level"),
    ] {
        if let Some(value) = identity.get(field) {
            push_attr(&mut resource, key, value);
        }
    }
    resource.sort_by(|left, right| left.0.cmp(&right.0));

    let mut points = Vec::new();
    if !resource.is_empty() {
        points.push(Point {
            name: LINUX_SYSTEM_INFO,
            description: "Local guest identity from /proc/sysinfo. Value is always 1.",
            unit: "1",
            kind: Kind::Gauge,
            attributes: resource.clone(),
            value: 1.0,
            start_unix_nano: 0,
        });
    }
    points.push(Point {
        name: AGENT_UP,
        description: "1 when zvm-agent built this snapshot.",
        unit: "1",
        kind: Kind::Gauge,
        attributes: Vec::new(),
        value: 1.0,
        start_unix_nano: 0,
    });
    for cpu in cpus {
        points.push(Point {
            name: LINUX_CPU_TIME,
            description:
                "CPU time from /proc/stat. cpu.state=steal is Linux steal, not z/VM virtual time.",
            unit: "s",
            kind: Kind::Counter,
            attributes: vec![
                ("cpu".to_string(), cpu.cpu),
                ("cpu.state".to_string(), cpu.state.to_string()),
            ],
            value: cpu.seconds,
            start_unix_nano: boot_ns,
        });
    }
    points.push(gauge(
        LINUX_MEMORY_LIMIT,
        "MemTotal from /proc/meminfo.",
        "By",
        memory.limit_bytes,
    ));
    points.push(gauge(
        LINUX_MEMORY_USAGE,
        "MemTotal minus MemAvailable.",
        "By",
        memory.usage_bytes,
    ));
    for disk in disks {
        points.push(counter_dir(
            LINUX_DISK_IO,
            "Bytes read or written from /proc/diskstats.",
            "By",
            "disk.io.direction",
            "read",
            &disk.device,
            "device",
            disk.read_bytes,
            0,
        ));
        points.push(counter_dir(
            LINUX_DISK_IO,
            "Bytes read or written from /proc/diskstats.",
            "By",
            "disk.io.direction",
            "write",
            &disk.device,
            "device",
            disk.write_bytes,
            0,
        ));
    }
    for nic in nics {
        points.push(counter_dir(
            LINUX_NETWORK_IO,
            "Bytes from /proc/net/dev.",
            "By",
            "network.io.direction",
            "receive",
            &nic.device,
            "network.interface.name",
            nic.receive_bytes,
            0,
        ));
        points.push(counter_dir(
            LINUX_NETWORK_IO,
            "Bytes from /proc/net/dev.",
            "By",
            "network.io.direction",
            "transmit",
            &nic.device,
            "network.interface.name",
            nic.transmit_bytes,
            0,
        ));
    }

    if paths.runtimes {
        for row in runtime_rows(&paths.proc_root) {
            let attr = vec![("runtime".to_string(), row.totals.runtime.to_string())];
            points.push(Point {
                name: RUNTIME_UP,
                description: "1 when at least one process of this runtime is running.",
                unit: "1",
                kind: Kind::Gauge,
                attributes: attr.clone(),
                value: if row.totals.processes > 0 { 1.0 } else { 0.0 },
                start_unix_nano: 0,
            });
            if !row.measured {
                continue;
            }
            points.push(Point {
                name: RUNTIME_PROCESSES,
                description: "Processes classified as this runtime. Command lines are not labels.",
                unit: "{process}",
                kind: Kind::Gauge,
                attributes: attr.clone(),
                value: row.totals.processes as f64,
                start_unix_nano: 0,
            });
            points.push(Point {
            name: RUNTIME_CPU_TIME,
            description: "Current sum of CPU seconds for processes of this runtime. It drops when a process exits.",
            unit: "s",
            kind: Kind::Gauge,
            attributes: attr.clone(),
            value: row.totals.cpu_seconds,
            start_unix_nano: 0,
        });
            points.push(Point {
                name: RUNTIME_MEMORY,
                description: "Sum of resident memory for this runtime. Not JVM heap.",
                unit: "By",
                kind: Kind::Gauge,
                attributes: attr.clone(),
                value: row.totals.memory_bytes,
                start_unix_nano: 0,
            });
            points.push(Point {
                name: RUNTIME_THREADS,
                description: "Sum of threads for this runtime.",
                unit: "{thread}",
                kind: Kind::Gauge,
                attributes: attr,
                value: row.totals.threads as f64,
                start_unix_nano: 0,
            });
        }
    }

    if paths.hypfs.is_file() {
        let bytes = read_bytes(&paths.hypfs, 2 * 1024 * 1024)?;
        for guest in hypfs::parse_diag_2fc(&bytes)? {
            let attr = vec![("zvm.guest.id".to_string(), guest.id)];
            points.push(Point {
                name: HYPFS_GUEST_CPU_TIME,
                description: "DIAG 2FC used_cpu for one guest, in seconds.",
                unit: "s",
                kind: Kind::Counter,
                attributes: attr.clone(),
                value: guest.cpu_time_seconds,
                start_unix_nano: 0,
            });
            points.push(Point {
                name: HYPFS_GUEST_MEMORY_USAGE,
                description: "DIAG 2FC mem_used_kb converted to bytes.",
                unit: "By",
                kind: Kind::Gauge,
                attributes: attr.clone(),
                value: guest.memory_usage_bytes,
                start_unix_nano: 0,
            });
            points.push(Point {
                name: HYPFS_GUEST_MEMORY_LIMIT,
                description: "DIAG 2FC mem_max_kb converted to bytes.",
                unit: "By",
                kind: Kind::Gauge,
                attributes: attr,
                value: guest.memory_limit_bytes,
                start_unix_nano: 0,
            });
        }
    }

    let mut budget = SeriesBudget::new(paths.max_series);
    if let Some(path) = &paths.monitor_file {
        let text = String::from_utf8_lossy(&monitor_bytes(path)?).into_owned();
        let guests = monitor::parse_fixture(&text)?;
        if paths.domains.guest() {
            push_monitor_guests(
                &mut points,
                guests,
                "Cumulative virtual CPU seconds from the monitor fixture.",
                &mut budget,
            );
        }
    }

    let mut dispatch_seconds = Vec::new();
    if let Some(path) = &paths.monitor_frames {
        let parsed = monitor::parse_frames(&monitor_bytes(path)?);
        let disabled = push_frame_samples(
            &mut points,
            &mut dispatch_seconds,
            &parsed,
            paths.domains,
            &mut budget,
        );
        if parsed.skipped > 0
            || parsed.truncated > 0
            || parsed.unknown > 0
            || disabled > 0
            || budget.dropped > 0
        {
            eprintln!(
                "zvm-agent: monitor frames in {}: skipped {} malformed, truncated {}, unknown {}, disabled {}, cardinality {}",
                path.display(),
                parsed.skipped,
                parsed.truncated,
                parsed.unknown,
                disabled,
                budget.dropped
            );
        }
    } else if let Some(path) = &paths.monitor_file {
        if budget.dropped > 0 {
            eprintln!(
                "zvm-agent: monitor fixture in {}: cardinality {}",
                path.display(),
                budget.dropped
            );
        }
    }
    if paths.monitor_frames.is_some() || paths.monitor_file.is_some() || budget.dropped > 0 {
        points.push(labeled(
            MONITOR_DECODE,
            "Synthetic monitor frames that were skipped, truncated, unknown, or disabled.",
            "{record}",
            Kind::Gauge,
            vec![(
                "zvm.monitor.decode.state".to_string(),
                "cardinality".to_string(),
            )],
            budget.dropped as f64,
        ));
    }

    points.retain(|point| contract::emits(point.name));
    points.sort_by(|left, right| {
        left.name
            .cmp(right.name)
            .then_with(|| left.attributes.cmp(&right.attributes))
    });
    Ok(Snapshot {
        resource,
        points,
        histograms: Vec::new(),
        dispatch_seconds,
    })
}

pub fn unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
}

struct SeriesBudget {
    left: usize,
    dropped: u64,
}

impl SeriesBudget {
    fn new(max_series: usize) -> Self {
        Self {
            left: max_series,
            dropped: 0,
        }
    }

    fn allow(&mut self, count: usize) -> bool {
        if self.left >= count {
            self.left -= count;
            true
        } else {
            self.dropped = self.dropped.saturating_add(count as u64);
            false
        }
    }
}

fn push_frame_samples(
    points: &mut Vec<Point>,
    dispatch_seconds: &mut Vec<f64>,
    parsed: &monitor::FrameParse,
    domains: monitor::DomainSet,
    budget: &mut SeriesBudget,
) -> u64 {
    let mut disabled = 0_u64;
    if domains.guest() {
        push_monitor_guests(
            points,
            parsed.guests.clone(),
            "Cumulative virtual CPU seconds recovered from a synthetic monitor frame.",
            budget,
        );
    } else {
        disabled = disabled.saturating_add(parsed.guests.len() as u64);
    }
    if domains.system() {
        if let Some(system) = parsed.systems.last() {
            points.push(gauge(
                MONITOR_SYSTEM_CPU_COUNT,
                "Logical CPUs from a synthetic system-domain frame.",
                "{cpu}",
                system.cpu_count as f64,
            ));
            points.push(gauge(
                MONITOR_SYSTEM_CPU_UTILIZATION,
                "System CPU utilization from a synthetic system-domain frame.",
                "1",
                system.utilization,
            ));
        }
    } else {
        disabled = disabled.saturating_add(parsed.systems.len() as u64);
    }
    if domains.processor() {
        let mut last = std::collections::BTreeMap::<u16, &monitor::ProcessorSample>::new();
        for cpu in &parsed.processors {
            dispatch_seconds.push(cpu.dispatch_us as f64 / 1_000_000.0);
            last.insert(cpu.id, cpu);
        }
        for (id, cpu) in last {
            if !budget.allow(1) {
                continue;
            }
            points.push(labeled(
                MONITOR_PROCESSOR_UTILIZATION,
                "Processor utilization from a synthetic processor frame.",
                "1",
                Kind::Gauge,
                vec![("zvm.processor.id".to_string(), id.to_string())],
                cpu.utilization,
            ));
        }
    } else {
        disabled = disabled.saturating_add(parsed.processors.len() as u64);
    }
    if domains.storage() {
        if let Some(storage) = parsed.storage.last() {
            let utilization = if storage.allocated_pages == 0 {
                0.0
            } else {
                storage.used_pages as f64 / storage.allocated_pages as f64
            };
            points.push(gauge(
                MONITOR_PAGING_ALLOCATED,
                "Paging pages allocated, from a synthetic storage frame.",
                "{page}",
                storage.allocated_pages as f64,
            ));
            points.push(gauge(
                MONITOR_PAGING_USED,
                "Paging pages in use, from a synthetic storage frame.",
                "{page}",
                storage.used_pages as f64,
            ));
            points.push(gauge(
                MONITOR_PAGING_RATE,
                "Paging rate from a synthetic storage frame.",
                "{page}/s",
                storage.rate_pages_per_sec as f64,
            ));
            points.push(gauge(
                MONITOR_PAGING_UTILIZATION,
                "Paging pages in use divided by pages allocated.",
                "1",
                utilization,
            ));
        }
    } else {
        disabled = disabled.saturating_add(parsed.storage.len() as u64);
    }
    if domains.user() {
        if let Some(queues) = parsed.schedulers.last() {
            for (queue, depth) in [
                ("dispatch", queues.dispatch),
                ("eligible", queues.eligible),
                ("dormant", queues.dormant),
            ] {
                points.push(labeled(
                    MONITOR_SCHEDULER_QUEUE,
                    "Scheduler list depth from a synthetic user-domain frame.",
                    "{guest}",
                    Kind::Gauge,
                    vec![("zvm.scheduler.queue".to_string(), queue.to_string())],
                    depth as f64,
                ));
            }
        }
        let mut values = std::collections::BTreeMap::<String, u32>::new();
        let mut order = Vec::<String>::new();
        for user in &parsed.users {
            if !values.contains_key(&user.id) {
                order.push(user.id.clone());
            }
            values.insert(user.id.clone(), user.depth);
        }
        for id in order {
            if !budget.allow(1) {
                continue;
            }
            let depth = values.remove(&id).unwrap_or(0);
            points.push(labeled(
                MONITOR_USER_QUEUE,
                "Per-userid queue depth from a synthetic user-domain frame.",
                "{thread}",
                Kind::Gauge,
                vec![("zvm.guest.id".to_string(), id)],
                depth as f64,
            ));
        }
    } else {
        disabled = disabled.saturating_add(parsed.schedulers.len() as u64);
        disabled = disabled.saturating_add(parsed.users.len() as u64);
    }
    if domains.dasd() {
        let mut values = std::collections::BTreeMap::<u16, &monitor::DasdSample>::new();
        for sample in &parsed.dasd {
            values.insert(sample.device, sample);
        }
        for (device, sample) in values {
            if !budget.allow(2) {
                continue;
            }
            let id = format!("{device:04X}");
            points.push(labeled(
                MONITOR_DASD_IO,
                "DASD I/O rate from a synthetic DASD frame.",
                "{io}/s",
                Kind::Gauge,
                vec![("zvm.device.id".to_string(), id.clone())],
                sample.io_per_sec as f64,
            ));
            points.push(labeled(
                MONITOR_DASD_THROUGHPUT,
                "DASD byte rate from a synthetic DASD frame.",
                "By/s",
                Kind::Gauge,
                vec![("zvm.device.id".to_string(), id)],
                sample.bytes_per_sec as f64,
            ));
        }
    } else {
        disabled = disabled.saturating_add(parsed.dasd.len() as u64);
    }
    for (state, value) in [
        ("skipped", parsed.skipped),
        ("truncated", parsed.truncated),
        ("unknown", parsed.unknown),
        ("disabled", disabled),
    ] {
        points.push(labeled(
            MONITOR_DECODE,
            "Synthetic monitor frames that were skipped, truncated, unknown, or disabled.",
            "{record}",
            Kind::Gauge,
            vec![("zvm.monitor.decode.state".to_string(), state.to_string())],
            value as f64,
        ));
    }
    disabled
}

fn labeled(
    name: &'static str,
    description: &'static str,
    unit: &'static str,
    kind: Kind,
    attributes: Vec<(String, String)>,
    value: f64,
) -> Point {
    Point {
        name,
        description,
        unit,
        kind,
        attributes,
        value,
        start_unix_nano: 0,
    }
}

fn push_monitor_guests(
    points: &mut Vec<Point>,
    guests: Vec<monitor::MonitorGuest>,
    description: &'static str,
    budget: &mut SeriesBudget,
) {
    let mut values = std::collections::BTreeMap::<String, f64>::new();
    let mut order = Vec::<String>::new();
    for guest in guests {
        if !values.contains_key(&guest.id) {
            order.push(guest.id.clone());
        }
        values.insert(guest.id, guest.cpu_time_seconds);
    }
    for id in order {
        if !budget.allow(1) {
            continue;
        }
        let value = values.remove(&id).unwrap_or(0.0);
        points.push(monitor_point(
            monitor::MonitorGuest {
                id,
                cpu_time_seconds: value,
            },
            description,
        ));
    }
}

fn monitor_point(guest: monitor::MonitorGuest, description: &'static str) -> Point {
    Point {
        name: MONITOR_GUEST_CPU_TIME,
        description,
        unit: "s",
        kind: Kind::Counter,
        attributes: vec![("zvm.guest.id".to_string(), guest.id)],
        value: guest.cpu_time_seconds,
        start_unix_nano: 0,
    }
}

fn monitor_bytes(path: &Path) -> Result<Vec<u8>> {
    let metadata =
        fs::metadata(path).map_err(|_| Error::new(format!("cannot read {}", path.display())))?;
    if !metadata.is_file() {
        return Err(Error::new(format!(
            "monitor file must be a regular file: {}",
            path.display()
        )));
    }
    read_bytes(path, SYSINFO_CAP)
}

fn gauge(name: &'static str, description: &'static str, unit: &'static str, value: f64) -> Point {
    Point {
        name,
        description,
        unit,
        kind: Kind::Gauge,
        attributes: Vec::new(),
        value,
        start_unix_nano: 0,
    }
}

fn counter_dir(
    name: &'static str,
    description: &'static str,
    unit: &'static str,
    direction_key: &str,
    direction: &str,
    device: &str,
    device_key: &str,
    value: f64,
    start_unix_nano: u64,
) -> Point {
    let mut attributes = vec![
        (device_key.to_string(), clip(device)),
        (direction_key.to_string(), direction.to_string()),
    ];
    attributes.sort_by(|left, right| left.0.cmp(&right.0));
    Point {
        name,
        description,
        unit,
        kind: Kind::Counter,
        attributes,
        value,
        start_unix_nano,
    }
}

/// Rebases counters whose reset is not boot.
///
/// The first raw sample is the offset. Later samples export the increase since
/// that offset. A raw value below the previous raw sample starts a new interval
/// at 0, so the exported series does not decrease inside one start time.
/// `/proc/stat` CPU counters carry `btime` and are left absolute.
#[derive(Clone, Copy)]
struct SeenCounter {
    start: u64,
    offset: f64,
    previous: f64,
}

#[derive(Clone, Copy)]
struct DeltaPrev {
    start: u64,
    cumulative: f64,
    exported_at: u64,
}

#[derive(Default)]
pub struct UnknownStarts {
    seen: std::collections::BTreeMap<String, SeenCounter>,
    delta_prev: std::collections::BTreeMap<String, DeltaPrev>,
}

impl UnknownStarts {
    /// Rebase counters, then export either the cumulative value or the increase
    /// since the previous export.
    pub fn apply(&mut self, snapshot: &mut Snapshot, now_ns: u64, temporality: Temporality) {
        self.rebase(snapshot, now_ns);
        if temporality != Temporality::Delta {
            return;
        }
        for point in &mut snapshot.points {
            if point.kind != Kind::Counter {
                continue;
            }
            let key = series_key(point);
            let cumulative = point.value;
            let start = point.start_unix_nano;
            if let Some(prev) = self.delta_prev.get(&key).copied() {
                if prev.start == start && cumulative + 1e-9 >= prev.cumulative {
                    point.value = (cumulative - prev.cumulative).max(0.0);
                    point.start_unix_nano = prev.exported_at;
                } else {
                    point.value = 0.0;
                    point.start_unix_nano = now_ns;
                }
            } else {
                point.value = 0.0;
                point.start_unix_nano = now_ns;
            }
            self.delta_prev.insert(
                key,
                DeltaPrev {
                    start,
                    cumulative,
                    exported_at: now_ns,
                },
            );
        }
    }

    pub fn reset_delta(&mut self) {
        self.delta_prev.clear();
    }

    pub fn rebase(&mut self, snapshot: &mut Snapshot, now_ns: u64) {
        for point in &mut snapshot.points {
            if point.kind != Kind::Counter || point.start_unix_nano != 0 {
                continue;
            }
            let key = series_key(point);
            let raw = point.value;
            match self.seen.get(&key).copied() {
                Some(seen) if raw + 1e-9 >= seen.previous => {
                    point.start_unix_nano = seen.start;
                    point.value = raw - seen.offset;
                    self.seen.insert(
                        key,
                        SeenCounter {
                            previous: raw,
                            ..seen
                        },
                    );
                }
                _ => {
                    self.seen.insert(
                        key,
                        SeenCounter {
                            start: now_ns,
                            offset: raw,
                            previous: raw,
                        },
                    );
                    point.start_unix_nano = now_ns;
                    point.value = 0.0;
                }
            }
        }
    }
}

fn series_key(point: &Point) -> String {
    format!(
        "{}|{}",
        point.name,
        point
            .attributes
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn push_attr(attrs: &mut Vec<(String, String)>, key: &str, value: &str) {
    let value = clip(value);
    if !value.is_empty() {
        attrs.push((key.to_string(), value));
    }
}

fn clip(value: &str) -> String {
    value.trim().chars().take(128).collect()
}

fn read_text(path: &Path, cap: usize) -> Result<String> {
    let bytes = read_bytes(path, cap)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_bytes(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let file =
        fs::File::open(path).map_err(|_| Error::new(format!("cannot read {}", path.display())))?;
    let mut reader = std::io::Read::take(file, cap as u64 + 1);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes)
        .map_err(|_| Error::new(format!("cannot read {}", path.display())))?;
    if bytes.len() > cap {
        return Err(Error::new(format!(
            "{} exceeds {cap} bytes; refusing a truncated parse",
            path.display()
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypfs::HypfsGuest;
    use std::fs;

    #[test]
    fn one_snapshot_keeps_linux_and_monitor_seconds_apart() {
        let root = std::env::temp_dir().join(format!("zvm-agent-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("net")).unwrap();
        fs::write(
            proc_root.join("stat"),
            "cpu0 100 0 0 0 0 0 0 50 0 0\nbtime 1700000000\n",
        )
        .unwrap();
        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
        )
        .unwrap();
        fs::write(
            proc_root.join("diskstats"),
            "  94 0 dasda 1 0 2 0 1 0 2 0 0 0 0\n",
        )
        .unwrap();
        fs::write(
            proc_root.join("net/dev"),
            "  eth0: 10 0 0 0 0 0 0 0 4 0 0 0 0 0 0 0\n",
        )
        .unwrap();
        fs::write(
            root.join("sysinfo"),
            "LPAR Name: ZVMLPAR1\nVM00 Name: LINUX1\nVM00 Control Program: z/VM 7.3.0\n",
        )
        .unwrap();
        fs::write(root.join("monitor.txt"), "LINUX1 2000000\n").unwrap();
        let guest = HypfsGuest {
            id: "LINUX1".to_string(),
            cpu_time_seconds: 3.0,
            memory_usage_bytes: 1024.0,
            memory_limit_bytes: 2048.0,
        };
        fs::write(
            root.join("diag_2fc"),
            hypfs::encode_diag_2fc(&[guest]).unwrap(),
        )
        .unwrap();

        let snapshot = collect(&Paths {
            sysinfo: root.join("sysinfo"),
            proc_root,
            hypfs: root.join("diag_2fc"),
            monitor_file: Some(root.join("monitor.txt")),
            monitor_frames: None,
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: true,
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);

        let linux = point(&snapshot, LINUX_CPU_TIME, "steal");
        assert_eq!(linux.value, 0.5);
        assert_eq!(linux.start_unix_nano, 1_700_000_000_000_000_000);
        let disk = snapshot
            .points
            .iter()
            .find(|point| point.name == LINUX_DISK_IO)
            .unwrap();
        assert_eq!(disk.start_unix_nano, 0);
        let monitor = snapshot
            .points
            .iter()
            .find(|point| point.name == MONITOR_GUEST_CPU_TIME)
            .unwrap();
        assert_eq!(monitor.value, 2.0);
        let hypfs_cpu = snapshot
            .points
            .iter()
            .find(|point| point.name == HYPFS_GUEST_CPU_TIME)
            .unwrap();
        assert_eq!(hypfs_cpu.value, 3.0);
        assert!(snapshot
            .points
            .iter()
            .all(|point| point.name != "zvm.guest.cpu.time"));
        assert!(snapshot
            .resource
            .iter()
            .any(|(key, value)| key == "zvm.lpar.name" && value == "ZVMLPAR1"));
        assert!(snapshot
            .resource
            .iter()
            .any(|(key, value)| key == "zvm.exporter.guest" && value == "LINUX1"));
        assert!(!snapshot
            .resource
            .iter()
            .any(|(key, _)| key == "zvm.system.name"));
    }

    fn point<'a>(snapshot: &'a Snapshot, name: &str, state: &str) -> &'a Point {
        snapshot
            .points
            .iter()
            .find(|point| {
                point.name == name
                    && point
                        .attributes
                        .iter()
                        .any(|(key, value)| key == "cpu.state" && value == state)
            })
            .unwrap()
    }

    #[test]
    fn monitor_path_must_be_a_regular_file_and_must_fit() {
        let root = std::env::temp_dir().join(format!("zvm-agent-monitor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("net")).unwrap();
        fs::write(proc_root.join("stat"), "cpu0 1 0 0 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
        )
        .unwrap();
        fs::write(proc_root.join("diskstats"), "").unwrap();
        fs::write(proc_root.join("net/dev"), "").unwrap();
        let paths = Paths {
            sysinfo: root.join("missing-sysinfo"),
            proc_root: proc_root.clone(),
            hypfs: root.join("missing-hypfs"),
            monitor_file: Some(proc_root),
            monitor_frames: None,
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: true,
        };
        let error = collect(&paths).unwrap_err();
        assert!(error.to_string().contains("regular file"));

        let huge = root.join("huge.txt");
        fs::write(&huge, vec![b'A'; SYSINFO_CAP + 1]).unwrap();
        let error = collect(&Paths {
            monitor_file: Some(huge),
            ..paths
        })
        .unwrap_err();
        assert!(error.to_string().contains("exceeds"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn synthetic_frames_keep_a_guest_after_a_bad_record() {
        let root = std::env::temp_dir().join(format!("zvm-agent-frames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("net")).unwrap();
        fs::write(proc_root.join("stat"), "cpu0 1 0 0 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
        )
        .unwrap();
        fs::write(proc_root.join("diskstats"), "").unwrap();
        fs::write(proc_root.join("net/dev"), "").unwrap();
        let mut frames = b"garbage".to_vec();
        frames.extend(crate::monitor::encode_frame("LINUX1", 2_000_000).unwrap());
        frames.extend([0, 1, 2, 3]);
        frames.extend(crate::monitor::encode_frame("LINUX1", 4_000_000).unwrap());
        fs::write(root.join("frames.bin"), &frames).unwrap();
        let snapshot = collect(&Paths {
            sysinfo: root.join("missing-sysinfo"),
            proc_root,
            hypfs: root.join("missing-hypfs"),
            monitor_file: None,
            monitor_frames: Some(root.join("frames.bin")),
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: true,
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);
        let monitor = snapshot
            .points
            .iter()
            .find(|point| point.name == MONITOR_GUEST_CPU_TIME)
            .unwrap();
        assert_eq!(monitor.value, 4.0);
        assert_eq!(
            snapshot
                .points
                .iter()
                .filter(|point| point.name == MONITOR_GUEST_CPU_TIME)
                .count(),
            1
        );
        assert_eq!(
            monitor.attributes,
            vec![("zvm.guest.id".to_string(), "LINUX1".to_string())]
        );
    }

    #[test]
    fn light_mode_skips_runtime_processes() {
        let root = std::env::temp_dir().join(format!("zvm-agent-light-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("12")).unwrap();
        fs::create_dir_all(proc_root.join("net")).unwrap();
        fs::write(proc_root.join("stat"), "cpu0 100 0 0 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
        )
        .unwrap();
        fs::write(proc_root.join("diskstats"), "").unwrap();
        fs::write(proc_root.join("net/dev"), "").unwrap();
        fs::write(proc_root.join("12/comm"), "java\n").unwrap();
        fs::write(proc_root.join("12/cmdline"), "java\0-jar\0app.jar\0").unwrap();
        fs::write(
            proc_root.join("12/stat"),
            "12 (java) S 1 1 1 0 -1 0 0 0 0 0 10 0 0 0 20 0 1 0 0 0 0\n",
        )
        .unwrap();
        fs::write(
            proc_root.join("12/status"),
            "Name:\tjava\nVmRSS:\t4 kB\nThreads:\t1\n",
        )
        .unwrap();
        let mut paths = Paths {
            sysinfo: root.join("missing"),
            proc_root,
            hypfs: root.join("missing-hypfs"),
            monitor_file: None,
            monitor_frames: None,
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: false,
        };
        let light = collect(&paths).unwrap();
        assert!(light
            .points
            .iter()
            .any(|point| point.name == LINUX_CPU_TIME));
        assert!(light
            .points
            .iter()
            .all(|point| !point.name.starts_with("zvm.linux.runtime.")));
        paths.runtimes = true;
        let full = collect(&paths).unwrap();
        assert!(full
            .points
            .iter()
            .any(|point| point.name == RUNTIME_UP && point.value == 1.0));
        // Process 1 is not listed, so other processes may be hidden too.
        assert!(full
            .points
            .iter()
            .filter(|point| point.name.starts_with("zvm.linux.runtime."))
            .all(|point| point.name == RUNTIME_UP && point.value == 1.0));
        fs::create_dir_all(paths.proc_root.join("self")).unwrap();
        fs::write(paths.proc_root.join("self/mountinfo"), "").unwrap();
        for file in ["comm", "cmdline", "stat"] {
            fs::create_dir_all(paths.proc_root.join("1")).unwrap();
            fs::write(paths.proc_root.join("1").join(file), "init").unwrap();
        }
        let complete = collect(&paths).unwrap();
        assert_eq!(
            complete
                .points
                .iter()
                .filter(|point| point.name.starts_with("zvm.linux.runtime."))
                .count(),
            20
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_runtime_problem_is_logged_again_when_its_reason_changes() {
        let mut reported = None;
        let mut log = |problem: Option<&str>| new_problem(&mut reported, problem.map(Into::into));
        assert_eq!(log(None), None);
        assert_eq!(log(Some("hidden")).as_deref(), Some("hidden"));
        assert_eq!(log(Some("hidden")), None);
        assert_eq!(log(Some("no list")).as_deref(), Some("no list"));
        assert_eq!(log(None), None);
        assert_eq!(log(Some("no list")).as_deref(), Some("no list"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_process_list_keeps_the_guest_file_metrics() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("zvm-agent-nolist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("net")).unwrap();
        fs::write(proc_root.join("stat"), "cpu0 100 0 0 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
        )
        .unwrap();
        fs::write(proc_root.join("diskstats"), "").unwrap();
        fs::write(proc_root.join("net/dev"), "").unwrap();
        // Files can still be opened by name, but the directory cannot be listed.
        fs::set_permissions(&proc_root, fs::Permissions::from_mode(0o311)).unwrap();
        let root_user = fs::read_dir(&proc_root).is_ok();
        let snapshot = collect(&Paths {
            sysinfo: root.join("missing"),
            proc_root: proc_root.clone(),
            hypfs: root.join("missing-hypfs"),
            ..Paths::default()
        });
        fs::set_permissions(&proc_root, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&root);
        if root_user {
            return;
        }
        let points = snapshot.unwrap().points;
        assert!(points.iter().any(|point| point.name == LINUX_CPU_TIME));
        assert!(points
            .iter()
            .all(|point| !point.name.starts_with("zvm.linux.runtime.")));
    }

    #[test]
    fn unknown_counters_keep_a_stable_start_and_export_the_increase() {
        let mut starts = UnknownStarts::default();
        let mut first = sample_counter(5.0);
        starts.rebase(&mut first, 100);
        assert_eq!(first.points[0].value, 0.0);
        assert_eq!(first.points[0].start_unix_nano, 100);
        let mut second = sample_counter(8.0);
        starts.rebase(&mut second, 200);
        assert_eq!(second.points[0].value, 3.0);
        assert_eq!(second.points[0].start_unix_nano, 100);
        let mut reset = sample_counter(1.0);
        starts.rebase(&mut reset, 300);
        assert_eq!(reset.points[0].value, 0.0);
        assert_eq!(reset.points[0].start_unix_nano, 300);
    }

    #[test]
    fn a_dip_below_the_previous_sample_starts_a_new_interval() {
        let mut starts = UnknownStarts::default();
        for (raw, now, exported, start) in [
            (5.0, 100, 0.0, 100),
            (8.0, 200, 3.0, 100),
            (9.0, 250, 4.0, 100),
        ] {
            let mut sample = sample_counter(raw);
            starts.rebase(&mut sample, now);
            assert_eq!(sample.points[0].value, exported);
            assert_eq!(sample.points[0].start_unix_nano, start);
        }
        let mut dipped = sample_counter(6.0);
        starts.rebase(&mut dipped, 400);
        assert_eq!(dipped.points[0].value, 0.0);
        assert_eq!(dipped.points[0].start_unix_nano, 400);
    }

    fn sample_counter(value: f64) -> Snapshot {
        Snapshot {
            resource: Vec::new(),
            points: vec![Point {
                name: MONITOR_GUEST_CPU_TIME,
                description: "fixture",
                unit: "s",
                kind: Kind::Counter,
                attributes: vec![("zvm.guest.id".to_string(), "LINUX1".to_string())],
                value,
                start_unix_nano: 0,
            }],
            histograms: Vec::new(),
            dispatch_seconds: Vec::new(),
        }
    }

    #[test]
    fn delta_temporality_exports_the_increase_since_the_previous_sample() {
        let mut starts = UnknownStarts::default();
        let mut first = sample_counter(5.0);
        starts.apply(&mut first, 100, Temporality::Delta);
        assert_eq!(first.points[0].value, 0.0);
        assert_eq!(first.points[0].start_unix_nano, 100);
        let mut second = sample_counter(8.0);
        starts.apply(&mut second, 200, Temporality::Delta);
        assert_eq!(second.points[0].value, 3.0);
        assert_eq!(second.points[0].start_unix_nano, 100);
        let mut third = sample_counter(9.0);
        starts.apply(&mut third, 300, Temporality::Delta);
        assert_eq!(third.points[0].value, 1.0);
        assert_eq!(third.points[0].start_unix_nano, 200);
        let mut reset = sample_counter(1.0);
        starts.apply(&mut reset, 400, Temporality::Delta);
        assert_eq!(reset.points[0].value, 0.0);
        assert_eq!(reset.points[0].start_unix_nano, 400);

        starts.reset_delta();
        let mut after_reload = sample_counter(4.0);
        starts.apply(&mut after_reload, 500, Temporality::Delta);
        assert_eq!(after_reload.points[0].value, 0.0);
        assert_eq!(after_reload.points[0].start_unix_nano, 500);
        let mut next_after_reload = sample_counter(6.5);
        starts.apply(&mut next_after_reload, 600, Temporality::Delta);
        assert_eq!(next_after_reload.points[0].value, 2.5);
        assert_eq!(next_after_reload.points[0].start_unix_nano, 500);

        let mut boot_counter = Snapshot {
            resource: Vec::new(),
            points: vec![Point {
                name: LINUX_CPU_TIME,
                description: "cpu",
                unit: "s",
                kind: Kind::Counter,
                attributes: vec![("cpu.state".to_string(), "user".to_string())],
                value: 10.0,
                start_unix_nano: 1_700_000_000_000_000_000,
            }],
            histograms: Vec::new(),
            dispatch_seconds: Vec::new(),
        };
        starts.apply(&mut boot_counter, 700, Temporality::Delta);
        assert_eq!(boot_counter.points[0].value, 0.0);
        assert_eq!(boot_counter.points[0].start_unix_nano, 700);
    }

    #[test]
    fn disabled_domains_keep_later_records_and_count_the_ones_left_out() {
        let root = std::env::temp_dir().join(format!("zvm-agent-domains-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("net")).unwrap();
        fs::write(proc_root.join("stat"), "cpu0 1 0 0 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 1024 kB\nMemAvailable: 512 kB\n",
        )
        .unwrap();
        fs::write(proc_root.join("diskstats"), "").unwrap();
        fs::write(proc_root.join("net/dev"), "").unwrap();
        let mut frames = crate::monitor::encode_system(8, 250_000);
        frames.extend(crate::monitor::encode_processor(2, 500_000, 1_500));
        frames.extend(crate::monitor::encode_storage(1_000, 250, 6));
        frames.extend(crate::monitor::encode_scheduler(4, 7, 9));
        frames.extend(crate::monitor::encode_user("LINUX1", 3).unwrap());
        frames.extend(crate::monitor::encode_dasd(0x0190, 120, 4_096));
        frames.extend(crate::monitor::encode_frame("LINUX1", 2_000_000).unwrap());
        fs::write(root.join("frames.bin"), &frames).unwrap();
        let mut domains = monitor::DomainSet::parse("guest,storage").unwrap();
        let snapshot = collect(&Paths {
            sysinfo: root.join("missing"),
            proc_root: proc_root.clone(),
            hypfs: root.join("missing-hypfs"),
            monitor_file: None,
            monitor_frames: Some(root.join("frames.bin")),
            domains,
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: true,
        })
        .unwrap();
        assert!(snapshot
            .points
            .iter()
            .any(|point| point.name == MONITOR_GUEST_CPU_TIME && point.value == 2.0));
        assert!(snapshot
            .points
            .iter()
            .any(|point| point.name == MONITOR_PAGING_ALLOCATED && point.value == 1_000.0));
        assert_eq!(snapshot.dispatch_seconds.len(), 0);
        assert!(snapshot
            .points
            .iter()
            .all(|point| point.name != MONITOR_SYSTEM_CPU_COUNT
                && point.name != MONITOR_PROCESSOR_UTILIZATION
                && point.name != MONITOR_DASD_IO));
        let disabled = snapshot
            .points
            .iter()
            .find(|point| {
                point.name == MONITOR_DECODE
                    && point.attributes.iter().any(|(key, value)| {
                        key == "zvm.monitor.decode.state" && value == "disabled"
                    })
            })
            .unwrap();
        assert_eq!(disabled.value, 5.0);

        domains = monitor::DomainSet::parse("processor").unwrap();
        let snapshot = collect(&Paths {
            sysinfo: root.join("missing"),
            proc_root,
            hypfs: root.join("missing-hypfs"),
            monitor_file: None,
            monitor_frames: Some(root.join("frames.bin")),
            domains,
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: DEFAULT_MAX_SERIES,
            runtimes: true,
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(snapshot.dispatch_seconds.len(), 1);
        assert!((snapshot.dispatch_seconds[0] - (1_500.0 / 1_000_000.0)).abs() < 1e-12);
        assert!(snapshot
            .points
            .iter()
            .any(|point| point.name == MONITOR_PROCESSOR_UTILIZATION && point.value == 0.5));
        assert!(snapshot
            .points
            .iter()
            .all(|point| point.name != MONITOR_GUEST_CPU_TIME));
    }

    #[test]
    fn user_and_dasd_series_stop_at_the_cap() {
        let root = std::env::temp_dir().join(format!("zvm-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut raw = monitor::synthetic_capture(1);
        for index in 0..12_u16 {
            let id = format!("U{index:03}");
            raw.extend(monitor::encode_user(&id, u32::from(index)).unwrap());
            raw.extend(monitor::encode_dasd(0x0200 + index, 3, 4));
        }
        fs::write(root.join("frames.bin"), raw).unwrap();
        let proc_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/proc");
        let snapshot = collect(&Paths {
            sysinfo: root.join("missing"),
            proc_root,
            hypfs: root.join("missing-hypfs"),
            monitor_file: None,
            monitor_frames: Some(root.join("frames.bin")),
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: 4,
            runtimes: true,
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);
        let variable = snapshot
            .points
            .iter()
            .filter(|point| {
                matches!(
                    point.name,
                    MONITOR_GUEST_CPU_TIME
                        | MONITOR_USER_QUEUE
                        | MONITOR_DASD_IO
                        | MONITOR_DASD_THROUGHPUT
                        | MONITOR_PROCESSOR_UTILIZATION
                )
            })
            .count();
        assert!(variable <= 4, "kept {variable} variable series");
        assert!(snapshot
            .points
            .iter()
            .any(|point| point.name == MONITOR_SYSTEM_CPU_COUNT));
        let dropped = snapshot
            .points
            .iter()
            .find(|point| {
                point.name == MONITOR_DECODE
                    && point.attributes.iter().any(|(key, value)| {
                        key == "zvm.monitor.decode.state" && value == "cardinality"
                    })
            })
            .unwrap();
        assert!(dropped.value >= 1.0);
    }

    #[test]
    fn text_monitor_fixture_reports_cardinality_drops_without_binary_frames() {
        let root = std::env::temp_dir().join(format!("zvm-text-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("monitor.txt"), "LINUX1 1000000\nLINUX2 2000000\n").unwrap();
        let proc_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/proc");
        let snapshot = collect(&Paths {
            sysinfo: root.join("missing"),
            proc_root,
            hypfs: root.join("missing-hypfs"),
            monitor_file: Some(root.join("monitor.txt")),
            monitor_frames: None,
            domains: monitor::DomainSet::all(),
            host_name: String::new(),
            system_name: String::new(),
            guest_name: String::new(),
            arch: "s390x".to_string(),
            max_series: 1,
            runtimes: true,
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);
        let dropped = snapshot
            .points
            .iter()
            .find(|point| {
                point.name == MONITOR_DECODE
                    && point.attributes.iter().any(|(key, value)| {
                        key == "zvm.monitor.decode.state" && value == "cardinality"
                    })
            })
            .expect("missing cardinality decode point for text monitor fixture");
        assert_eq!(dropped.value, 1.0);
    }
}
