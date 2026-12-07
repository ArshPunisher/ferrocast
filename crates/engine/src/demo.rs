//! A demo switch for developers: with `FERROCAST_DEMO=1` in a debug build, Twitch, YouTube and
//! Kick report as connected to a made-up channel, so screens that need a connected platform (the
//! Alerts page, its events and test alerts) can be looked at without real accounts.
//!
//! It only changes what the dashboard is told. No token is stored, no connector is registered, no
//! network call is made, and real sign-ins are left alone. Release builds do not contain the
//! switch at all.

use crate::state::{AccountView, ConnectorView, State};

/// Whether the environment asks for the demo: exactly `1`.
pub(crate) fn wanted(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Marks the three alert platforms as connected, unless the person really has them connected.
pub(crate) fn connect_demo_platforms(st: &mut State) {
    for (key, name) in [("twitch", "Demo on Twitch"), ("youtube", "Demo on YouTube"), ("kick", "Demo on Kick")] {
        let view = st.connectors.entry(key.into()).or_insert_with(ConnectorView::off);
        if view.state != "off" {
            continue;
        }
        view.state = "connected".into();
        view.detail = Some("Demo mode: not a real account.".into());
        view.account =
            Some(AccountView { name: name.into(), avatar_url: None, login: "ferrocast_demo".into(), url: None });
    }
}

/// Called once when the engine loads its state. Only debug builds ever act on the variable.
pub(crate) fn apply_from_env(st: &mut State) {
    #[cfg(debug_assertions)]
    if wanted(std::env::var("FERROCAST_DEMO").ok().as_deref()) {
        tracing::warn!(
            "FERROCAST_DEMO=1: Twitch, YouTube and Kick are shown as connected (demo only, no real account)"
        );
        connect_demo_platforms(st);
    }
    #[cfg(not(debug_assertions))]
    let _ = st;
}
