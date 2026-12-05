//! The last channel totals read from each platform (Counter widget), so the number is there at start.

use ferrocast_core::event::Platform;
use ferrocast_core::totals::{ChannelTotal, TotalMetric, TotalStatus};
use rusqlite::params;

use crate::Store;
use crate::error::Result;

fn platform_key(p: Platform) -> String {
    serde_json::to_value(p).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

fn parse_platform(s: &str) -> Option<Platform> {
    serde_json::from_value(serde_json::Value::String(s.into())).ok()
}

fn status_key(s: TotalStatus) -> &'static str {
    match s {
        TotalStatus::Ok => "ok",
        TotalStatus::Hidden => "hidden",
        TotalStatus::Unavailable => "unavailable",
        TotalStatus::Error => "error",
    }
}

fn parse_status(s: &str) -> Option<TotalStatus> {
    match s {
        "ok" => Some(TotalStatus::Ok),
        "hidden" => Some(TotalStatus::Hidden),
        "unavailable" => Some(TotalStatus::Unavailable),
        "error" => Some(TotalStatus::Error),
        _ => None,
    }
}

/// Every stored total. A row that no longer parses (a platform or metric this build doesn't know)
/// is skipped rather than failing the start.
pub fn list(store: &Store) -> Result<Vec<(Platform, TotalMetric, ChannelTotal)>> {
    store.read(|c| {
        let mut st = c.prepare(
            "SELECT platform, metric, value, status, reason, rounded, since_connected, updated_at
             FROM channel_totals",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<i64>>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (platform, metric, value, status, reason, rounded, since, updated_at) = row?;
            let (Some(platform), Some(metric), Some(status)) =
                (parse_platform(&platform), TotalMetric::parse(&metric), parse_status(&status))
            else {
                continue;
            };
            out.push((
                platform,
                metric,
                ChannelTotal {
                    value: value.and_then(|v| u64::try_from(v).ok()),
                    status,
                    reason,
                    rounded: rounded != 0,
                    since_connected: since != 0,
                    updated_at,
                },
            ));
        }
        Ok(out)
    })
}

pub fn save(store: &Store, platform: Platform, metric: TotalMetric, total: &ChannelTotal) -> Result<()> {
    store.write(|tx| {
        tx.execute(
            "INSERT INTO channel_totals(platform, metric, value, status, reason, rounded, since_connected, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(platform, metric) DO UPDATE SET
               value = excluded.value, status = excluded.status, reason = excluded.reason,
               rounded = excluded.rounded, since_connected = excluded.since_connected,
               updated_at = excluded.updated_at",
            params![
                platform_key(platform),
                metric.as_str(),
                total.value.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                status_key(total.status),
                total.reason,
                i64::from(total.rounded),
                i64::from(total.since_connected),
                total.updated_at,
            ],
        )?;
        Ok(())
    })
}

/// Forgets a platform's totals (its account was disconnected).
pub fn delete_platform(store: &Store, platform: Platform) -> Result<()> {
    store.write(|tx| {
        tx.execute("DELETE FROM channel_totals WHERE platform = ?1", [platform_key(platform)])?;
        Ok(())
    })
}

/// Saves a signed-in account. When another account of that platform was signed in before, the
/// platform's totals are the old channel's, so they go in the same transaction. Answers whether
/// totals were dropped.
pub fn save_account_dropping_other_totals(store: &Store, a: &crate::repo::settings::Account) -> Result<bool> {
    let scopes = serde_json::to_string(&a.scopes)?;
    store.write(|tx| {
        let before: Option<String> =
            tx.query_row("SELECT user_id FROM accounts WHERE platform = ?1", [&a.platform], |r| r.get(0)).ok();
        let other = before.is_some_and(|u| u != a.user_id);
        if other {
            tx.execute("DELETE FROM channel_totals WHERE platform = ?1", [&a.platform])?;
        }
        tx.execute(
            "INSERT INTO accounts(platform, user_id, login, display_name, avatar_url, scopes, connected_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(platform) DO UPDATE SET user_id = excluded.user_id, login = excluded.login,
               display_name = excluded.display_name, avatar_url = excluded.avatar_url, scopes = excluded.scopes,
               connected_at = excluded.connected_at",
            params![a.platform, a.user_id, a.login, a.display_name, a.avatar_url, scopes, a.connected_at],
        )?;
        Ok(other)
    })
}

/// Removes a disconnected account and its totals in one transaction: a total can't outlive its
/// account (or the account go while its totals stay) if the app stops between the two.
pub fn remove_account_and_totals(store: &Store, platform: Platform) -> Result<bool> {
    let key = platform_key(platform);
    store.write(|tx| {
        tx.execute("DELETE FROM channel_totals WHERE platform = ?1", [&key])?;
        Ok(tx.execute("DELETE FROM accounts WHERE platform = ?1", [&key])? > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_round_trip_update_in_place_and_are_forgotten_per_platform() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(list(&store).unwrap().is_empty());

        let yt = ChannelTotal::count(4250, true, 10);
        save(&store, Platform::Youtube, TotalMetric::Followers, &yt).unwrap();
        save(&store, Platform::Kick, TotalMetric::Followers, &ChannelTotal::counted(3, 11)).unwrap();
        let hidden = ChannelTotal::from_reading(&ferrocast_core::totals::TotalReading::Hidden, 12);
        save(&store, Platform::Twitch, TotalMetric::PaidSubs, &hidden).unwrap();

        let mut rows = list(&store).unwrap();
        rows.sort_by_key(|(_, m, t)| (*m, t.updated_at));
        assert_eq!(rows.len(), 3);
        assert!(rows.contains(&(Platform::Youtube, TotalMetric::Followers, yt.clone())));
        assert!(rows.contains(&(Platform::Kick, TotalMetric::Followers, ChannelTotal::counted(3, 11))));
        assert!(rows.contains(&(Platform::Twitch, TotalMetric::PaidSubs, hidden)));

        // Saving again replaces the row, not adds one.
        let newer = ChannelTotal::count(4260, true, 20);
        save(&store, Platform::Youtube, TotalMetric::Followers, &newer).unwrap();
        let rows = list(&store).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.contains(&(Platform::Youtube, TotalMetric::Followers, newer)));

        delete_platform(&store, Platform::Youtube).unwrap();
        let rows = list(&store).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(p, ..)| *p != Platform::Youtube));
    }

    #[test]
    fn a_disconnect_removes_the_account_and_its_totals_together_and_only_that_platforms() {
        use crate::repo::settings::{Account, accounts, save_account};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = |p: &str| Account {
            platform: p.into(),
            user_id: "1".into(),
            login: "l".into(),
            display_name: "L".into(),
            avatar_url: None,
            scopes: vec![],
            connected_at: 0,
        };
        save_account(&store, &account("kick")).unwrap();
        save_account(&store, &account("twitch")).unwrap();
        save(&store, Platform::Kick, TotalMetric::Followers, &ChannelTotal::counted(3, 1)).unwrap();
        save(&store, Platform::Kick, TotalMetric::PaidSubs, &ChannelTotal::count(9, false, 1)).unwrap();
        save(&store, Platform::Twitch, TotalMetric::Followers, &ChannelTotal::count(5, false, 1)).unwrap();

        assert!(remove_account_and_totals(&store, Platform::Kick).unwrap());
        assert_eq!(accounts(&store).unwrap().iter().map(|a| a.platform.as_str()).collect::<Vec<_>>(), ["twitch"]);
        let rows = list(&store).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, Platform::Twitch);
        // Nothing to remove the second time, and still no error.
        assert!(!remove_account_and_totals(&store, Platform::Kick).unwrap());
    }

    #[test]
    fn signing_in_another_account_drops_that_platforms_old_totals_but_the_same_account_keeps_them() {
        use crate::repo::settings::{Account, save_account};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = |p: &str, id: &str| Account {
            platform: p.into(),
            user_id: id.into(),
            login: "l".into(),
            display_name: "L".into(),
            avatar_url: None,
            scopes: vec![],
            connected_at: 0,
        };
        // The first sign-in has nothing to drop.
        assert!(!save_account_dropping_other_totals(&store, &account("twitch", "A")).unwrap());
        save_account(&store, &account("kick", "K")).unwrap();
        save(&store, Platform::Twitch, TotalMetric::Followers, &ChannelTotal::count(500, false, 1)).unwrap();
        save(&store, Platform::Kick, TotalMetric::Followers, &ChannelTotal::counted(3, 1)).unwrap();
        // The same account signing in again keeps its numbers.
        assert!(!save_account_dropping_other_totals(&store, &account("twitch", "A")).unwrap());
        assert_eq!(list(&store).unwrap().len(), 2);
        // Another account takes the platform: its totals are not A's; Kick's stay.
        assert!(save_account_dropping_other_totals(&store, &account("twitch", "B")).unwrap());
        let rows = list(&store).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, Platform::Kick);
    }

    #[test]
    fn a_row_this_build_does_not_know_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO channel_totals(platform, metric, value, status) VALUES ('mars', 'followers', 1, 'ok')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(list(&store).unwrap().is_empty());
    }
}
