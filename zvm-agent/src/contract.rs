// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

/// Where a series is produced. The names stay distinct so a board can tell a
/// Linux `/proc` second from a hypervisor second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// This process, from files the guest already has.
    GuestFile,
    /// This process, from the monitor fixture. `/dev/monreader` is not opened.
    MonitorFixture,
    /// `zvm-otel-exporter`. This process does not emit the series.
    FeilongExporter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Series {
    pub name: &'static str,
    pub origin: Origin,
    pub unit: &'static str,
    pub note: &'static str,
}

pub const LINUX_CPU_TIME: &str = "zvm.linux.cpu.time";
pub const LINUX_MEMORY_LIMIT: &str = "zvm.linux.memory.limit";
pub const LINUX_MEMORY_USAGE: &str = "zvm.linux.memory.usage";
pub const LINUX_DISK_IO: &str = "zvm.linux.disk.io";
pub const LINUX_NETWORK_IO: &str = "zvm.linux.network.io";
pub const HYPFS_GUEST_CPU_TIME: &str = "zvm.linux.hypfs.guest.cpu.time";
pub const HYPFS_GUEST_MEMORY_USAGE: &str = "zvm.linux.hypfs.guest.memory.usage";
pub const HYPFS_GUEST_MEMORY_LIMIT: &str = "zvm.linux.hypfs.guest.memory.limit";
pub const LINUX_SYSTEM_INFO: &str = "zvm.linux.system.info";
pub const RUNTIME_UP: &str = "zvm.linux.runtime.up";
pub const RUNTIME_PROCESSES: &str = "zvm.linux.runtime.processes";
pub const RUNTIME_CPU_TIME: &str = "zvm.linux.runtime.cpu.time";
pub const RUNTIME_MEMORY: &str = "zvm.linux.runtime.memory.usage";
pub const RUNTIME_THREADS: &str = "zvm.linux.runtime.threads";
pub const AGENT_UP: &str = "zvm.agent.up";
pub const MONITOR_GUEST_CPU_TIME: &str = "zvm.monitor.guest.cpu.time";
pub const MONITOR_SYSTEM_CPU_COUNT: &str = "zvm.monitor.system.cpu.count";
pub const MONITOR_SYSTEM_CPU_UTILIZATION: &str = "zvm.monitor.system.cpu.utilization";
pub const MONITOR_PROCESSOR_UTILIZATION: &str = "zvm.monitor.processor.utilization";
pub const MONITOR_PAGING_ALLOCATED: &str = "zvm.monitor.paging.allocated";
pub const MONITOR_PAGING_USED: &str = "zvm.monitor.paging.used";
pub const MONITOR_PAGING_RATE: &str = "zvm.monitor.paging.rate";
pub const MONITOR_PAGING_UTILIZATION: &str = "zvm.monitor.paging.utilization";
pub const MONITOR_SCHEDULER_QUEUE: &str = "zvm.monitor.scheduler.queue.depth";
pub const MONITOR_USER_QUEUE: &str = "zvm.monitor.user.queue.depth";
pub const MONITOR_DASD_IO: &str = "zvm.monitor.dasd.io";
pub const MONITOR_DASD_THROUGHPUT: &str = "zvm.monitor.dasd.throughput";
pub const MONITOR_DISPATCH_LATENCY: &str = "zvm.monitor.dispatch.latency";
pub const MONITOR_DECODE: &str = "zvm.monitor.decode";
pub const AGENT_SCRAPE_DURATION: &str = "zvm.agent.scrape.duration";

pub fn contract() -> &'static [Series] {
    &[
        Series {
            name: LINUX_CPU_TIME,
            origin: Origin::GuestFile,
            unit: "s",
            note: "Linux /proc/stat, including steal. This is guest OS time, not z/VM virtual CPU time.",
        },
        Series {
            name: LINUX_MEMORY_LIMIT,
            origin: Origin::GuestFile,
            unit: "By",
            note: "MemTotal from /proc/meminfo.",
        },
        Series {
            name: LINUX_MEMORY_USAGE,
            origin: Origin::GuestFile,
            unit: "By",
            note: "MemTotal minus MemAvailable, from /proc/meminfo.",
        },
        Series {
            name: LINUX_DISK_IO,
            origin: Origin::GuestFile,
            unit: "By",
            note: "/proc/diskstats sectors, converted as 512-byte units.",
        },
        Series {
            name: LINUX_NETWORK_IO,
            origin: Origin::GuestFile,
            unit: "By",
            note: "/proc/net/dev byte counters. The loopback device is omitted.",
        },
        Series {
            name: HYPFS_GUEST_CPU_TIME,
            origin: Origin::GuestFile,
            unit: "s",
            note: "DIAG 2FC used_cpu from s390 hypfs diag_2fc, converted from microseconds. Guests this virtual machine is allowed to query.",
        },
        Series {
            name: HYPFS_GUEST_MEMORY_USAGE,
            origin: Origin::GuestFile,
            unit: "By",
            note: "DIAG 2FC mem_used_kb converted to bytes.",
        },
        Series {
            name: HYPFS_GUEST_MEMORY_LIMIT,
            origin: Origin::GuestFile,
            unit: "By",
            note: "DIAG 2FC mem_max_kb converted to bytes.",
        },
        Series {
            name: LINUX_SYSTEM_INFO,
            origin: Origin::GuestFile,
            unit: "1",
            note: "Always 1. Attributes are this guest's /proc/sysinfo identity.",
        },
        Series {
            name: RUNTIME_UP,
            origin: Origin::GuestFile,
            unit: "1",
            note: "1 when this guest has a Java, Tomcat, WebLogic, or HTTP server process. 0 only when every process was visible. The label runtime is one of those four names.",
        },
        Series {
            name: RUNTIME_PROCESSES,
            origin: Origin::GuestFile,
            unit: "{process}",
            note: "Process count for that runtime. Command lines are not labels.",
        },
        Series {
            name: RUNTIME_CPU_TIME,
            origin: Origin::GuestFile,
            unit: "s",
            note: "Current sum of CPU seconds for running processes of that runtime. A gauge, because it drops when a process exits.",
        },
        Series {
            name: RUNTIME_MEMORY,
            origin: Origin::GuestFile,
            unit: "By",
            note: "Sum of VmRSS. This is not JVM heap.",
        },
        Series {
            name: RUNTIME_THREADS,
            origin: Origin::GuestFile,
            unit: "{thread}",
            note: "Sum of Threads from /proc/pid/status.",
        },
        Series {
            name: AGENT_UP,
            origin: Origin::GuestFile,
            unit: "1",
            note: "1 when this process built a snapshot. No Feilong call.",
        },
        Series {
            name: MONITOR_GUEST_CPU_TIME,
            origin: Origin::MonitorFixture,
            unit: "s",
            note: "Cumulative virtual CPU from the monitor fixture or a synthetic frame. Not /dev/monreader.",
        },
        Series {
            name: MONITOR_SYSTEM_CPU_COUNT,
            origin: Origin::MonitorFixture,
            unit: "{cpu}",
            note: "Logical CPU count from a synthetic system-domain frame.",
        },
        Series {
            name: MONITOR_SYSTEM_CPU_UTILIZATION,
            origin: Origin::MonitorFixture,
            unit: "1",
            note: "System CPU utilization ratio from a synthetic system-domain frame.",
        },
        Series {
            name: MONITOR_PROCESSOR_UTILIZATION,
            origin: Origin::MonitorFixture,
            unit: "1",
            note: "Per-processor utilization ratio from a synthetic processor frame. Label zvm.processor.id.",
        },
        Series {
            name: MONITOR_PAGING_ALLOCATED,
            origin: Origin::MonitorFixture,
            unit: "{page}",
            note: "Paging pages allocated, from a synthetic storage frame.",
        },
        Series {
            name: MONITOR_PAGING_USED,
            origin: Origin::MonitorFixture,
            unit: "{page}",
            note: "Paging pages in use, from a synthetic storage frame.",
        },
        Series {
            name: MONITOR_PAGING_RATE,
            origin: Origin::MonitorFixture,
            unit: "{page}/s",
            note: "Paging rate in pages per second, from a synthetic storage frame.",
        },
        Series {
            name: MONITOR_PAGING_UTILIZATION,
            origin: Origin::MonitorFixture,
            unit: "1",
            note: "Paging pages in use divided by pages allocated. 0 when nothing is allocated.",
        },
        Series {
            name: MONITOR_SCHEDULER_QUEUE,
            origin: Origin::MonitorFixture,
            unit: "{guest}",
            note: "Scheduler list depth. Label zvm.scheduler.queue is dispatch, eligible, or dormant.",
        },
        Series {
            name: MONITOR_USER_QUEUE,
            origin: Origin::MonitorFixture,
            unit: "{thread}",
            note: "Per-userid scheduler queue depth from a synthetic user frame.",
        },
        Series {
            name: MONITOR_DASD_IO,
            origin: Origin::MonitorFixture,
            unit: "{io}/s",
            note: "DASD I/O rate from a synthetic DASD frame. Label zvm.device.id is four hex digits.",
        },
        Series {
            name: MONITOR_DASD_THROUGHPUT,
            origin: Origin::MonitorFixture,
            unit: "By/s",
            note: "DASD byte rate from a synthetic DASD frame.",
        },
        Series {
            name: MONITOR_DISPATCH_LATENCY,
            origin: Origin::MonitorFixture,
            unit: "s",
            note: "Explicit-bucket histogram of CP dispatch latency from synthetic processor frames.",
        },
        Series {
            name: MONITOR_DECODE,
            origin: Origin::MonitorFixture,
            unit: "{record}",
            note: "Frames the synthetic decoder skipped, truncated, did not recognize, left disabled, or dropped for the series cap.",
        },
        Series {
            name: AGENT_SCRAPE_DURATION,
            origin: Origin::GuestFile,
            unit: "s",
            note: "Explicit-bucket histogram of time spent building one snapshot.",
        },
        Series {
            name: "zvm.guest.cpu.time",
            origin: Origin::FeilongExporter,
            unit: "s",
            note: "Feilong guest CPU time. Left in zvm-otel-exporter until a live comparison.",
        },
        Series {
            name: "zvm.paging.allocated",
            origin: Origin::FeilongExporter,
            unit: "{page}",
            note: "vmcp QUERY ALLOC PAGE in zvm-otel-exporter. Monitor paging is later.",
        },
        Series {
            name: "zvm.system.cpu.utilization",
            origin: Origin::FeilongExporter,
            unit: "1",
            note: "INDICATE LOAD AVGPROC, a ratio, not a counter of seconds.",
        },
    ]
}

pub fn schema_json() -> String {
    let mut out = String::from("{\"metrics\":[");
    for (index, series) in contract().iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let origin = match series.origin {
            Origin::GuestFile => "guest-file",
            Origin::MonitorFixture => "monitor-fixture",
            Origin::FeilongExporter => "feilong-exporter",
        };
        out.push_str(&format!(
            "{{\"name\":{},\"origin\":\"{origin}\",\"unit\":{},\"description\":{}}}",
            json_string(series.name),
            json_string(series.unit),
            json_string(series.note),
        ));
    }
    out.push_str("]}");
    out
}

fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

pub fn emits(name: &str) -> bool {
    contract()
        .iter()
        .any(|series| series.name == name && series.origin != Origin::FeilongExporter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_seconds_and_hypervisor_seconds_have_different_names() {
        let names: Vec<_> = contract().iter().map(|series| series.name).collect();
        assert!(names.contains(&LINUX_CPU_TIME));
        assert!(names.contains(&HYPFS_GUEST_CPU_TIME));
        assert!(names.contains(&MONITOR_GUEST_CPU_TIME));
        assert!(names.contains(&"zvm.guest.cpu.time"));
        assert_eq!(
            contract()
                .iter()
                .find(|series| series.name == "zvm.guest.cpu.time")
                .unwrap()
                .origin,
            Origin::FeilongExporter
        );
        assert!(!emits("zvm.guest.cpu.time"));
        assert!(emits(LINUX_CPU_TIME));
        assert!(emits(MONITOR_SYSTEM_CPU_COUNT));
        assert!(emits(MONITOR_DISPATCH_LATENCY));
        assert!(emits(MONITOR_DECODE));
        assert!(emits(AGENT_SCRAPE_DURATION));
        assert!(!emits("zvm.paging.allocated"));
        assert!(emits(MONITOR_PAGING_ALLOCATED));
    }
}
