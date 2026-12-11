//! `GET /v1/host`: one sample of the machine this daemon runs on.
//!
//! The TUI's FLOW rail draws it as its host card. Reading it from the daemon
//! means a remote client reports the box where the work happens, not its own.
//!
//! Linux only: the numbers come from `/proc`. Anywhere else the answer is
//! `available: false` with every number `null`, and a client hides the card
//! rather than showing a guess. Credential-free and read at request time:
//! three tiny file reads, no state, nothing about any session or process.

use axum::Json;
use serde::Serialize;
use serde_json::Value;

/// The answer on the wire. Every number is `null` when it could not be read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct HostSample {
    pub ok: bool,
    /// False when this platform has no `/proc` to read.
    pub available: bool,
    pub hostname: Option<String>,
    pub cores: Option<u32>,
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    pub mem_total_kb: Option<u64>,
    pub mem_available_kb: Option<u64>,
    pub swap_total_kb: Option<u64>,
    pub swap_free_kb: Option<u64>,
}

impl HostSample {
    pub(super) fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// The three load averages at the start of `/proc/loadavg`.
pub(super) fn parse_loadavg(text: &str) -> Option<(f64, f64, f64)> {
    let mut fields = text.split_whitespace().map(str::parse::<f64>);
    let load = (
        fields.next()?.ok()?,
        fields.next()?.ok()?,
        fields.next()?.ok()?,
    );
    (load.0.is_finite() && load.1.is_finite() && load.2.is_finite()).then_some(load)
}

/// One `Key:   <n> kB` line of `/proc/meminfo`.
pub(super) fn meminfo_kb(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?.strip_prefix(':')?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// Build the answer from the text of the `/proc` files; `None` is a file that
/// could not be read. Pure, so the parser is tested without a Linux host.
pub(super) fn sample(
    loadavg: Option<&str>,
    meminfo: Option<&str>,
    hostname: Option<&str>,
    cores: Option<u32>,
) -> HostSample {
    let load = loadavg.and_then(parse_loadavg);
    let mem = |key: &str| meminfo.and_then(|text| meminfo_kb(text, key));
    HostSample {
        ok: true,
        available: load.is_some() || mem("MemTotal").is_some(),
        hostname: hostname
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.len() <= 255)
            .map(str::to_string),
        cores,
        load1: load.map(|load| load.0),
        load5: load.map(|load| load.1),
        load15: load.map(|load| load.2),
        mem_total_kb: mem("MemTotal"),
        mem_available_kb: mem("MemAvailable"),
        swap_total_kb: mem("SwapTotal"),
        swap_free_kb: mem("SwapFree"),
    }
}

/// `GET /v1/host`.
pub(super) async fn host() -> Json<Value> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let loadavg = read("/proc/loadavg");
    let meminfo = read("/proc/meminfo");
    let hostname = read("/proc/sys/kernel/hostname");
    let cores = std::thread::available_parallelism()
        .ok()
        .and_then(|cores| u32::try_from(cores.get()).ok());
    Json(
        sample(
            loadavg.as_deref(),
            meminfo.as_deref(),
            hostname.as_deref(),
            cores,
        )
        .to_json(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEMINFO: &str = "MemTotal:        7900000 kB\nMemFree:          200000 kB\nMemAvailable:    3100000 kB\nSwapCached:        10000 kB\nSwapTotal:       4194304 kB\nSwapFree:        1048576 kB\n";

    #[test]
    fn a_linux_box_reports_load_memory_and_swap() {
        let host = sample(
            Some("19.92 20.06 13.26 5/1432 398211\n"),
            Some(MEMINFO),
            Some("box\n"),
            Some(4),
        );
        assert!(host.available);
        assert_eq!(host.hostname.as_deref(), Some("box"));
        assert_eq!(host.cores, Some(4));
        assert_eq!(host.load1, Some(19.92));
        assert_eq!(host.load15, Some(13.26));
        assert_eq!(host.mem_total_kb, Some(7_900_000));
        assert_eq!(host.mem_available_kb, Some(3_100_000));
        assert_eq!(host.swap_total_kb, Some(4_194_304));
        assert_eq!(host.swap_free_kb, Some(1_048_576));
    }

    #[test]
    fn a_box_without_proc_says_unavailable_instead_of_guessing() {
        let host = sample(None, None, None, Some(8));
        assert!(host.ok);
        assert!(!host.available);
        assert_eq!(host.load1, None);
        assert_eq!(host.mem_total_kb, None);
        let json = host.to_json();
        assert_eq!(json["available"], false);
        assert!(json["load1"].is_null());
    }

    #[test]
    fn malformed_proc_text_is_treated_as_absent() {
        assert_eq!(parse_loadavg("not numbers at all"), None);
        assert_eq!(parse_loadavg("1.0 2.0"), None);
        assert_eq!(meminfo_kb("MemTotalish: 5 kB\n", "MemTotal"), None);
        assert_eq!(meminfo_kb("MemTotal: lots kB\n", "MemTotal"), None);
        // SwapCached must not answer for SwapTotal, nor MemFree for MemAvailable.
        assert_eq!(meminfo_kb(MEMINFO, "SwapTotal"), Some(4_194_304));
    }
}
