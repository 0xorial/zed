use agent_client_protocol::v1::schema as acp_v1;
use chrono::{DateTime, Utc};
use collections::HashMap;
use serde::Deserialize;
use std::collections::BTreeMap;

/// `_meta` key under which the Claude Agent adapter forwards the
/// `rate_limit_event` emitted by Claude Code on `usage_update` notifications.
pub const CLAUDE_RATE_LIMIT_META_KEY: &str = "_claude/rateLimit";

pub const RATE_LIMIT_WARNING_THRESHOLD: f32 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitStatus {
    Allowed,
    AllowedWarning,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitWindowKind {
    FiveHour,
    SevenDay,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RateLimitWindow {
    pub status: RateLimitStatus,
    /// Fraction of the window consumed, in `0.0..=1.0`.
    pub utilization: Option<f32>,
    pub resets_at: Option<DateTime<Utc>>,
}

impl RateLimitWindow {
    pub fn is_warning(&self) -> bool {
        match self.status {
            RateLimitStatus::AllowedWarning | RateLimitStatus::Rejected => true,
            RateLimitStatus::Allowed => self
                .utilization
                .is_some_and(|utilization| utilization >= RATE_LIMIT_WARNING_THRESHOLD),
        }
    }
}

/// Plan usage windows reported by the agent (session window and weekly cap).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RateLimits {
    pub five_hour: Option<RateLimitWindow>,
    pub seven_day: Option<RateLimitWindow>,
    /// Every other window the agent reports, by the agent's name for it
    /// (for Claude e.g. `seven_day_opus`, a weekly pool of one model).
    pub pools: BTreeMap<String, RateLimitWindow>,
}

impl RateLimits {
    pub fn is_empty(&self) -> bool {
        self.five_hour.is_none() && self.seven_day.is_none() && self.pools.is_empty()
    }

    pub fn window(&self, kind: RateLimitWindowKind) -> Option<&RateLimitWindow> {
        match kind {
            RateLimitWindowKind::FiveHour => self.five_hour.as_ref(),
            RateLimitWindowKind::SevenDay => self.seven_day.as_ref(),
        }
    }

    /// Merges the rate limits carried by a `usage_update` `_meta`, if any.
    /// Returns whether a window was updated.
    pub fn apply_meta(&mut self, meta: Option<&acp_v1::Meta>) -> bool {
        let Some((windows, pools)) = meta
            .and_then(|meta| meta.get(CLAUDE_RATE_LIMIT_META_KEY))
            .and_then(parse_claude_rate_limit)
        else {
            return false;
        };
        let mut updated = false;
        for (name, window) in pools {
            if self.pools.get(&name) != Some(&window) {
                self.pools.insert(name, window);
                updated = true;
            }
        }
        for (kind, window) in windows {
            let slot = match kind {
                RateLimitWindowKind::FiveHour => &mut self.five_hour,
                RateLimitWindowKind::SevenDay => &mut self.seven_day,
            };
            if slot.as_ref() != Some(&window) {
                *slot = Some(window);
                updated = true;
            }
        }
        updated
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeRateLimitInfo {
    status: RateLimitStatus,
    resets_at: Option<i64>,
    rate_limit_type: Option<String>,
    utilization: Option<f32>,
    /// Utilization of every plan window, keyed by window name. Unlike the
    /// top-level fields, which only describe the most constrained window,
    /// these are reported even when the window is far from its limit.
    #[serde(default)]
    unified_windows: HashMap<String, ClaudeUnifiedWindow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeUnifiedWindow {
    utilization: Option<f32>,
    resets_at: Option<i64>,
}

const FIVE_HOUR: &str = "five_hour";
const SEVEN_DAY: &str = "seven_day";

type ParsedWindows = (
    Vec<(RateLimitWindowKind, RateLimitWindow)>,
    Vec<(String, RateLimitWindow)>,
);

fn parse_claude_rate_limit(value: &serde_json::Value) -> Option<ParsedWindows> {
    let info = ClaudeRateLimitInfo::deserialize(value)
        .inspect_err(|error| log::warn!("Ignoring malformed Claude rate limit info: {error}"))
        .ok()?;
    let primary_kind = match info.rate_limit_type.as_deref() {
        Some(FIVE_HOUR) => Some(RateLimitWindowKind::FiveHour),
        Some(SEVEN_DAY) => Some(RateLimitWindowKind::SevenDay),
        _ => None,
    };
    let window = |status, utilization: Option<f32>, resets_at: Option<i64>| RateLimitWindow {
        status,
        utilization: utilization
            .filter(|utilization| utilization.is_finite())
            .map(|utilization| utilization.clamp(0.0, 1.0)),
        resets_at: resets_at.and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
    };

    // Every listed window that is not one of the two plan windows is a pool.
    // The status only describes the window named by `rateLimitType`; a type
    // that names no listed window (e.g. `overage`) is not a window.
    let primary_pool = info
        .rate_limit_type
        .as_deref()
        .filter(|name| primary_kind.is_none() && !name.is_empty());
    let pools = info
        .unified_windows
        .iter()
        .filter(|(name, _)| name.as_str() != FIVE_HOUR && name.as_str() != SEVEN_DAY)
        .map(|(name, pool)| {
            let status = if primary_pool == Some(name.as_str()) {
                info.status
            } else {
                RateLimitStatus::Allowed
            };
            (
                name.clone(),
                window(status, pool.utilization, pool.resets_at),
            )
        })
        .collect::<Vec<_>>();

    let windows = [
        (RateLimitWindowKind::FiveHour, FIVE_HOUR),
        (RateLimitWindowKind::SevenDay, SEVEN_DAY),
    ]
    .into_iter()
    .filter_map(|(kind, name)| {
        let is_primary = primary_kind == Some(kind);
        // The status only describes the most constrained window.
        let status = if is_primary {
            info.status
        } else {
            RateLimitStatus::Allowed
        };
        let (utilization, resets_at) = match info.unified_windows.get(name) {
            Some(window) => (window.utilization, window.resets_at),
            None if is_primary => (info.utilization, info.resets_at),
            None => return None,
        };
        Some((kind, window(status, utilization, resets_at)))
    })
    .collect::<Vec<_>>();

    (!windows.is_empty() || !pools.is_empty()).then_some((windows, pools))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(value: serde_json::Value) -> acp_v1::Meta {
        serde_json::from_value(json!({ CLAUDE_RATE_LIMIT_META_KEY: value })).unwrap()
    }

    #[test]
    fn test_applies_five_hour_and_weekly_windows() {
        let mut limits = RateLimits::default();

        assert!(limits.apply_meta(Some(&meta(json!({
            "status": "allowed",
            "resetsAt": 1_700_000_000,
            "rateLimitType": "five_hour",
            "utilization": 0.27,
        })))));
        assert!(limits.apply_meta(Some(&meta(json!({
            "status": "allowed_warning",
            "resetsAt": 1_700_500_000,
            "rateLimitType": "seven_day",
            "utilization": 0.91,
        })))));

        let five_hour = limits.five_hour.as_ref().unwrap();
        assert_eq!(five_hour.status, RateLimitStatus::Allowed);
        assert_eq!(five_hour.utilization, Some(0.27));
        assert_eq!(
            five_hour.resets_at,
            DateTime::from_timestamp(1_700_000_000, 0)
        );
        assert!(!five_hour.is_warning());

        let seven_day = limits.seven_day.as_ref().unwrap();
        assert_eq!(seven_day.status, RateLimitStatus::AllowedWarning);
        assert!(seven_day.is_warning());
    }

    #[test]
    fn test_reads_every_window_from_unified_windows() {
        let mut limits = RateLimits::default();

        assert!(limits.apply_meta(Some(&meta(json!({
            "status": "allowed",
            "resetsAt": 1_700_000_000,
            "rateLimitType": "five_hour",
            "overageStatus": "allowed",
            "isUsingOverage": false,
            "unifiedWindows": {
                "five_hour": { "utilization": 0.47, "resetsAt": 1_700_000_000 },
                "seven_day": { "utilization": 0.25, "resetsAt": 1_700_500_000 },
            },
        })))));

        let five_hour = limits.five_hour.as_ref().unwrap();
        assert_eq!(five_hour.status, RateLimitStatus::Allowed);
        assert_eq!(five_hour.utilization, Some(0.47));
        assert_eq!(
            five_hour.resets_at,
            DateTime::from_timestamp(1_700_000_000, 0)
        );

        let seven_day = limits.seven_day.as_ref().unwrap();
        assert_eq!(seven_day.utilization, Some(0.25));
        assert_eq!(
            seven_day.resets_at,
            DateTime::from_timestamp(1_700_500_000, 0)
        );
    }

    #[test]
    fn test_reads_other_windows_as_pools() {
        let mut limits = RateLimits::default();

        assert!(limits.apply_meta(Some(&meta(json!({
            "status": "allowed_warning",
            "rateLimitType": "seven_day_opus",
            "unifiedWindows": {
                "five_hour": { "utilization": 0.10, "resetsAt": 1_700_000_000 },
                "seven_day_opus": { "utilization": 0.84, "resetsAt": 1_700_500_000 },
                "seven_day_sonnet": { "utilization": 0.20, "resetsAt": 1_700_500_000 },
            },
        })))));

        // A pool is not mistaken for the plan's weekly window.
        assert_eq!(limits.seven_day, None);
        assert_eq!(limits.five_hour.as_ref().unwrap().utilization, Some(0.10));
        assert_eq!(
            limits.pools.keys().collect::<Vec<_>>(),
            ["seven_day_opus", "seven_day_sonnet"]
        );
        // The status belongs to the pool `rateLimitType` names, and to no other.
        let opus = &limits.pools["seven_day_opus"];
        assert_eq!(opus.status, RateLimitStatus::AllowedWarning);
        assert_eq!(opus.utilization, Some(0.84));
        assert_eq!(
            limits.pools["seven_day_sonnet"].status,
            RateLimitStatus::Allowed
        );
        assert_eq!(
            limits.five_hour.as_ref().unwrap().status,
            RateLimitStatus::Allowed
        );
    }

    #[test]
    fn test_primary_status_only_applies_to_its_window() {
        let mut limits = RateLimits::default();

        limits.apply_meta(Some(&meta(json!({
            "status": "allowed_warning",
            "rateLimitType": "seven_day",
            "unifiedWindows": {
                "five_hour": { "utilization": 0.1 },
                "seven_day": { "utilization": 0.75 },
            },
        }))));

        assert!(!limits.five_hour.as_ref().unwrap().is_warning());
        let seven_day = limits.seven_day.as_ref().unwrap();
        assert_eq!(seven_day.status, RateLimitStatus::AllowedWarning);
        assert!(seven_day.is_warning());
    }

    #[test]
    fn test_ignores_unrelated_or_malformed_meta() {
        let mut limits = RateLimits::default();

        assert!(!limits.apply_meta(None));
        assert!(!limits.apply_meta(Some(&acp_v1::Meta::new())));
        assert!(!limits.apply_meta(Some(&meta(json!({ "status": "nope" })))));
        assert!(!limits.apply_meta(Some(&meta(json!({
            "status": "allowed",
            "utilization": 0.5,
        })))));
        assert!(!limits.apply_meta(Some(&meta(json!({
            "status": "allowed",
            "rateLimitType": "overage",
            "utilization": 0.5,
        })))));
        assert!(limits.is_empty());
    }

    #[test]
    fn test_clamps_utilization_and_skips_unchanged_updates() {
        let mut limits = RateLimits::default();
        let update = meta(json!({
            "status": "rejected",
            "rateLimitType": "five_hour",
            "utilization": 1.4,
        }));

        assert!(limits.apply_meta(Some(&update)));
        assert!(!limits.apply_meta(Some(&update)));
        assert_eq!(limits.five_hour.as_ref().unwrap().utilization, Some(1.0));
        assert!(limits.five_hour.as_ref().unwrap().is_warning());
    }
}
