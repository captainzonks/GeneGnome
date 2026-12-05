// ==============================================================================
// memory.rs - Worker Process Memory
// ==============================================================================
// Description: Returns memory freed by a finished job to the operating system
//              and reports what the process holds
// Author: Matt Barham
// Created: 2026-12-05
// Modified: 2026-12-05
// Version: 1.0.0
// ==============================================================================

use anyhow::{Context, Result};

/// What the process holds, in MiB
#[derive(Debug, PartialEq)]
pub struct Usage {
    pub resident: u64,
    pub peak_resident: u64,
    pub swapped: u64,
}

/// Hand free heap pages back to the operating system.
///
/// A job makes millions of small allocations. glibc keeps their pages after
/// they are freed, so without this an idle worker holds gigabytes.
pub fn release_free_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim takes no pointers and is thread-safe
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Memory held now, and the resident peak since the last [`reset_peak`]
pub fn usage() -> Result<Usage> {
    let status =
        std::fs::read_to_string("/proc/self/status").context("Failed to read process status")?;
    parse_usage(&status)
}

/// Start a new resident peak measurement (see proc_pid_clear_refs(5))
pub fn reset_peak() -> Result<()> {
    std::fs::write("/proc/self/clear_refs", "5").context("Failed to reset the memory peak")
}

fn parse_usage(status: &str) -> Result<Usage> {
    let mib = |field: &str| -> Result<u64> {
        let kib = status
            .lines()
            .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
            .and_then(|value| value.split_whitespace().next())
            .with_context(|| format!("Process status lacks {field}"))?;
        Ok(kib.parse::<u64>()? / 1024)
    };
    Ok(Usage {
        resident: mib("VmRSS")?,
        peak_resident: mib("VmHWM")?,
        swapped: mib("VmSwap")?,
    })
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;

    fn resident_mib() -> u64 {
        usage().unwrap().resident
    }

    #[test]
    fn reads_memory_figures_from_process_status() {
        let status = "Name:\tworker\nVmHWM:\t 4096 kB\nVmRSS:\t 2048 kB\nVmSwap:\t 1024 kB\n";

        let usage = parse_usage(status).unwrap();

        let expected = Usage {
            resident: 2,
            peak_resident: 4,
            swapped: 1,
        };
        assert_eq!(usage, expected);
        assert!(parse_usage("Name:\tworker\n").is_err());
    }

    #[test]
    fn releases_the_pages_of_dropped_allocations() {
        // Many small strings, like the per-sample fields of a merged chromosome
        let data: Vec<String> = (0..3_000_000).map(|i| format!("{i:032}")).collect();
        // Allocated after the data and kept, so the heap cannot shrink from its end
        let survivors: Vec<String> = data.iter().rev().take(100).cloned().collect();
        let loaded = resident_mib();
        drop(data);

        release_free_memory();

        let released = loaded.saturating_sub(resident_mib());
        assert!(released > 150, "released only {released} MiB of {loaded}");
        assert_eq!(survivors.len(), 100);
    }
}
