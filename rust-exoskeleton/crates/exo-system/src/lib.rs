//! Cross-platform system telemetry (RAM, CPU, disks, processes, TCP listening ports),
//! OS-wide kernel exclusive file-handle lock (`share_mode(0)` on Windows, `flock` on Unix),
//! and RAM Admission Governor.

pub mod files;
pub mod jobs;
pub mod web;

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::net::{Ipv4Addr, Ipv6Addr};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use exo_core::{ExoError, Result};
use serde::Serialize;
use sysinfo::{
    Disks, MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskMetric {
    pub name: String,
    pub mount_point: String,
    pub free_gb: f64,
    pub total_gb: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessMetric {
    pub name: String,
    pub pid: u32,
    pub ram_mb: f64,
    /// Seconds since 1970. With the number it names one process for ever: numbers are reused.
    pub started_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RamAdmissionMode {
    /// Full admission (default): never blocks or degrades local execution while keeping telemetry & optimizations active.
    AdmitFull,
    /// Opt-in lightweight degradation (only active when `TOTALCONTROLLER_RAM_GUARD=1` and free RAM < `min_free_mb`).
    DegradeLightweight,
    /// Opt-in critical OOM guard (only active when `TOTALCONTROLLER_RAM_GUARD=1` and free RAM < 380 MB).
    BlockCriticalOom,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RamAdmissionStatus {
    pub total_ram_mb: u64,
    pub free_ram_mb: u64,
    pub ram_pressure: &'static str,
    pub mode: RamAdmissionMode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemHealth {
    pub computer: String,
    pub total_ram_mb: u64,
    pub free_ram_mb: u64,
    pub used_ram_pct: f64,
    pub ram_pressure: &'static str,
    pub heavy_lock_free: bool,
    pub cpu_count: usize,
    pub disks: Vec<DiskMetric>,
    pub top_memory_processes: Vec<ProcessMetric>,
    pub observe_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListeningPort {
    pub protocol: String,
    pub address: String,
    pub port: u16,
    pub pid: u32,
    pub process: Option<String>,
}

/// Kernel-enforced exclusive lock (`FILE_SHARE_NONE` / `share_mode(0)` on Windows;
/// `flock(LOCK_EX | LOCK_NB)` on Unix/Linux). Guarantees at most ONE heavy verification or
/// compilation task runs at any instant and releases automatically if the process exits/crashes.
pub struct HeavyTaskLock {
    _file: File,
    pub scope: String,
    pub wait_ms: u64,
}

impl HeavyTaskLock {
    fn default_lock_path() -> PathBuf {
        let dir = exo_core::config::ControlPaths::from_env().memory_dir;
        if fs::create_dir_all(&dir).is_ok() {
            dir.join(".tca-heavy.lock")
        } else {
            std::env::temp_dir().join("tca-heavy.lock")
        }
    }

    #[cfg(windows)]
    fn try_open_exclusive(lock_path: &Path) -> std::io::Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(lock_path)
    }

    #[cfg(unix)]
    fn try_open_exclusive(lock_path: &Path) -> std::io::Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(file)
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    pub fn acquire_at(lock_path: &Path, timeout_ms: u64) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let started = Instant::now();
        loop {
            match Self::try_open_exclusive(lock_path) {
                Ok(file) => {
                    return Ok(Self {
                        _file: file,
                        scope: lock_path.to_string_lossy().to_string(),
                        wait_ms: started.elapsed().as_millis() as u64,
                    });
                }
                Err(err) => {
                    if started.elapsed().as_millis() as u64 >= timeout_ms {
                        return Err(ExoError::ResourceExhausted(format!(
                            "Timed out after {timeout_ms} ms waiting for exclusive HeavyTaskLock ({}): {err}",
                            lock_path.display()
                        )));
                    }
                    exo_core::task::check()?;
                    thread::sleep(Duration::from_millis(40));
                }
            }
        }
    }

    pub fn acquire(timeout_ms: u64) -> Result<Self> {
        let path = Self::default_lock_path();
        Self::acquire_at(&path, timeout_ms)
    }

    pub fn is_currently_free() -> bool {
        let path = Self::default_lock_path();
        Self::acquire_at(&path, 0).is_ok()
    }
}

pub fn crate_ready() -> String {
    format!("{}:exo-system:ready", exo_core::ENGINE_NAME)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn classify_pressure(free_ram_mb: u64) -> &'static str {
    if free_ram_mb < 900 {
        "HIGH"
    } else if free_ram_mb < 1600 {
        "ELEVATED"
    } else {
        "NORMAL"
    }
}

fn strict_ram_guard_enabled() -> bool {
    std::env::var("TOTALCONTROLLER_RAM_GUARD")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
}

/// Ultra-fast (< 1 ms) memory-only telemetry check without enumerating all processes.
/// Always admits full execution (`RamAdmissionMode::AdmitFull`) so local power is never artificially
/// throttled; strict RAM gating is strictly opt-in via `TOTALCONTROLLER_RAM_GUARD=1`.
pub fn check_ram_admission(min_full_free_mb: u64) -> RamAdmissionStatus {
    let mut sys = System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()),
    );
    sys.refresh_memory();
    let total_ram_mb = sys.total_memory() / (1024 * 1024);
    let free_ram_mb = sys.available_memory() / (1024 * 1024);
    let ram_pressure = classify_pressure(free_ram_mb);
    let mode = if !strict_ram_guard_enabled() {
        RamAdmissionMode::AdmitFull
    } else if free_ram_mb < 380 {
        RamAdmissionMode::BlockCriticalOom
    } else if free_ram_mb < min_full_free_mb {
        RamAdmissionMode::DegradeLightweight
    } else {
        RamAdmissionMode::AdmitFull
    };
    RamAdmissionStatus {
        total_ram_mb,
        free_ram_mb,
        ram_pressure,
        mode,
    }
}

/// Fast health mode (`include_top_processes = false` runs in ~2 ms for `tca_orient`;
/// `include_top_processes = true` includes top 8 RAM consumers for `tca_sys_and_memory`).
pub fn get_system_health_with_mode(include_top_processes: bool) -> SystemHealth {
    let started = Instant::now();
    let refresh = if include_top_processes {
        RefreshKind::nothing()
            .with_memory(MemoryRefreshKind::everything())
            .with_processes(ProcessRefreshKind::nothing().with_memory())
    } else {
        RefreshKind::nothing().with_memory(MemoryRefreshKind::everything())
    };
    let mut sys = System::new_with_specifics(refresh);
    sys.refresh_memory();
    if include_top_processes {
        sys.refresh_processes(ProcessesToUpdate::All, true);
    }

    let total_ram_mb = sys.total_memory() / (1024 * 1024);
    let free_ram_mb = sys.available_memory() / (1024 * 1024);
    let used_ram_pct = if total_ram_mb > 0 {
        round1(((total_ram_mb.saturating_sub(free_ram_mb)) as f64 / total_ram_mb as f64) * 100.0)
    } else {
        0.0
    };
    let ram_pressure = classify_pressure(free_ram_mb);

    let mut procs: Vec<ProcessMetric> = if include_top_processes {
        sys.processes()
            .iter()
            .map(|(pid, p)| ProcessMetric {
                name: p.name().to_string_lossy().to_string(),
                pid: pid.as_u32(),
                ram_mb: round1(p.memory() as f64 / (1024.0 * 1024.0)),
                started_at: p.start_time(),
            })
            .collect()
    } else {
        Vec::new()
    };
    procs.sort_by(|a, b| b.ram_mb.total_cmp(&a.ram_mb));
    procs.truncate(8);

    let disks_raw = Disks::new_with_refreshed_list();
    let disks: Vec<DiskMetric> = disks_raw
        .list()
        .iter()
        .filter(|d| d.total_space() > 0)
        .map(|d| DiskMetric {
            name: d.name().to_string_lossy().to_string(),
            mount_point: d.mount_point().to_string_lossy().to_string(),
            free_gb: round2(d.available_space() as f64 / (1024.0 * 1024.0 * 1024.0)),
            total_gb: round2(d.total_space() as f64 / (1024.0 * 1024.0 * 1024.0)),
        })
        .collect();

    let computer = System::host_name()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "UNKNOWN".to_string());

    SystemHealth {
        computer,
        total_ram_mb,
        free_ram_mb,
        used_ram_pct,
        ram_pressure,
        heavy_lock_free: HeavyTaskLock::is_currently_free(),
        cpu_count: std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1),
        disks,
        top_memory_processes: procs,
        observe_ms: started.elapsed().as_millis() as u64,
    }
}

pub fn get_system_health() -> SystemHealth {
    get_system_health_with_mode(true)
}

pub fn find_processes(pattern: &str, limit: usize) -> Vec<ProcessMetric> {
    let q = pattern.trim().to_ascii_lowercase();
    let mut sys = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing().with_memory()),
    );
    sys.refresh_processes(ProcessesToUpdate::All, true);

    let mut matches: Vec<ProcessMetric> = sys
        .processes()
        .iter()
        .filter_map(|(pid, p)| {
            let name = p.name().to_string_lossy().to_string();
            if q.is_empty() || name.to_ascii_lowercase().contains(&q) {
                Some(ProcessMetric {
                    name,
                    pid: pid.as_u32(),
                    ram_mb: round1(p.memory() as f64 / (1024.0 * 1024.0)),
                    started_at: p.start_time(),
                })
            } else {
                None
            }
        })
        .collect();

    matches.sort_by(|a, b| b.ram_mb.total_cmp(&a.ram_mb));
    matches.truncate(limit.clamp(1, 50));
    matches
}

/// Name of a running process, if it is still the one that started then.
pub fn process_name(pid: u32, started_at: u64) -> Result<String> {
    let mut sys = System::new();
    let pid = sysinfo::Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    sys.process(pid)
        .filter(|p| p.start_time() == started_at)
        .map(|p| p.name().to_string_lossy().into_owned())
        .ok_or_else(|| {
            ExoError::NotFound(format!(
                "process {pid} with startedAt {started_at} is not running; domain 'processes' gives both numbers"
            ))
        })
}

pub fn stop_process(pid: u32, started_at: u64) -> Result<String> {
    if pid == std::process::id() {
        return Err(ExoError::InvalidInput("that is this server".to_string()));
    }
    let name = process_name(pid, started_at)?;
    let mut sys = System::new();
    let pid = sysinfo::Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    let same = sys.process(pid).filter(|p| p.start_time() == started_at);
    if !same.is_some_and(|p| p.kill()) {
        return Err(ExoError::InvalidInput(format!(
            "'{name}' could not be stopped; it may belong to the system or to another user"
        )));
    }
    Ok(name)
}

pub fn parse_netstat_listening(raw: &str, pid_names: &HashMap<u32, String>) -> Vec<ListeningPort> {
    let mut dedup: BTreeMap<(u16, String, u32), ListeningPort> = BTreeMap::new();
    for line in raw.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        let proto = cols[0];
        if !proto.eq_ignore_ascii_case("TCP") {
            continue;
        }
        let state = cols[3];
        if !state.eq_ignore_ascii_case("LISTENING") && !state.eq_ignore_ascii_case("ESCUCHANDO") {
            continue;
        }
        let local = cols[1];
        let Some((addr, port_str)) = local.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port_str.parse::<u16>() else {
            continue;
        };
        let Ok(pid) = cols[4].parse::<u32>() else {
            continue;
        };
        let address = addr.trim_matches(|c| c == '[' || c == ']').to_string();
        dedup
            .entry((port, address.clone(), pid))
            .or_insert_with(|| ListeningPort {
                protocol: "TCP".to_string(),
                address,
                port,
                pid,
                process: pid_names.get(&pid).cloned(),
            });
    }
    dedup.into_values().collect()
}

/// Zero-subprocess Linux `/proc/net/tcp` & `/proc/net/tcp6` parser (state `0A` = `TCP_LISTEN`).
pub fn parse_proc_net_tcp(
    raw: &str,
    ipv6: bool,
    inode_pids: &HashMap<u64, (u32, String)>,
) -> Vec<ListeningPort> {
    let mut dedup: BTreeMap<(u16, String, u32), ListeningPort> = BTreeMap::new();
    for line in raw.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        // State 0A == TCP_LISTEN
        if !cols[3].eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some((ip_hex, port_hex)) = cols[1].split_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port_hex, 16) else {
            continue;
        };
        let address = if ipv6 {
            if ip_hex.len() != 32 {
                continue;
            }
            let mut bytes = [0u8; 16];
            let mut ok = true;
            for w in 0..4 {
                let chunk = &ip_hex[w * 8..(w + 1) * 8];
                if let Ok(word) = u32::from_str_radix(chunk, 16) {
                    let le = word.to_le_bytes();
                    bytes[w * 4..w * 4 + 4].copy_from_slice(&le);
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            Ipv6Addr::from(bytes).to_string()
        } else {
            if ip_hex.len() != 8 {
                continue;
            }
            let Ok(word) = u32::from_str_radix(ip_hex, 16) else {
                continue;
            };
            let le = word.to_le_bytes();
            Ipv4Addr::new(le[0], le[1], le[2], le[3]).to_string()
        };

        let inode = cols[9].parse::<u64>().unwrap_or(0);
        let (pid, process) = inode_pids
            .get(&inode)
            .map(|(p, name)| (*p, Some(name.clone())))
            .unwrap_or((0, None));

        dedup
            .entry((port, address.clone(), pid))
            .or_insert_with(|| ListeningPort {
                protocol: "TCP".to_string(),
                address,
                port,
                pid,
                process,
            });
    }
    dedup.into_values().collect()
}

#[cfg(target_os = "linux")]
fn map_linux_socket_inodes() -> HashMap<u64, (u32, String)> {
    let mut map = HashMap::new();
    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return map;
    };
    for entry in proc_entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let comm = fs::read_to_string(entry.path().join("comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| format!("pid-{pid}"));
        let Ok(fd_entries) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fd_entries.flatten() {
            if let Ok(link) = fs::read_link(fd.path())
                && let Some(target) = link.to_str()
                && let Some(inner) = target
                    .strip_prefix("socket:[")
                    .and_then(|s| s.strip_suffix(']'))
                && let Ok(inode) = inner.parse::<u64>()
            {
                map.insert(inode, (pid, comm.clone()));
            }
        }
    }
    map
}

#[cfg(windows)]
pub fn get_listening_ports() -> Result<Vec<ListeningPort>> {
    let mut sys = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    );
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let pid_names: HashMap<u32, String> = sys
        .processes()
        .iter()
        .map(|(pid, p)| (pid.as_u32(), p.name().to_string_lossy().to_string()))
        .collect();

    let output = Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .output()?;
    let raw = String::from_utf8_lossy(&output.stdout);
    Ok(parse_netstat_listening(&raw, &pid_names))
}

#[cfg(target_os = "linux")]
pub fn get_listening_ports() -> Result<Vec<ListeningPort>> {
    let inode_pids = map_linux_socket_inodes();
    let mut dedup: BTreeMap<(u16, String, u32), ListeningPort> = BTreeMap::new();
    if let Ok(raw4) = fs::read_to_string("/proc/net/tcp") {
        for item in parse_proc_net_tcp(&raw4, false, &inode_pids) {
            dedup.insert((item.port, item.address.clone(), item.pid), item);
        }
    }
    if let Ok(raw6) = fs::read_to_string("/proc/net/tcp6") {
        for item in parse_proc_net_tcp(&raw6, true, &inode_pids) {
            dedup.insert((item.port, item.address.clone(), item.pid), item);
        }
    }
    Ok(dedup.into_values().collect())
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn get_listening_ports() -> Result<Vec<ListeningPort>> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_and_fast_ram_admission_report_metrics() {
        let fast = check_ram_admission(u64::MAX);
        assert!(fast.total_ram_mb > 0);
        assert_eq!(fast.mode, RamAdmissionMode::AdmitFull);

        let health = get_system_health_with_mode(false);
        assert!(health.total_ram_mb > 0);
        assert!(!health.disks.is_empty());
        assert!(health.top_memory_processes.is_empty());
    }

    #[test]
    fn heavy_task_lock_enforces_exclusivity_and_releases_on_drop() {
        let lock_file =
            std::env::temp_dir().join(format!("exo_heavy_lock_test_{}.lock", std::process::id()));
        let guard = HeavyTaskLock::acquire_at(&lock_file, 200).expect("acquire lock");
        // Second attempt while held must time out immediately (`0 ms`)
        assert!(HeavyTaskLock::acquire_at(&lock_file, 0).is_err());
        drop(guard);
        // Once dropped, re-acquisition succeeds immediately
        let guard2 = HeavyTaskLock::acquire_at(&lock_file, 50).expect("re-acquire lock");
        drop(guard2);
        let _ = fs::remove_file(&lock_file);
    }

    #[test]
    fn parses_english_and_spanish_netstat_listening_rows() {
        let fixture = "\
  Proto  Local Address          Foreign Address        State           PID
  TCP    127.0.0.1:3000         0.0.0.0:0              LISTENING       1234
  TCP    127.0.0.1:54321        0.0.0.0:0              ESCUCHANDO      5678
  TCP    [::1]:3000             [::]:0                 LISTENING       1234
  TCP    127.0.0.1:49999        127.0.0.1:3000         ESTABLISHED     9999
";
        let mut names = HashMap::new();
        names.insert(1234, "node.exe".to_string());
        names.insert(5678, "postgres.exe".to_string());

        let ports = parse_netstat_listening(fixture, &names);
        assert_eq!(ports.len(), 3);
        assert_eq!(ports[0].port, 3000);
        assert_eq!(ports[0].process.as_deref(), Some("node.exe"));
        assert!(ports.iter().any(|p| p.port == 54321 && p.pid == 5678));
    }

    #[test]
    fn parses_linux_proc_net_tcp_and_tcp6_listening_sockets() {
        let v4 = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 55101 1 0
   1: 0100007F:C350 0100007F:0BB8 01 00000000:00000000 00:00000000 00000000  1000        0 55102 1 0
";
        let v6 = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 55109 1 0
";
        let mut inodes = HashMap::new();
        inodes.insert(55101, (4242, "node".to_string()));
        inodes.insert(55109, (4343, "python3".to_string()));

        let p4 = parse_proc_net_tcp(v4, false, &inodes);
        assert_eq!(p4.len(), 1);
        assert_eq!(p4[0].address, "127.0.0.1");
        assert_eq!(p4[0].port, 3000);
        assert_eq!(p4[0].pid, 4242);
        assert_eq!(p4[0].process.as_deref(), Some("node"));

        let p6 = parse_proc_net_tcp(v6, true, &inodes);
        assert_eq!(p6.len(), 1);
        assert_eq!(p6[0].address, "::1");
        assert_eq!(p6[0].port, 8080);
        assert_eq!(p6[0].pid, 4343);
        assert_eq!(p6[0].process.as_deref(), Some("python3"));
    }
}
