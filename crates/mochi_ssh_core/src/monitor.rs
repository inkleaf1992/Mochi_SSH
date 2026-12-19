//! 服务器监控：通过独立 exec 通道采集 Linux `/proc`、`df`、`ps` 输出并计算速率。
use crate::SshService;
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const SCRIPT: &str = "echo __MOCHI_STAT__; cat /proc/stat 2>/dev/null; echo __MOCHI_MEM__; cat /proc/meminfo 2>/dev/null; echo __MOCHI_LOAD__; cat /proc/loadavg 2>/dev/null; echo __MOCHI_UPTIME__; cat /proc/uptime 2>/dev/null; echo __MOCHI_NET__; cat /proc/net/dev 2>/dev/null; echo __MOCHI_DF__; df -Pk 2>/dev/null; echo __MOCHI_PS__; ps -eo pid,comm,%cpu,%mem --sort=-%cpu 2>/dev/null | head -n 7; echo __MOCHI_END__";

#[derive(Clone, Copy, Default)]
struct CpuTimes {
    total: u64,
    idle: u64,
}

#[derive(Clone, Copy)]
struct Sample {
    cpu: CpuTimes,
    rx: u64,
    tx: u64,
    at: Instant,
}

#[derive(Default)]
pub struct MonitorCache {
    samples: Mutex<HashMap<String, Sample>>,
}

impl MonitorCache {
    pub fn forget(&self, id: &str) {
        self.samples.lock().unwrap().remove(id);
    }

    pub fn collect(&self, ssh: &SshService, id: &str) -> Result<Value> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let result = ssh.exec(id, SCRIPT, cancelled)?;
        let stdout = result["stdout"].as_str().unwrap_or_default();
        let sections = split_sections(stdout);
        let Some(stat) = sections.get("STAT").copied() else {
            return Ok(json!({"supported": false, "reason": "当前服务器不支持监控采集（需要 Linux /proc）"}));
        };
        let Some(cpu) = parse_cpu(stat) else {
            return Ok(json!({"supported": false, "reason": "无法读取 /proc/stat"}));
        };
        let (rx_now, tx_now) = parse_netdev(sections.get("NET").copied().unwrap_or_default());
        let (cpu_percent, rx_rate, tx_rate) = {
            let mut samples = self.samples.lock().unwrap();
            let now = Instant::now();
            let previous = samples.get(id).copied();
            let mut rates = (None, None, None);
            if let Some(previous) = previous {
                rates.0 = cpu_percent(previous.cpu, cpu);
                let seconds = now.duration_since(previous.at).as_secs_f64();
                if seconds > 0.2 {
                    rates.1 = Some((rx_now.saturating_sub(previous.rx) as f64 / seconds).round());
                    rates.2 = Some((tx_now.saturating_sub(previous.tx) as f64 / seconds).round());
                }
            }
            samples.insert(
                id.to_owned(),
                Sample {
                    cpu,
                    rx: rx_now,
                    tx: tx_now,
                    at: now,
                },
            );
            rates
        };
        let cores = stat
            .lines()
            .filter(|line| {
                line.starts_with("cpu")
                    && line
                        .as_bytes()
                        .get(3)
                        .is_some_and(|byte| byte.is_ascii_digit())
            })
            .count();
        Ok(json!({
            "supported": true,
            "cpu": cpu_percent.map(|value| (value * 10.0).round() / 10.0),
            "cores": cores,
            "mem": parse_memory(sections.get("MEM").copied().unwrap_or_default()),
            "load": parse_load(sections.get("LOAD").copied().unwrap_or_default()),
            "uptime": parse_uptime(sections.get("UPTIME").copied().unwrap_or_default()),
            "net": {"rx": rx_rate, "tx": tx_rate, "rxTotal": rx_now, "txTotal": tx_now},
            "disks": parse_df(sections.get("DF").copied().unwrap_or_default()),
            "processes": parse_ps(sections.get("PS").copied().unwrap_or_default()),
            "time": SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_secs()).unwrap_or(0)
        }))
    }
}

fn split_sections(text: &str) -> HashMap<&'static str, &str> {
    const NAMES: [&str; 7] = ["STAT", "MEM", "LOAD", "UPTIME", "NET", "DF", "PS"];
    let mut positions = Vec::new();
    for name in NAMES {
        let marker = format!("__MOCHI_{name}__");
        if let Some(index) = text.find(&marker) {
            positions.push((name, index, marker.len()));
        }
    }
    positions.sort_by_key(|entry| entry.1);
    let mut out = HashMap::new();
    for (i, (name, index, len)) in positions.iter().enumerate() {
        let start = index + len;
        let end = positions
            .get(i + 1)
            .map(|entry| entry.1)
            .unwrap_or(text.len());
        if start <= end && end <= text.len() {
            out.insert(*name, text[start..end].trim());
        }
    }
    out
}

fn parse_cpu(text: &str) -> Option<CpuTimes> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|value| value.parse().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let total: u64 = values.iter().sum();
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    Some(CpuTimes { total, idle })
}

fn cpu_percent(previous: CpuTimes, next: CpuTimes) -> Option<f64> {
    let total = next.total.checked_sub(previous.total)?;
    if total == 0 {
        return None;
    }
    let idle = next.idle.saturating_sub(previous.idle);
    Some((100.0 * (1.0 - idle as f64 / total as f64)).clamp(0.0, 100.0))
}

fn meminfo_value(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let rest = rest.trim_start_matches(':').trim();
            let number: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return number.checked_mul(1024);
        }
    }
    None
}

fn parse_memory(text: &str) -> Value {
    let total = meminfo_value(text, "MemTotal").unwrap_or(0);
    let available = meminfo_value(text, "MemAvailable")
        .or_else(|| {
            Some(
                meminfo_value(text, "MemFree")?
                    + meminfo_value(text, "Buffers").unwrap_or(0)
                    + meminfo_value(text, "Cached").unwrap_or(0),
            )
        })
        .unwrap_or(0)
        .min(total);
    let swap_total = meminfo_value(text, "SwapTotal").unwrap_or(0);
    let swap_free = meminfo_value(text, "SwapFree").unwrap_or(0).min(swap_total);
    json!({
        "total": total,
        "used": total.saturating_sub(available),
        "available": available,
        "swapTotal": swap_total,
        "swapUsed": swap_total - swap_free,
    })
}

fn parse_load(text: &str) -> Vec<f64> {
    text.split_whitespace()
        .take(3)
        .map(|value| value.parse::<f64>().unwrap_or(0.0))
        .collect()
}

fn parse_uptime(text: &str) -> f64 {
    text.split_whitespace()
        .next()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0)
}

fn parse_netdev(text: &str) -> (u64, u64) {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name == "lo" {
            continue;
        }
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        rx = rx.saturating_add(fields[0].parse().unwrap_or(0));
        tx = tx.saturating_add(fields[8].parse().unwrap_or(0));
    }
    (rx, tx)
}

fn parse_df(text: &str) -> Vec<Value> {
    let mut disks = Vec::new();
    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 || disks.len() >= 12 {
            continue;
        }
        let filesystem = parts[0];
        let mount = parts[5..].join(" ");
        if !(filesystem.starts_with("/dev/") || mount == "/") {
            continue;
        }
        let total = parts[1].parse::<u64>().unwrap_or(0).saturating_mul(1024);
        let used = parts[2].parse::<u64>().unwrap_or(0).saturating_mul(1024);
        if total == 0 {
            continue;
        }
        disks.push(json!({"filesystem": filesystem, "mount": mount, "total": total, "used": used}));
    }
    disks
}

fn parse_ps(text: &str) -> Vec<Value> {
    let mut processes = Vec::new();
    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let Ok(pid) = parts[0].parse::<u32>() else {
            continue;
        };
        let len = parts.len();
        let cpu = parts[len - 2].parse::<f64>().unwrap_or(0.0);
        let mem = parts[len - 1].parse::<f64>().unwrap_or(0.0);
        let name = parts[1..len - 2].join(" ");
        processes.push(json!({"pid": pid, "name": name, "cpu": cpu, "mem": mem}));
        if processes.len() >= 6 {
            break;
        }
    }
    processes
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = "__MOCHI_STAT__\ncpu  100 0 50 850 20 0 0 0 0 0\ncpu0 50 0 25 425 10 0 0 0 0 0\ncpu1 50 0 25 425 10 0 0 0 0 0\n__MOCHI_MEM__\nMemTotal:       8000000 kB\nMemFree:         500000 kB\nMemAvailable:   3000000 kB\nSwapTotal:      1000000 kB\nSwapFree:        800000 kB\n__MOCHI_LOAD__\n0.50 0.25 0.10 1/120 12345\n__MOCHI_UPTIME__\n12345.67 20000.00\n__MOCHI_NET__\nInter-|   Receive |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n    lo: 999999 1 0 0 0 0 0 0 999999 1 0 0 0 0 0 0\n  eth0: 1000 2 0 0 0 0 0 0 2000 3 0 0 0 0 0 0\n  eth1:  500 1 0 0 0 0 0 0  250 1 0 0 0 0 0 0\n__MOCHI_DF__\nFilesystem     1024-blocks     Used Available Capacity Mounted on\n/dev/sda1        100000000 40000000  60000000      40% /\ntmpfs              1000000     1000    999000       1% /run\n/dev/sdb1         50000000  1000000  49000000       2% /data\n__MOCHI_PS__\n    PID COMMAND         %CPU %MEM\n   1234 nginx          12.5  1.2\n    567 java app       30.0  8.5\n__MOCHI_END__\n";

    #[test]
    fn splits_and_parses_proc_output() {
        let sections = split_sections(OUTPUT);
        assert_eq!(sections.len(), 7);
        let cpu = parse_cpu(sections["STAT"]).unwrap();
        assert_eq!(cpu.total, 1020);
        assert_eq!(cpu.idle, 870);
        let percent = cpu_percent(cpu, CpuTimes { total: 1020 + 100, idle: 870 + 40 }).unwrap();
        assert!((percent - 60.0).abs() < 1e-6);
        assert_eq!(cpu_percent(cpu, cpu), None);
        let memory = parse_memory(sections["MEM"]);
        assert_eq!(memory["total"], 8_000_000u64 * 1024);
        assert_eq!(memory["used"], 5_000_000u64 * 1024);
        assert_eq!(memory["swapUsed"], 200_000u64 * 1024);
        assert_eq!(parse_load(sections["LOAD"]), vec![0.5, 0.25, 0.1]);
        assert_eq!(parse_uptime(sections["UPTIME"]), 12345.67);
        assert_eq!(parse_netdev(sections["NET"]), (1500, 2250));
        let disks = parse_df(sections["DF"]);
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0]["mount"], "/");
        assert_eq!(disks[1]["used"], 1_000_000u64 * 1024);
        let processes = parse_ps(sections["PS"]);
        assert_eq!(processes.len(), 2);
        assert_eq!(processes[1]["name"], "java app");
        assert_eq!(processes[1]["cpu"], 30.0);
    }

    #[test]
    fn tolerates_missing_or_garbage_sections() {
        assert!(parse_cpu("").is_none());
        assert!(parse_cpu("cpu  1 2").is_none());
        let sections = split_sections("echo: not available");
        assert!(sections.is_empty());
        let memory = parse_memory("");
        assert_eq!(memory["total"], 0);
        assert!(parse_df("").is_empty());
        assert!(parse_ps("garbage\n").is_empty());
        assert_eq!(parse_netdev("eth0: 1 2"), (0, 0));
    }
}
