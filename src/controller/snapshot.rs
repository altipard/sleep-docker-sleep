use serde::{Deserialize, Serialize};

use super::usage::Usage;
use crate::config::GroupSettings;
use crate::docker::{GroupSource, HealthState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateKind {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

impl std::fmt::Display for StateKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberSnapshot {
    pub name: String,
    /// First 12 characters of the container id.
    pub id: String,
    pub running: bool,
    pub health: HealthState,
    /// `None` while the container is not running or not measured yet.
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// Point-in-time view of a group, safe to serialise for the API and the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSnapshot {
    pub name: String,
    pub state: StateKind,
    /// On hold: traffic and operator wakes do not start the group until it is released.
    #[serde(default)]
    pub held: bool,
    /// Wall clock (epoch ms) of the last state change.
    pub state_since_ms: u64,
    /// Monotonic ms ([`crate::controller::mono_ms`]) of the last state change; in-process
    /// only, used for the retry pause so a clock jump cannot extend or skip it.
    #[serde(skip)]
    pub state_since_mono_ms: u64,
    /// Monotonic ms of the last failed start, if the group has not become running since.
    /// In-process only; anchors the retry pause for traffic-driven wakes.
    #[serde(skip)]
    pub failed_at_mono_ms: Option<u64>,
    /// Wall clock (epoch ms) of the last request, if any.
    pub last_activity_ms: Option<u64>,
    pub inflight: u64,
    pub requests_total: u64,
    pub wakes_total: u64,
    pub sleeps_total: u64,
    pub members: Vec<MemberSnapshot>,
    /// Sum over all containers; `None` unless the group is running and fully measured.
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Last measurement of the running group, kept while it sleeps.
    #[serde(default)]
    pub last_usage: Option<Usage>,
    /// Why the group counts as busy (`web: 34% CPU`); only with `busy_check`.
    #[serde(default)]
    pub busy: Option<String>,
    /// Wall clock (epoch ms) of the last measured load; only with `busy_check`.
    #[serde(default)]
    pub last_busy_ms: Option<u64>,
    pub last_error: Option<String>,
    pub warnings: Vec<String>,
    pub source: GroupSource,
    pub settings: GroupSettings,
}

impl GroupSnapshot {
    /// An empty snapshot, only used to initialise a channel before the real one is built.
    pub(super) fn placeholder() -> Self {
        Self {
            name: String::new(),
            state: StateKind::Stopped,
            held: false,
            state_since_ms: 0,
            state_since_mono_ms: 0,
            failed_at_mono_ms: None,
            last_activity_ms: None,
            inflight: 0,
            requests_total: 0,
            wakes_total: 0,
            sleeps_total: 0,
            members: Vec::new(),
            usage: None,
            last_usage: None,
            busy: None,
            last_busy_ms: None,
            last_error: None,
            warnings: Vec::new(),
            source: GroupSource::Labels,
            settings: GroupSettings::default(),
        }
    }

    /// Milliseconds until the idle timeout stops the group, relative to `now_epoch_ms`.
    /// `None` unless the group is running, and while load keeps it awake. With `busy_check`
    /// also once the time is over: the stop then waits for a measurement without load.
    pub fn sleeps_in_ms(&self, now_epoch_ms: u64) -> Option<u64> {
        if self.state != StateKind::Running || self.busy.is_some() {
            return None;
        }
        let last = self.last_activity_ms.unwrap_or(self.state_since_ms).max(self.last_busy_ms.unwrap_or(0));
        let deadline = last.saturating_add(u64::try_from(self.settings.idle_timeout.as_millis()).unwrap_or(u64::MAX));
        let left = deadline.saturating_sub(now_epoch_ms);
        (left > 0 || !self.settings.busy_check).then_some(left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[test]
    fn expired_time_is_hidden_while_the_stop_waits_for_a_measurement() {
        let mut g = test_support::snapshot("g", StateKind::Running);
        g.last_activity_ms = Some(1_000);
        g.settings.idle_timeout = std::time::Duration::from_secs(10);
        assert_eq!(g.sleeps_in_ms(11_000), Some(0));
        g.settings.busy_check = true;
        assert_eq!(g.sleeps_in_ms(10_999), Some(1));
        assert_eq!(g.sleeps_in_ms(11_000), None);
        assert_eq!(g.sleeps_in_ms(60_000), None);
    }

    #[test]
    fn snapshots_of_an_older_daemon_still_parse() {
        let mut json = serde_json::to_value(test_support::snapshot("g", StateKind::Running)).unwrap();
        for field in ["usage", "last_usage", "busy", "last_busy_ms"] {
            assert!(json.as_object_mut().unwrap().remove(field).is_some(), "`{field}` is always sent");
        }
        assert!(json["members"][0].as_object_mut().unwrap().remove("usage").is_some());
        for field in ["busy_check", "busy_cpu", "busy_net"] {
            assert!(json["settings"].as_object_mut().unwrap().remove(field).is_some());
        }
        let parsed: GroupSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.usage, None);
        assert_eq!(parsed.settings, GroupSettings::default());
    }
}
