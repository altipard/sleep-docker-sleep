//! Resource usage of containers: two readings of Docker's counters become a rate, and a
//! rate above the group's thresholds means "busy".

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::GroupSettings;
use crate::docker::{Backend, ContainerStats, MemberSpec};

/// Integers only, so snapshots stay comparable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// 1000 = one core.
    pub cpu_millicores: u64,
    /// Without the inactive page cache.
    pub memory_bytes: u64,
    /// Received plus sent; `None` when it cannot be measured (e.g. host networking).
    pub net_bytes_per_sec: Option<u64>,
}

impl Usage {
    /// Sum over containers. The network value covers those that report one.
    pub(crate) fn plus(self, other: Self) -> Self {
        Self {
            cpu_millicores: self.cpu_millicores.saturating_add(other.cpu_millicores),
            memory_bytes: self.memory_bytes.saturating_add(other.memory_bytes),
            net_bytes_per_sec: match (self.net_bytes_per_sec, other.net_bytes_per_sec) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (a, b) => a.or(b),
            },
        }
    }

    /// Why this usage reaches a threshold of `settings`, if it does. Without a network value
    /// the CPU alone decides.
    pub(super) fn busy_reason(&self, settings: &GroupSettings) -> Option<String> {
        if self.cpu_millicores >= u64::from(settings.busy_cpu) * 10 {
            return Some(format!("{}% CPU", self.cpu_millicores / 10));
        }
        self.net_bytes_per_sec
            .filter(|&net| net >= u64::from(settings.busy_net) * 1024)
            .map(|net| format!("{} KiB/s network", net / 1024))
    }
}

/// Counters of one container and when they were read.
#[derive(Debug, Clone, Copy)]
pub(super) struct Sample {
    pub stats: ContainerStats,
    pub at: Instant,
}

impl Sample {
    /// Average usage since `earlier`. `None` when a counter went backwards or appeared: the
    /// container (or its network) was restarted, so the difference means nothing.
    pub fn usage_since(&self, earlier: &Self) -> Option<Usage> {
        let nanos = self.at.checked_duration_since(earlier.at)?.as_nanos();
        let per_sec = |delta: u64, unit: u128| {
            (u128::from(delta) * unit).checked_div(nanos).map(|v| u64::try_from(v).unwrap_or(u64::MAX))
        };
        // CPU nanoseconds per nanosecond are cores.
        let cpu_millicores = per_sec(self.stats.cpu_ns.checked_sub(earlier.stats.cpu_ns)?, 1_000)?;
        let net_bytes_per_sec = match (earlier.stats.net_bytes, self.stats.net_bytes) {
            (Some(before), Some(now)) => Some(per_sec(now.checked_sub(before)?, 1_000_000_000)?),
            (None, Some(_)) => return None,
            (_, None) => None,
        };
        Some(Usage { cpu_millicores, memory_bytes: self.stats.memory_bytes, net_bytes_per_sec })
    }
}

/// One container's result of a measurement: its id and the counters or the reason for none.
pub(super) type Reading = (String, Result<Sample, String>);

/// Read the counters of all `members` in parallel, each bounded by `timeout`.
pub(super) async fn measure(backend: Arc<dyn Backend>, members: Vec<MemberSpec>, timeout: Duration) -> Vec<Reading> {
    futures_util::future::join_all(members.into_iter().map(|m| {
        let backend = Arc::clone(&backend);
        async move {
            let result = match tokio::time::timeout(timeout, backend.stats(&m.id)).await {
                Ok(Ok(stats)) => Ok(Sample { stats, at: Instant::now() }),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err(format!("timed out after {timeout:?}")),
            };
            (m.id, result)
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(start: Instant, secs: u64, cpu_ns: u64, net_bytes: Option<u64>) -> Sample {
        Sample {
            stats: ContainerStats { cpu_ns, memory_bytes: 4096, net_bytes },
            at: start + Duration::from_secs(secs),
        }
    }

    #[test]
    fn two_samples_become_rates() {
        let t = Instant::now();
        let first = sample(t, 0, 1_000_000_000, Some(1_000));
        // 6 s of CPU time and 30 000 bytes within 15 s.
        let second = sample(t, 15, 7_000_000_000, Some(31_000));
        assert_eq!(
            second.usage_since(&first),
            Some(Usage { cpu_millicores: 400, memory_bytes: 4096, net_bytes_per_sec: Some(2_000) })
        );
        // No time between the samples: no rate instead of a division by zero.
        assert_eq!(first.usage_since(&first), None);
    }

    #[test]
    fn counter_reset_yields_no_rate() {
        let t = Instant::now();
        let before = sample(t, 0, 9_000, Some(9_000));
        assert_eq!(sample(t, 15, 100, Some(9_500)).usage_since(&before), None);
        assert_eq!(sample(t, 15, 9_500, Some(100)).usage_since(&before), None);
        // A network that appears has no earlier value to compare with.
        assert_eq!(sample(t, 15, 9_500, Some(100)).usage_since(&sample(t, 0, 9_000, None)), None);
    }

    #[test]
    fn thresholds_are_inclusive_and_cpu_decides_without_network() {
        let settings = GroupSettings::default();
        let usage = |cpu_millicores, net_bytes_per_sec| Usage { cpu_millicores, memory_bytes: 0, net_bytes_per_sec };
        assert_eq!(usage(49, Some(50 * 1024 - 1)).busy_reason(&settings), None);
        assert_eq!(usage(50, Some(0)).busy_reason(&settings).as_deref(), Some("5% CPU"));
        assert_eq!(usage(0, Some(50 * 1024)).busy_reason(&settings).as_deref(), Some("50 KiB/s network"));
        assert_eq!(usage(49, None).busy_reason(&settings), None);
        assert_eq!(usage(345, None).busy_reason(&settings).as_deref(), Some("34% CPU"));
    }

    #[test]
    fn sum_keeps_the_network_value_of_containers_that_have_one() {
        let a = Usage { cpu_millicores: 10, memory_bytes: 1, net_bytes_per_sec: Some(5) };
        let host = Usage { cpu_millicores: 20, memory_bytes: 2, net_bytes_per_sec: None };
        assert_eq!(a.plus(host), Usage { cpu_millicores: 30, memory_bytes: 3, net_bytes_per_sec: Some(5) });
        assert_eq!(a.plus(a).net_bytes_per_sec, Some(10));
        assert_eq!(host.plus(host).net_bytes_per_sec, None);
    }
}
