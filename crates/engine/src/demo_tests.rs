use crate::demo::{connect_demo_platforms, wanted};
use crate::state::{AccountView, ConnectorView, State};

fn off_state() -> State {
    let mut st = State::default();
    for key in ["twitch", "youtube", "kick", "facebook", "obs", "relay"] {
        st.connectors.insert(key.into(), ConnectorView::off());
    }
    st
}

#[test]
fn only_exactly_one_turns_the_demo_on() {
    assert!(wanted(Some("1")));
    for v in [None, Some(""), Some("0"), Some("true"), Some("yes"), Some("11")] {
        assert!(!wanted(v), "{v:?}");
    }
}

#[test]
fn the_demo_connects_the_three_alert_platforms_and_nothing_else() {
    let mut st = off_state();
    connect_demo_platforms(&mut st);
    for key in ["twitch", "youtube", "kick"] {
        let v = &st.connectors[key];
        assert_eq!(v.state, "connected", "{key}");
        assert!(v.account.as_ref().unwrap().name.starts_with("Demo"), "{key}");
        assert!(v.detail.as_deref().unwrap().contains("not a real account"), "{key}");
    }
    for key in ["facebook", "obs", "relay"] {
        assert_eq!(st.connectors[key], ConnectorView::off(), "{key} must stay off");
    }
}

#[test]
fn the_demo_never_replaces_a_real_account() {
    let mut st = off_state();
    let real = ConnectorView {
        state: "connected".into(),
        account: Some(AccountView { name: "Real".into(), avatar_url: None, login: "real".into(), url: None }),
        detail: None,
        last_event_at: Some(5),
    };
    st.connectors.insert("twitch".into(), real.clone());
    // Also a sign-in that needs attention is the person's own state, not "off".
    st.connectors.get_mut("kick").unwrap().state = "sign_in_needed".into();
    connect_demo_platforms(&mut st);
    assert_eq!(st.connectors["twitch"], real);
    assert_eq!(st.connectors["kick"].state, "sign_in_needed");
    assert_eq!(st.connectors["youtube"].state, "connected");
}
