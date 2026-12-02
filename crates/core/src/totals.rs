//! Channel totals: how many followers and paid subscribers a connected channel has right now
//! (the Counter widget, API.md `GET /channel-totals`).
//!
//! Platforms differ on what they give out, so every number carries how far to trust it: YouTube
//! rounds big subscriber counts and can hide them, Twitch only counts subscribers for Affiliates
//! and Partners, and Kick gives no follower total at all (Ferrocast then counts the follows it
//! sees, marked `since_connected`).

use serde::{Deserialize, Serialize};

use crate::event::Platform;

/// Which total. YouTube's subscribers are its "followers": the free audience.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TotalMetric {
    Followers,
    PaidSubs,
}

impl TotalMetric {
    pub const ALL: [TotalMetric; 2] = [TotalMetric::Followers, TotalMetric::PaidSubs];

    pub fn as_str(self) -> &'static str {
        match self {
            TotalMetric::Followers => "followers",
            TotalMetric::PaidSubs => "paid_subs",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "followers" => Some(TotalMetric::Followers),
            "paid_subs" => Some(TotalMetric::PaidSubs),
            _ => None,
        }
    }
}

/// Whether the number can be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TotalStatus {
    /// `value` is the count.
    Ok,
    /// The platform hides it (a YouTube channel that hides its subscriber count).
    Hidden,
    /// The platform doesn't give this number to this channel (`reason` says why).
    Unavailable,
    /// The last try failed; `value` (if any) is the last good number.
    Error,
}

/// What a platform said when asked for one total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TotalReading {
    Count {
        value: u64,
        /// The platform shortens it (YouTube keeps 3 digits above 1,000).
        rounded: bool,
    },
    Hidden,
    /// `reason`: `needs_affiliate`.
    Unavailable {
        reason: &'static str,
    },
}

/// One total as stored, served and pushed to overlays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelTotal {
    pub value: Option<u64>,
    pub status: TotalStatus,
    /// Why it isn't `ok` (`needs_affiliate`, `reconnect`, `hidden`, `failed`), for the editor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// YouTube shows 3 digits above 1,000.
    #[serde(default)]
    pub rounded: bool,
    /// Counted by Ferrocast from the follows and subs it saw, not read from the platform.
    #[serde(default)]
    pub since_connected: bool,
    /// When the platform last answered (Unix ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

impl ChannelTotal {
    pub fn count(value: u64, rounded: bool, now_ms: i64) -> Self {
        ChannelTotal {
            value: Some(value),
            status: TotalStatus::Ok,
            reason: None,
            rounded,
            since_connected: false,
            updated_at: Some(now_ms),
        }
    }

    /// A count Ferrocast keeps itself, from the events it saw.
    pub fn counted(value: u64, now_ms: i64) -> Self {
        ChannelTotal { since_connected: true, ..ChannelTotal::count(value, false, now_ms) }
    }

    /// Applies a platform's answer. A hidden or unavailable total drops the old number: showing
    /// a stale count the platform no longer gives out would be wrong.
    pub fn from_reading(reading: &TotalReading, now_ms: i64) -> Self {
        match reading {
            TotalReading::Count { value, rounded } => ChannelTotal::count(*value, *rounded, now_ms),
            TotalReading::Hidden => ChannelTotal {
                value: None,
                status: TotalStatus::Hidden,
                reason: Some("hidden".into()),
                rounded: false,
                since_connected: false,
                updated_at: Some(now_ms),
            },
            TotalReading::Unavailable { reason } => ChannelTotal {
                value: None,
                status: TotalStatus::Unavailable,
                reason: Some((*reason).into()),
                rounded: false,
                since_connected: false,
                updated_at: Some(now_ms),
            },
        }
    }

    /// The last try failed: the last good number stays, marked.
    pub fn failed(&self, reason: &str) -> Self {
        ChannelTotal { status: TotalStatus::Error, reason: Some(reason.into()), ..self.clone() }
    }

    /// A new follower or subscriber arrived between two polls. Only a number the platform gave
    /// (or Ferrocast counts) moves. `updated_at` is the platform's last answer, so a bump leaves it
    /// alone; a count Ferrocast keeps itself (`since_connected`) has no answers, so there it is when
    /// the count last moved.
    pub fn bumped(&self, by: u64, now_ms: i64) -> Option<Self> {
        let value = self.value?;
        if !matches!(self.status, TotalStatus::Ok | TotalStatus::Error) {
            return None;
        }
        let updated_at = if self.since_connected { Some(now_ms) } else { self.updated_at };
        Some(ChannelTotal { value: Some(value.saturating_add(by)), updated_at, ..self.clone() })
    }
}

/// Platforms that have totals, in the order the dashboard lists them.
pub const TOTAL_PLATFORMS: [Platform; 3] = [Platform::Twitch, Platform::Youtube, Platform::Kick];

/// Whether a platform can have this total at all (YouTube has no paid-sub count a channel can
/// read; Facebook, tips and Ferrocast itself have none).
pub fn has_total(platform: Platform, metric: TotalMetric) -> bool {
    matches!(
        (platform, metric),
        (Platform::Twitch, _) | (Platform::Youtube, TotalMetric::Followers) | (Platform::Kick, _)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bump_moves_only_a_real_number() {
        let t = ChannelTotal::count(10, false, 1);
        assert_eq!(t.bumped(1, 2).unwrap().value, Some(11));
        let err = t.failed("failed");
        assert_eq!(err.bumped(1, 2).unwrap().value, Some(11), "the last good number still moves");
        let hidden = ChannelTotal::from_reading(&TotalReading::Hidden, 1);
        assert!(hidden.bumped(1, 2).is_none());
        let na = ChannelTotal::from_reading(&TotalReading::Unavailable { reason: "needs_affiliate" }, 1);
        assert!(na.bumped(1, 2).is_none());
        assert_eq!(ChannelTotal::count(u64::MAX, false, 1).bumped(1, 2).unwrap().value, Some(u64::MAX));
    }

    #[test]
    fn a_bump_keeps_the_time_of_the_platforms_last_answer_but_a_counted_total_moves_it() {
        let polled = ChannelTotal::count(10, false, 100);
        assert_eq!(polled.bumped(1, 500).unwrap().updated_at, Some(100), "the platform did not answer at 500");
        let failed = polled.failed("failed");
        assert_eq!(failed.bumped(1, 500).unwrap().updated_at, Some(100));
        let counted = ChannelTotal::counted(3, 100);
        assert_eq!(counted.bumped(1, 500).unwrap().updated_at, Some(500));
    }

    #[test]
    fn readings_map_to_totals() {
        let t = ChannelTotal::from_reading(&TotalReading::Count { value: 4250, rounded: true }, 5);
        assert_eq!((t.value, t.status, t.rounded, t.since_connected), (Some(4250), TotalStatus::Ok, true, false));
        let h = ChannelTotal::from_reading(&TotalReading::Hidden, 5);
        assert_eq!((h.value, h.status), (None, TotalStatus::Hidden));
        let c = ChannelTotal::counted(3, 5);
        assert!(c.since_connected && c.value == Some(3));
    }

    #[test]
    fn which_platforms_have_which_totals() {
        assert!(has_total(Platform::Twitch, TotalMetric::PaidSubs));
        assert!(has_total(Platform::Youtube, TotalMetric::Followers));
        assert!(!has_total(Platform::Youtube, TotalMetric::PaidSubs));
        assert!(!has_total(Platform::Facebook, TotalMetric::Followers));
        assert_eq!(TotalMetric::parse("paid_subs"), Some(TotalMetric::PaidSubs));
        assert_eq!(TotalMetric::parse("x"), None);
    }
}
