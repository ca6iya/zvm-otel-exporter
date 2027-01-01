// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Process totals for Java, Tomcat, WebLogic, and an HTTP server.
//!
//! Classification uses the process name and the command line. The command line
//! is not exported: it can contain passwords and file paths. Heap, sessions,
//! and request rates are not here. Those come from the application, not from
//! `/proc`.

use std::fs;
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::error::{Error, Result};
use crate::procfs::USER_HZ;

/// Enough of a command line to hold the program name, which is all that is
/// read for a process that is not a JVM.
const PROGRAM_CAP: u64 = 4096;

const RUNTIMES: [&str; 4] = ["java", "tomcat", "weblogic", "http"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Runtime {
    Java,
    Tomcat,
    Weblogic,
    Http,
}

impl Runtime {
    fn index(self) -> usize {
        match self {
            Runtime::Java => 0,
            Runtime::Tomcat => 1,
            Runtime::Weblogic => 2,
            Runtime::Http => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeTotals {
    pub runtime: &'static str,
    pub processes: u64,
    pub cpu_seconds: f64,
    pub memory_bytes: f64,
    pub threads: u64,
}

#[derive(Clone, Copy, Default)]
struct Acc {
    processes: u64,
    cpu_ticks: u64,
    rss_bytes: u64,
    threads: u64,
}

/// The totals of one pass over the process list.
#[derive(Clone, Debug, PartialEq)]
pub struct Scan {
    pub totals: Vec<RuntimeTotals>,
    /// False when a process was hidden or unreadable. The totals are then a
    /// lower bound, and a count of zero does not mean that nothing is running.
    pub complete: bool,
}

struct Process {
    runtime: Runtime,
    cpu_ticks: u64,
    rss_bytes: u64,
    threads: u64,
}

pub fn scan(proc_root: &Path) -> Result<Scan> {
    let mut acc = [Acc::default(); 4];
    let mut complete = true;
    // Process 1 always exists. When it is missing from the list, so are the
    // other processes this user may not see.
    let mut init_listed = false;
    let entries = fs::read_dir(proc_root)
        .map_err(|_| Error::new(format!("cannot list processes in {}", proc_root.display())))?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if gone(&err) => continue,
            Err(_) => {
                return Err(Error::new(format!(
                    "cannot list processes in {}",
                    proc_root.display()
                )))
            }
        };
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        init_listed |= pid == 1;
        match read_process(&entry.path()) {
            Ok(Some(process)) => {
                let slot = &mut acc[process.runtime.index()];
                slot.processes += 1;
                slot.cpu_ticks += process.cpu_ticks;
                slot.rss_bytes += process.rss_bytes;
                slot.threads += process.threads;
            }
            Ok(None) => {}
            Err(err) if gone(&err) => {}
            Err(_) => complete = false,
        }
    }
    let totals = RUNTIMES
        .iter()
        .enumerate()
        .map(|(index, runtime)| RuntimeTotals {
            runtime,
            processes: acc[index].processes,
            cpu_seconds: (acc[index].cpu_ticks as f64) / USER_HZ,
            memory_bytes: acc[index].rss_bytes as f64,
            threads: acc[index].threads,
        })
        .collect();
    Ok(Scan {
        totals,
        complete: complete && init_listed && nothing_hidden(proc_root),
    })
}

/// True when the process list cannot be missing another user's processes.
///
/// A listed process 1 is not enough when `/proc` hides processes: it can belong
/// to this user. It is proof when it belongs to another user, because the same
/// access shows every process. CAP_SYS_PTRACE also shows every process, and so
/// does the group that the mount exempts.
fn nothing_hidden(proc_root: &Path) -> bool {
    const CAP_SYS_PTRACE: u64 = 1 << 19;
    let hiding = hiding_mount_options(proc_root);
    if matches!(hiding, Ok(None)) {
        return true;
    }
    let Ok(own) = read_lossy(&proc_root.join("self/status")) else {
        return false;
    };
    let capabilities = status_field(&own, "CapEff:", 0)
        .and_then(|value| u64::from_str_radix(value, 16).ok())
        .unwrap_or(0);
    if capabilities & CAP_SYS_PTRACE != 0 {
        return true;
    }
    if let Ok(Some(options)) = hiding {
        if in_exempt_group(&options, &own) && gids_are_global(proc_root) {
            return true;
        }
    }
    let Ok(init) = read_lossy(&proc_root.join("1/status")) else {
        return false;
    };
    // The second number is the effective user.
    match (
        status_field(&own, "Uid:", 1),
        status_field(&init, "Uid:", 1),
    ) {
        (Some(own), Some(init)) => own != init,
        _ => false,
    }
}

/// The options of the `proc_root` mount when its `hidepid` removes processes
/// from the list. With `hidepid=1` they stay listed and their files are refused.
fn hiding_mount_options(proc_root: &Path) -> io::Result<Option<String>> {
    let device = device_number(fs::metadata(proc_root)?.dev());
    let mounts = read_lossy(&proc_root.join("self/mountinfo"))?;
    Ok(mounts.lines().find_map(|line| {
        let (mount, filesystem) = line.split_once(" - ")?;
        if mount.split_whitespace().nth(2) != Some(device.as_str()) {
            return None;
        }
        let mut filesystem = filesystem.split_whitespace();
        if filesystem.next() != Some("proc") {
            return None;
        }
        let options = filesystem.nth(1)?;
        let hidepid = mount_option(options, "hidepid=")?;
        (!matches!(hidepid, "0" | "off" | "1" | "noaccess")).then(|| options.to_string())
    }))
}

fn mount_option<'a>(options: &'a str, key: &str) -> Option<&'a str> {
    options
        .split(',')
        .find_map(|option| option.strip_prefix(key))
}

/// True when this process is in the group that sees every process.
/// `hidepid=4` ignores that group. The kernel leaves `gid=` out when the group is 0.
fn in_exempt_group(options: &str, own_status: &str) -> bool {
    if !matches!(
        mount_option(options, "hidepid="),
        Some("2") | Some("invisible")
    ) {
        return false;
    }
    let exempt = mount_option(options, "gid=").unwrap_or("0");
    // The fourth number is the group used for file access.
    status_field(own_status, "Gid:", 3) == Some(exempt)
        || own_status
            .lines()
            .find_map(|line| line.strip_prefix("Groups:"))
            .is_some_and(|groups| groups.split_whitespace().any(|group| group == exempt))
}

/// The mount option holds a global group number, and the process status holds
/// one of this user namespace. They compare only when no mapping is in use.
fn gids_are_global(proc_root: &Path) -> bool {
    match read_lossy(&proc_root.join("self/gid_map")) {
        Ok(map) => map.split_whitespace().eq(["0", "0", "4294967295"]),
        Err(err) => gone(&err),
    }
}

/// A device number the way `mountinfo` writes it.
fn device_number(dev: u64) -> String {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    format!("{major}:{minor}")
}

/// True when the process exited between the listing and the read.
fn gone(err: &io::Error) -> bool {
    const ESRCH: i32 = 3;
    err.kind() == ErrorKind::NotFound || err.raw_os_error() == Some(ESRCH)
}

/// One running process of a known runtime, or None for any other process.
fn read_process(dir: &Path) -> io::Result<Option<Process>> {
    let comm = read_lossy(&dir.join("comm"))?;
    let cmdline = read_cmdline(dir, &comm)?;
    let Some(runtime) = classify(&comm, &cmdline) else {
        return Ok(None);
    };
    let Some((cpu_ticks, stat_threads)) = parse_stat(&read_lossy(&dir.join("stat"))?)? else {
        return Ok(None);
    };
    let status = read_lossy(&dir.join("status"))?;
    // Without VmRSS the process has already given up its memory and is exiting.
    let Some(rss_bytes) = status_number(&status, "VmRSS:").map(|kb| kb.saturating_mul(1024)) else {
        return Ok(None);
    };
    Ok(Some(Process {
        runtime,
        cpu_ticks,
        rss_bytes,
        threads: status_number(&status, "Threads:").unwrap_or(stat_threads),
    }))
}

fn read_lossy(path: &Path) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&fs::read(path)?).into_owned())
}

/// The program itself has to be `java`. A shell or `sudo` that only names a JVM
/// in its arguments would count the same runtime twice.
fn is_jvm(comm: &str, cmdline: &str) -> bool {
    let program = cmdline.split('\0').next().unwrap_or("");
    comm.trim() == "java" || program.rsplit('/').next() == Some("java")
}

fn classify(comm: &str, cmdline: &str) -> Option<Runtime> {
    if is_jvm(comm, cmdline) {
        let lower = cmdline.to_ascii_lowercase();
        if lower.contains("weblogic.server") {
            return Some(Runtime::Weblogic);
        }
        if lower.contains("org.apache.catalina.startup.bootstrap")
            || lower.contains("catalina.home")
            || lower.contains("catalina.base")
        {
            return Some(Runtime::Tomcat);
        }
        return Some(Runtime::Java);
    }
    if matches!(comm.trim(), "httpd" | "nginx" | "apache2") {
        return Some(Runtime::Http);
    }
    None
}

/// The whole command line of a JVM, because the main class can follow a long
/// class path. The kernel limits its size. Other processes need only the
/// program name.
fn read_cmdline(dir: &Path, comm: &str) -> io::Result<String> {
    let mut file = fs::File::open(dir.join("cmdline"))?;
    let mut bytes = Vec::new();
    file.by_ref().take(PROGRAM_CAP).read_to_end(&mut bytes)?;
    if is_jvm(comm, &String::from_utf8_lossy(&bytes)) {
        file.read_to_end(&mut bytes)?;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// CPU ticks and threads, or None for a dead process that its parent has not
/// collected yet.
fn parse_stat(text: &str) -> io::Result<Option<(u64, u64)>> {
    let fields: Vec<&str> = match text.rfind(')') {
        Some(end) => text[end + 1..].split_whitespace().collect(),
        None => Vec::new(),
    };
    if matches!(fields.first(), Some(&"Z") | Some(&"X")) {
        return Ok(None);
    }
    let number = |index: usize| {
        fields
            .get(index)
            .and_then(|value| value.parse::<u64>().ok())
    };
    match (number(11), number(12)) {
        (Some(utime), Some(stime)) => {
            Ok(Some((utime.saturating_add(stime), number(17).unwrap_or(0))))
        }
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

fn status_number(status: &str, key: &str) -> Option<u64> {
    status_field(status, key, 0)?.parse().ok()
}

fn status_field<'a>(status: &'a str, key: &str, index: usize) -> Option<&'a str> {
    let rest = status.lines().find_map(|line| line.strip_prefix(key))?;
    rest.split_whitespace().nth(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_the_four_runtimes_and_drops_the_command_line() {
        let root = std::env::temp_dir().join(format!("zvm-agent-runtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write_proc(
            &root,
            10,
            "java",
            "java -Dpassword=secret org.apache.catalina.startup.Bootstrap",
            200,
            16,
        );
        write_proc(
            &root,
            11,
            "java",
            "java -Dweblogic.password=secret weblogic.Server",
            100,
            8,
        );
        write_proc(&root, 12, "java", "java -jar /opt/app.jar", 50, 2);
        write_proc(&root, 13, "nginx", "nginx: master process", 10, 1);
        write_proc(&root, 1, "systemd", "/sbin/init", 1, 1);
        write_self(&root, "rw", "");
        write_proc(&root, 14, "bash", "bash", 1, 1);
        write_proc(&root, 15, "bash", "bash check.sh weblogic.Server", 90, 32);
        let scan = scan(&root).unwrap();
        let totals = &scan.totals;
        let _ = fs::remove_dir_all(&root);
        assert!(super::scan(&root.join("missing")).is_err());
        assert!(scan.complete);
        let tomcat = totals.iter().find(|row| row.runtime == "tomcat").unwrap();
        assert_eq!(tomcat.processes, 1);
        assert_eq!(tomcat.cpu_seconds, 2.0);
        assert_eq!(tomcat.memory_bytes, 16.0 * 1024.0);
        assert_eq!(tomcat.threads, 3);
        assert_eq!(
            totals
                .iter()
                .find(|row| row.runtime == "weblogic")
                .unwrap()
                .processes,
            1
        );
        assert_eq!(
            totals
                .iter()
                .find(|row| row.runtime == "java")
                .unwrap()
                .processes,
            1
        );
        assert_eq!(
            totals
                .iter()
                .find(|row| row.runtime == "http")
                .unwrap()
                .processes,
            1
        );
        let rendered = format!("{totals:?}");
        assert!(!rendered.contains("secret"));
    }

    fn processes(totals: &[RuntimeTotals], runtime: &str) -> u64 {
        totals
            .iter()
            .find(|row| row.runtime == runtime)
            .unwrap()
            .processes
    }

    #[test]
    fn a_long_class_path_does_not_hide_the_main_class() {
        let root = std::env::temp_dir().join(format!("zvm-agent-longcp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let class_path = "/opt/oracle/lib/example.jar:".repeat(20_000);
        let cmdline = format!("java -cp {class_path} weblogic.Server");
        write_proc(&root, 20, "java", &cmdline, 1, 1);
        let scan = scan(&root).unwrap();
        let totals = &scan.totals;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(processes(totals, "weblogic"), 1);
        assert_eq!(processes(totals, "java"), 0);
    }

    #[test]
    fn a_wrapper_or_a_dead_process_is_not_a_running_jvm() {
        let root = std::env::temp_dir().join(format!("zvm-agent-wrapper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let command = "/usr/lib/jvm/bin/java -jar /opt/app.jar";
        write_proc(&root, 30, "sudo", &format!("sudo -u app {command}"), 1, 1);
        write_proc(&root, 31, "launcher", command, 1, 1);
        write_proc(&root, 32, "nginx", "", 1, 1);
        fs::write(
            root.join("32/stat"),
            "32 (nginx) Z 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 0 0 0\n",
        )
        .unwrap();
        let scan = scan(&root).unwrap();
        let totals = &scan.totals;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(processes(totals, "java"), 1);
        assert_eq!(processes(totals, "http"), 0);
    }

    #[test]
    fn a_process_that_exits_during_the_scan_is_not_counted() {
        let root = std::env::temp_dir().join(format!("zvm-agent-exit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write_proc(&root, 1, "systemd", "/sbin/init", 1, 1);
        write_self(&root, "rw", "");
        write_proc(&root, 40, "nginx", "nginx: master process", 1, 8);
        write_proc(&root, 41, "nginx", "nginx: worker process", 1, 8);
        fs::remove_file(root.join("41/status")).unwrap();
        write_proc(&root, 42, "nginx", "nginx: worker process", 1, 8);
        fs::write(root.join("42/status"), "Name:\tnginx\nThreads:\t1\n").unwrap();
        let scan = scan(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(processes(&scan.totals, "http"), 1);
        assert!(scan.complete);
    }

    #[test]
    fn a_hidden_or_unreadable_process_makes_the_scan_incomplete() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("zvm-agent-hidden-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write_self(&root, "rw", "");
        // Process 1 is not listed, so other processes are missing too.
        write_proc(&root, 50, "nginx", "nginx: master process", 1, 8);
        assert!(!scan(&root).unwrap().complete);
        // hidepid=1: the process is listed and its files are refused.
        write_proc(&root, 1, "systemd", "/sbin/init", 1, 1);
        assert!(scan(&root).unwrap().complete);
        write_proc(&root, 51, "java", "java -jar /opt/app.jar", 1, 8);
        let comm = root.join("51/comm");
        fs::set_permissions(&comm, fs::Permissions::from_mode(0o000)).unwrap();
        let refused = fs::read(&comm).is_err();
        let refused_scan = scan(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        // Root can read it anyway.
        assert_eq!(refused_scan.complete, !refused);
        assert_eq!(processes(&refused_scan.totals, "http"), 1);
    }

    #[test]
    fn a_listed_process_1_does_not_prove_that_nothing_is_hidden() {
        let root = std::env::temp_dir().join(format!("zvm-agent-hidepid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write_proc(&root, 1, "agent", "zvm-agent", 1, 1);
        let complete = |options: &str, own: &str, init: &str| {
            write_self(&root, options, own);
            fs::write(root.join("1/status"), init).unwrap();
            scan(&root).unwrap().complete
        };
        let user = "Uid:\t1000\t1000\t1000\t1000\nCapEff:\t0000000000000000\n";
        let root_user = "Uid:\t0\t0\t0\t0\nCapEff:\t00000000a80425fb\n";
        let ptrace = "Uid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n";
        for hidden in [
            "rw,hidepid=2",
            "rw,gid=27,hidepid=invisible",
            "rw,hidepid=ptraceable",
        ] {
            // Process 1 is listed only because it is this user's own.
            assert!(!complete(hidden, user, user), "{hidden}");
            assert!(!complete(hidden, root_user, root_user), "{hidden}");
            assert!(!complete(hidden, "", ""), "{hidden}");
            // Another user's process 1 is listed, or the capability is there.
            assert!(complete(hidden, user, root_user), "{hidden}");
            assert!(complete(hidden, ptrace, root_user), "{hidden}");
        }
        for open in [
            "rw",
            "rw,hidepid=off",
            "rw,hidepid=1",
            "rw,hidepid=noaccess",
        ] {
            assert!(complete(open, user, user), "{open}");
        }
        // The exempt group sees every process, by file group or by membership.
        let by_group = "Uid:\t1000\t1000\t1000\t1000\nGid:\t5\t5\t5\t27\nGroups:\t5 \n";
        let member = "Uid:\t1000\t1000\t1000\t1000\nGid:\t5\t5\t5\t5\nGroups:\t5 27 \n";
        let outsider = "Uid:\t1000\t1000\t1000\t1000\nGid:\t27\t27\t27\t5\nGroups:\t5 127 \n";
        let root_group = "Uid:\t1000\t1000\t1000\t1000\nGid:\t0\t0\t0\t0\nGroups:\t\n";
        for own in [by_group, member] {
            assert!(complete("rw,gid=27,hidepid=invisible", own, user), "{own}");
            assert!(complete("rw,gid=27,hidepid=2", own, user), "{own}");
            assert!(!complete("rw,gid=27,hidepid=ptraceable", own, user));
            assert!(!complete("rw,hidepid=2", own, user), "{own}");
        }
        assert!(!complete("rw,gid=27,hidepid=2", outsider, user));
        assert!(!complete("rw,gid=27,hidepid=2", root_group, user));
        assert!(complete("rw,hidepid=2", root_group, user));
        // A mapped group number is not the one in the mount options.
        let gid_map = root.join("self/gid_map");
        fs::write(&gid_map, "         0     100000      65536\n").unwrap();
        assert!(!complete("rw,gid=27,hidepid=2", member, user));
        fs::write(&gid_map, "         0          0 4294967295\n").unwrap();
        assert!(complete("rw,gid=27,hidepid=2", member, user));
        // The options of another /proc mount do not count.
        let other = "30 1 0:0 / /srv/proc rw - proc proc rw,hidepid=2\n";
        fs::write(root.join("self/mountinfo"), other).unwrap();
        assert!(scan(&root).unwrap().complete);
        fs::remove_file(root.join("self/mountinfo")).unwrap();
        fs::write(root.join("self/status"), user).unwrap();
        fs::write(root.join("1/status"), user).unwrap();
        let unknown = scan(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(!unknown.complete);
    }

    /// The agent's own entry, with `root` as a `/proc` mounted with `options`.
    fn write_self(root: &Path, options: &str, status: &str) {
        fs::create_dir_all(root.join("self")).unwrap();
        let device = device_number(fs::metadata(root).unwrap().dev());
        fs::write(
            root.join("self/mountinfo"),
            format!("25 30 {device} / /proc rw,nosuid shared:13 - proc proc {options}\n"),
        )
        .unwrap();
        fs::write(root.join("self/status"), status).unwrap();
    }

    fn write_proc(root: &Path, pid: u32, comm: &str, cmdline: &str, cpu_ticks: u64, rss_kb: u64) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        let mut raw = cmdline.replace(' ', "\0");
        raw.push('\0');
        fs::write(dir.join("cmdline"), raw).unwrap();
        let stat =
            format!("{pid} ({comm}) S 1 1 1 0 -1 0 0 0 0 0 {cpu_ticks} 0 0 0 20 0 3 0 0 0 0\n");
        fs::write(dir.join("stat"), stat).unwrap();
        fs::write(
            dir.join("status"),
            format!("Name:\t{comm}\nVmRSS:\t{rss_kb} kB\nThreads:\t3\n"),
        )
        .unwrap();
    }
}
