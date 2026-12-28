//! What a process uses, as the system counts it: read from `/proc` on Linux, asked of PowerShell
//! on Windows, which takes about a second.

use std::time::{Duration, Instant};

/// A process's use at one moment.
#[derive(Clone, Copy, Debug)]
pub struct Usage {
    /// Memory of its own: private bytes on Windows, resident anonymous memory on Linux.
    pub memory: u64,
    /// Processor time since it started, all threads together.
    pub processor: Duration,
    /// Open handles (Windows) or files (Linux).
    pub handles: u64,
    at: Instant,
}

impl Usage {
    /// The use of process `id` now.
    pub async fn of(id: u32) -> Self {
        tokio::task::spawn_blocking(move || read(id)).await.unwrap()
    }

    /// The processor use between `earlier` and this, in per cent of one core.
    pub fn per_cent_since(&self, earlier: &Self) -> f64 {
        let used = self.processor.saturating_sub(earlier.processor);
        100.0 * used.as_secs_f64() / (self.at - earlier.at).as_secs_f64()
    }
}

#[cfg(windows)]
fn read(id: u32) -> Usage {
    let script = format!(
        "$p = Get-Process -Id {id}; \
         \"$($p.PrivateMemorySize64) $([long]$p.TotalProcessorTime.TotalMilliseconds) $($p.HandleCount)\""
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .expect("PowerShell runs");
    let text = String::from_utf8_lossy(&output.stdout);
    let numbers: Vec<u64> = text
        .split_whitespace()
        .map(|part| part.parse().expect("a number"))
        .collect();
    let [memory, processor, handles] = numbers[..] else {
        panic!("the use of process {id}, not {text:?}")
    };
    Usage {
        memory,
        processor: Duration::from_millis(processor),
        handles,
        at: Instant::now(),
    }
}

#[cfg(target_os = "linux")]
fn read(id: u32) -> Usage {
    /// Linux counts processor time for `/proc` in hundredths of a second.
    const TICK: Duration = Duration::from_millis(10);

    let status = std::fs::read_to_string(format!("/proc/{id}/status")).expect("the process runs");
    let kib = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|number| number.parse::<u64>().ok())
        .expect("its memory");
    let stat = std::fs::read_to_string(format!("/proc/{id}/stat")).expect("the process runs");
    // The fields after the name in brackets: the 12th and 13th are its user and system time.
    let fields: Vec<&str> = stat[stat.rfind(')').expect("a name") + 1..]
        .split_whitespace()
        .collect();
    let ticks: u32 = fields[11..13]
        .iter()
        .map(|field| field.parse::<u32>().expect("a number"))
        .sum();
    let handles = std::fs::read_dir(format!("/proc/{id}/fd")).map_or(0, Iterator::count);
    Usage {
        memory: kib << 10,
        processor: TICK * ticks,
        handles: handles as u64,
        at: Instant::now(),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read(_: u32) -> Usage {
    panic!("the load program reads a process's use on Linux and Windows only")
}
