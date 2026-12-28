//! Pausable `/proc/stat` and `/proc/meminfo` system metrics reader.

use std::fs;
use std::time::Duration;

use rusti_core::config::ServicesConfig;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::{ServiceEvent, SystemMetrics};

/// Minimum permitted polling interval for [`run_metrics_loop`].
pub const MIN_METRICS_INTERVAL: Duration = Duration::from_millis(50);

/// Cumulative CPU jiffy totals parsed from the aggregate `cpu` line of `/proc/stat`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuSample {
    pub total: u64,
    pub idle: u64,
}

/// Converts [`ServicesConfig::metrics_interval_secs`] into a safe polling [`Duration`]
/// clamped to at least [`MIN_METRICS_INTERVAL`].
#[must_use]
pub fn metrics_interval_from_config(config: &ServicesConfig) -> Duration {
    Duration::from_secs(config.metrics_interval_secs).max(MIN_METRICS_INTERVAL)
}

/// Parses the aggregate `cpu` line from `/proc/stat` contents into a [`CpuSample`].
///
/// Sums up to the first 8 kernel CPU counters (`user`, `nice`, `system`, `idle`, `iowait`,
/// `irq`, `softirq`, `steal`); `guest` and `guest_nice` are already included in `user`/`nice`.
/// Returns `None` if the aggregate line is absent, truncated (< 4 counters), or non-numeric.
#[must_use]
pub fn parse_proc_stat_cpu(content: &str) -> Option<CpuSample> {
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("cpu") {
            continue;
        }

        let mut fields = Vec::with_capacity(10);
        for token in parts {
            let value = token.parse::<u64>().ok()?;
            fields.push(value);
        }

        if fields.len() < 4 {
            return None;
        }

        let idle = fields[3].saturating_add(fields.get(4).copied().unwrap_or(0));
        let total = fields
            .iter()
            .take(8)
            .copied()
            .fold(0u64, u64::saturating_add);
        return Some(CpuSample { total, idle });
    }
    None
}

/// Computes rounded CPU utilization (`0..=100`) between two consecutive [`CpuSample`]s.
///
/// Guards against zero deltas, counter wraps, and Linux `iowait` jitter without panicking.
#[must_use]
pub fn compute_cpu_percent(prev: CpuSample, curr: CpuSample) -> u8 {
    let Some(total_delta) = curr.total.checked_sub(prev.total) else {
        return 0;
    };
    if total_delta == 0 {
        return 0;
    }

    let idle_delta = curr.idle.saturating_sub(prev.idle).min(total_delta);
    let active_delta = total_delta - idle_delta;
    let percent =
        (u128::from(active_delta) * 100 + u128::from(total_delta) / 2) / u128::from(total_delta);
    percent.min(100) as u8
}

/// Parses memory utilization percentage (`0..=100`) from `/proc/meminfo` using
/// `MemTotal` and `MemAvailable`.
///
/// Returns `None` if either field is missing, unparseable, or `MemTotal == 0`.
#[must_use]
pub fn parse_proc_meminfo_percent(content: &str) -> Option<u8> {
    let (total, available) = memory_counters(content)?;
    let used = total.saturating_sub(available);
    Some(used_percent(used, total))
}

/// Count only non-reclaimable use, and reject inconsistent kernel readings.
pub fn memory_usage_kib(content: &str) -> Option<(u64, u64)> {
    let (total, available) = memory_counters(content)?;
    Some((total.checked_sub(available)?, total))
}

fn memory_counters(content: &str) -> Option<(u64, u64)> {
    let kib = |key: &str| {
        content
            .lines()
            .find_map(|s| s.strip_prefix(key))
            .and_then(parse_meminfo_kib)
    };
    let total = kib("MemTotal:")?;
    (total > 0).then_some((total, kib("MemAvailable:")?))
}

fn used_percent(used: u64, total: u64) -> u8 {
    let percent = (u128::from(used) * 100 + u128::from(total) / 2) / u128::from(total);
    percent.min(100) as u8
}

fn parse_meminfo_kib(rest: &str) -> Option<u64> {
    rest.split_whitespace().next()?.parse::<u64>().ok()
}

fn read_proc_stat_cpu() -> Option<CpuSample> {
    let content = fs::read_to_string("/proc/stat").ok()?;
    parse_proc_stat_cpu(&content)
}

fn read_memory() -> Option<(u64, u64)> {
    let content = fs::read_to_string("/proc/meminfo").ok()?;
    memory_usage_kib(&content)
}

/// Periodically samples `/proc/stat` and `/proc/meminfo` while `*active_rx.borrow() == true`.
///
/// When inactive, this task blocks exclusively on `active_rx.changed()` and
/// `shutdown.changed()` so zero timer wakeups occur while metrics widgets are collapsed.
/// Guards `interval` against zero duration with [`MIN_METRICS_INTERVAL`].
pub async fn run_metrics_loop(
    interval: Duration,
    mut active_rx: watch::Receiver<bool>,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let effective_interval = interval.max(MIN_METRICS_INTERVAL);

    loop {
        if *shutdown.borrow_and_update() {
            return;
        }

        if !*active_rx.borrow_and_update() {
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                changed = active_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            continue;
        }

        let mut prev_cpu = read_proc_stat_cpu();
        let first_tick_delay = effective_interval.min(Duration::from_millis(250));
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + first_tick_delay,
            effective_interval,
        );
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            if *shutdown.borrow_and_update() {
                return;
            }
            if !*active_rx.borrow_and_update() {
                break;
            }

            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                changed = active_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if !*active_rx.borrow_and_update() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let curr_cpu = read_proc_stat_cpu();
                    let cpu = prev_cpu.zip(curr_cpu)
                        .filter(|(p, c)| c.total > p.total)
                        .map(|(p, c)| compute_cpu_percent(p, c));
                    prev_cpu = curr_cpu;

                    let memory_kib = read_memory();
                    let metrics = SystemMetrics {
                        cpu_percent: cpu.unwrap_or_default(),
                        cpu_valid: cpu.is_some(),
                        mem_percent: memory_kib.map_or(0, |(used, total)| used_percent(used, total)),
                        memory_kib,
                    };

                    if !send_metric_cancellable(&tx, ServiceEvent::Metrics(metrics), &mut shutdown)
                        .await
                    {
                        return;
                    }
                }
            }
        }
    }
}

async fn send_metric_cancellable(
    tx: &async_channel::Sender<ServiceEvent>,
    event: ServiceEvent,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let send_fut = tx.send(event);
    tokio::pin!(send_fut);
    loop {
        if *shutdown.borrow_and_update() {
            return false;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return false;
                }
            }
            res = &mut send_fut => return res.is_ok(),
        }
    }
}
