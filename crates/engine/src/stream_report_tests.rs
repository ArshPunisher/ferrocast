//! Comprehensive tests for opt-in stream reports:
//! - Session kinds (`ferrocast`, `obs`, upgrade `obs` -> `ferrocast`)
//! - Destination drops/restarts accumulating `sent`, `dropped`, `reconnects`, `errors`
//! - Failed starts and `< 30 s` quick-test filtering
//! - Engine counter resets mid-stream (`engine_restarts`, positive deltas)
//! - Checkpoint write, unclean crash recovery, and crash between removing checkpoint & queueing
//! - Opt-in state machine (`unset` newest-1, `asked`, `on` with old `report_id`, `off` during upload,
//!   forget retry across restart, damaged choice fail-closed)
//! - Upload statuses (`201`, `400`, `413`, `401`, `429` with `Retry-After`, `503`), 14-day TTL, 10 cap
//! - Debug build non-local send block & real `ferrocast_relay` round-trip validation
//! - Privacy & field contract validation (32 keys, closed lists, 8 KB cap, 64-char GPU cleaning,
//!   zero secret leakage in body, files, or logs).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::post;
use ferrocast_core::event::{Event, EventKind, Millis, Platform};
use ferrocast_golive::probe::Service;
use ferrocast_golive::{ErrorCode, Health, PushState, PushTelemetry};
use ferrocast_secrets::{MemorySecrets, Secrets};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::stream_report::CloseKind;
use crate::stream_report::body::{
    ChoiceState, DestPlatform, EndReason, GpuVendor, ReportDestination, SessionVia, SystemProfile, clean_gpu_name,
    round_minutes,
};
use crate::stream_report::store::{
    ChoiceLoad, ChoiceRecord, StoredReport, day_from_ms, load_choice, load_queue, save_choice, save_queue,
    stream_reports_dir, take_checkpoint,
};
use crate::stream_report::upload::{is_loopback_url, sending_allowed_with};
use crate::studio_host::{PreviewRect, StudioAct, StudioHost, StudioSettings, StudioStatus};
use crate::{Engine, PlatformApps, now};

// ── Test helpers ──────────────────────────────────────────────────────────────────────────────

fn test_sys_profile() -> SystemProfile {
    SystemProfile {
        version: "4.5.0".into(),
        os: "macos".into(),
        os_version: Some("15.2".into()),
        arch: "aarch64".into(),
        cpu_cores: Some(10),
        memory_gb: Some(16),
        gpu: Some("Apple M4".into()),
        gpu_vendor: Some(GpuVendor::Apple),
    }
}

async fn test_engine(relay_url: Option<String>) -> (Engine, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let apps = PlatformApps { relay_url, ..Default::default() };
    let e = Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), apps).await.unwrap();
    e.start_golive(0).await;
    e.set_stream_report_system_for_test(test_sys_profile());
    e.set_stream_report_dev_send_for_test(Some(Some("1")));
    (e, dir)
}

#[derive(Debug, Default)]
struct HostScript {
    settings: StudioSettings,
    stats_seq: VecDeque<Value>,
    fail_stream_start: bool,
    direct_seq: VecDeque<Value>,
}

#[derive(Debug)]
struct FakeReportHost(Mutex<HostScript>);

impl FakeReportHost {
    fn new(settings: StudioSettings, stats_seq: Vec<Value>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(HostScript {
            settings,
            stats_seq: VecDeque::from(stats_seq),
            fail_stream_start: false,
            direct_seq: VecDeque::new(),
        })))
    }
}

#[async_trait::async_trait]
impl StudioHost for FakeReportHost {
    async fn status(&self) -> StudioStatus {
        StudioStatus { available: true, running: true, ..Default::default() }
    }
    async fn start(&self) -> Result<StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<StudioStatus, String> {
        Ok(StudioStatus::default())
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn options(&self, _kind: String) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn preview(&self, _rect: Option<PreviewRect>) -> Result<(), String> {
        Ok(())
    }
    async fn defaults(&self, _kind: String) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn act(&self, _act: StudioAct) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn settings(&self) -> StudioSettings {
        self.0.lock().unwrap().settings.clone()
    }
    async fn set_settings(&self, _s: StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        let mut g = self.0.lock().unwrap();
        if g.stats_seq.len() > 1 {
            Ok(g.stats_seq.pop_front().unwrap())
        } else {
            Ok(g.stats_seq.front().cloned().unwrap_or(Value::Null))
        }
    }
    async fn direct_start(&self, _id: String, _url: String, _key: String, _simulcast: bool) -> Result<(), String> {
        Ok(())
    }
    async fn direct_stop(&self, _id: String) -> Result<(), String> {
        Ok(())
    }
    async fn direct_stats(&self, _id: String) -> Result<Value, String> {
        let mut g = self.0.lock().unwrap();
        if g.direct_seq.len() > 1 {
            Ok(g.direct_seq.pop_front().unwrap())
        } else {
            Ok(g.direct_seq.front().cloned().unwrap_or(Value::Null))
        }
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn record_pause(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
    async fn monitoring(&self) -> Result<Value, String> {
        Ok(json!({ "devices": [] }))
    }
    async fn stream_start(&self, _s: String, _k: String, _t: Vec<(u32, u32, u32)>) -> Result<Value, String> {
        if self.0.lock().unwrap().fail_stream_start {
            Err("SECRET_RAW_ERROR_START_FAIL: hw encoder init failed on /Users/alice/obs".into())
        } else {
            Ok(json!({ "active": true }))
        }
    }
    async fn stream_stop(&self) -> Result<(), String> {
        Ok(())
    }
    async fn stream_stats(&self) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn import_obs(&self, _id: String) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn obs_collections(&self) -> Result<Value, String> {
        Ok(json!([]))
    }
}

/// Exact mirror of `crates/relay/src/stream_reports/mod.rs` contract validation rules.
fn assert_matches_server_contract(raw_json: &str) {
    assert!(raw_json.len() <= 8 * 1024, "body exceeds 8 KB: {} bytes", raw_json.len());
    let val: Value = serde_json::from_str(raw_json).expect("valid json");
    let obj = val.as_object().expect("top json object");

    const TOP_KEYS: [&str; 32] = [
        "schema",
        "report_id",
        "reporter",
        "version",
        "os",
        "os_version",
        "arch",
        "cpu_cores",
        "memory_gb",
        "gpu",
        "gpu_vendor",
        "via",
        "age_days",
        "minutes",
        "end",
        "width",
        "height",
        "fps",
        "vertical",
        "encoder",
        "codec",
        "frames",
        "late",
        "skipped",
        "engine_restarts",
        "source_restarts",
        "cpu_avg",
        "cpu_peak",
        "gpu_avg",
        "gpu_peak",
        "memory_peak_mb",
        "destinations",
    ];
    for k in obj.keys() {
        assert!(TOP_KEYS.contains(&k.as_str()), "unexpected top key '{k}'");
    }

    assert_eq!(obj.get("schema").and_then(Value::as_i64), Some(1));
    let is_hex32 = |s: &str| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    assert!(obj.get("report_id").and_then(Value::as_str).is_some_and(is_hex32));
    assert!(obj.get("reporter").and_then(Value::as_str).is_some_and(is_hex32));
    assert!(["macos", "windows", "linux"].contains(&obj["os"].as_str().unwrap()));
    assert!(["aarch64", "x86_64"].contains(&obj["arch"].as_str().unwrap()));
    assert!(["ferrocast", "obs"].contains(&obj["via"].as_str().unwrap()));
    assert!(["normal", "failed_start", "unclean"].contains(&obj["end"].as_str().unwrap()));
    assert!((0..=14).contains(&obj["age_days"].as_i64().unwrap()));
    assert!((0..=43_200).contains(&obj["minutes"].as_i64().unwrap()));

    if let Some(gpu) = obj.get("gpu").and_then(Value::as_str) {
        assert!(!gpu.trim().is_empty() && gpu.chars().count() <= 64);
        assert!(!gpu.chars().any(char::is_control));
    }
    if let Some(v) = obj.get("gpu_vendor").and_then(Value::as_str) {
        assert!(["apple", "nvidia", "amd", "intel", "other", "software"].contains(&v));
    }
    for (k, lo, hi) in [
        ("cpu_cores", 1i64, 1024i64),
        ("memory_gb", 1, 16_384),
        ("width", 1, 16_384),
        ("height", 1, 16_384),
        ("fps", 1, 1_000),
        ("frames", 0, 1_000_000_000),
        ("late", 0, 1_000_000_000),
        ("skipped", 0, 1_000_000_000),
        ("engine_restarts", 0, 10_000),
        ("source_restarts", 0, 100_000),
        ("cpu_avg", 0, 100),
        ("cpu_peak", 0, 100),
        ("gpu_avg", 0, 100),
        ("gpu_peak", 0, 100),
        ("memory_peak_mb", 1, 16_777_216),
    ] {
        if let Some(n) = obj.get(k) {
            let v = n.as_i64().unwrap_or_else(|| panic!("{k} not int: {n}"));
            assert!((lo..=hi).contains(&v), "{k}={v} out of {lo}..={hi}");
        }
    }

    const DEST_KEYS: [&str; 8] =
        ["platform", "reached", "sent", "dropped", "reconnects", "kbps_avg", "result", "errors"];
    const DEST_ERRORS: [&str; 10] = [
        "network_lost",
        "connect_failed",
        "timeout",
        "dns",
        "tls",
        "refused_key",
        "refused_other",
        "server_closed",
        "slow_upload",
        "other",
    ];
    let dests = obj["destinations"].as_array().expect("destinations array");
    assert!(dests.len() <= 8);
    for d in dests {
        let dobj = d.as_object().expect("dest object");
        for dk in dobj.keys() {
            assert!(DEST_KEYS.contains(&dk.as_str()), "unexpected dest key '{dk}'");
        }
        assert!(["twitch", "youtube", "kick", "custom"].contains(&dobj["platform"].as_str().unwrap()));
        if let Some(r) = dobj.get("result").and_then(Value::as_str) {
            assert!(["ok", "gave_up", "refused"].contains(&r));
        }
        if let Some(errs) = dobj.get("errors").and_then(Value::as_array) {
            assert!(errs.len() <= 8);
            for e in errs {
                assert!(DEST_ERRORS.contains(&e.as_str().unwrap()));
            }
        }
    }
}

#[derive(Default)]
struct FakeRelayState {
    upload_statuses: VecDeque<(u16, Option<u64>)>,
    forget_statuses: VecDeque<u16>,
    uploads: Vec<Value>,
    forgets: Vec<Value>,
    ops: Vec<&'static str>,
    stall_first_upload: Option<(Arc<Notify>, Arc<Notify>)>,
}

async fn start_fake_relay(st: Arc<Mutex<FakeRelayState>>) -> String {
    let app = axum::Router::new()
        .route("/v1/installs", post(|| async { Json(json!({ "install_id": "inst1", "install_secret": "sec1" })) }))
        .route(
            "/v1/stream-reports",
            post(|State(s): State<Arc<Mutex<FakeRelayState>>>, body: axum::body::Bytes| async move {
                let barrier = {
                    let mut g = s.lock().unwrap();
                    g.stall_first_upload.take()
                };
                if let Some((entered, release)) = barrier {
                    entered.notify_one();
                    release.notified().await;
                }
                let mut g = s.lock().unwrap();
                g.ops.push("upload");
                if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                    g.uploads.push(v);
                }
                let (code, retry_after) = g.upload_statuses.pop_front().unwrap_or((201, None));
                let status = StatusCode::from_u16(code).unwrap();
                let mut headers = HeaderMap::new();
                if let Some(secs) = retry_after {
                    headers.insert(header::RETRY_AFTER, HeaderValue::from_str(&secs.to_string()).unwrap());
                }
                (status, headers, Json(json!({ "ok": code == 201 })))
            }),
        )
        .route(
            "/v1/stream-reports/forget",
            post(|State(s): State<Arc<Mutex<FakeRelayState>>>, body: axum::body::Bytes| async move {
                let mut g = s.lock().unwrap();
                g.ops.push("forget");
                if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                    g.forgets.push(v);
                }
                let code = g.forget_statuses.pop_front().unwrap_or(204);
                StatusCode::from_u16(code).unwrap()
            }),
        )
        .with_state(st);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    base
}

// ── Tests ─────────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn session_kinds_obs_and_upgrade_from_obs_to_ferrocast() {
    let (e, _dir) = test_engine(None).await;

    // 1) Pure `obs` session via StreamOnline -> StreamOffline (past 30 s) omits picture/frame fields.
    e.submit(Event::live(
        Platform::Twitch,
        None,
        Millis(1000),
        EventKind::StreamOnline { title: Some("SECRET_OBS_TITLE_11".into()) },
    ))
    .await
    .unwrap();
    for _ in 0..1_500 {
        if e.stream_report_has_active_session_for_test() && e.state().live.get(&Platform::Twitch) == Some(&true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(e.stream_report_has_active_session_for_test(), "obs session did not open");
    // Never ask while streaming.
    assert!(!e.stream_reports_state().await.ask);
    e.add_stream_report_duration_for_test(Duration::from_secs(120));
    e.submit(Event::live(Platform::Twitch, None, Millis(2000), EventKind::StreamOffline)).await.unwrap();
    for _ in 0..1_500 {
        if !e.stream_report_has_active_session_for_test() && e.stream_reports_state().await.report.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let st = e.stream_reports_state().await;
    assert!(st.report.is_some(), "expected obs report after offline: {st:?}");
    assert!(st.ask, "first report should trigger ask once not streaming: {st:?}");
    let rep_obs = st.report.unwrap();
    assert_matches_server_contract(&rep_obs.text);
    let obs_json: Value = serde_json::from_str(&rep_obs.text).unwrap();
    assert_eq!(obs_json["via"], "obs");
    assert_eq!(obs_json["minutes"], 2);
    assert!(obs_json.get("frames").is_none(), "obs must omit frame fields: {obs_json}");
    assert!(obs_json.get("width").is_none(), "obs must omit picture fields: {obs_json}");
    assert_eq!(obs_json["destinations"], json!([{ "platform": "twitch" }]));

    // 2) Session starting as `obs`, then upgrading to `ferrocast`: preserves report_id, keeps one report,
    //    adds picture/frame fields, and StreamOffline does NOT close the upgraded ferrocast session.
    let host = FakeReportHost::new(
        StudioSettings { width: 1920, height: 1080, fps: 60, encoder: "hardware".into(), ..Default::default() },
        vec![
            json!({ "engine": { "frames": 100, "lagged": 0, "skipped": 0, "restarts": 0, "cpu": 10.0, "memory_mb": 400 } }),
            json!({ "engine": { "frames": 400, "lagged": 4, "skipped": 1, "restarts": 0, "cpu": 20.0, "gpu_pct": 30.0, "memory_mb": 500 } }),
        ],
    );
    e.set_studio_host(host);
    e.set_studio_live(true);
    e.submit(Event::live(Platform::Twitch, None, Millis(3000), EventKind::StreamOnline { title: None })).await.unwrap();
    for _ in 0..1_500 {
        if e.stream_report_is_streaming() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    e.stream_report_golive_open();
    e.sample_stream_report_for_test(true).await;
    e.sample_stream_report_for_test(true).await;
    e.add_stream_report_duration_for_test(Duration::from_secs(60 * 95));

    // Platform offline event must NOT close an upgraded ferrocast session!
    e.submit(Event::live(Platform::Twitch, None, Millis(4000), EventKind::StreamOffline)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(e.stream_report_is_streaming(), "StreamOffline must not close active ferrocast session");

    let h_ok = Health { state: PushState::Live, kbps: 6000, dropped: 5, sent: 0, link: None, via: None, since_ms: 0 };
    let telem = PushTelemetry { reached: true, sent: 5000, dropped: 5, reconnects: 0, errors: vec![] };
    e.stream_report_golive_dest_retire("twitch", 1, Service::Twitch, &telem, &h_ok);
    e.stream_report_close(CloseKind::GoliveNormal).await;

    let upgraded = e.stream_reports_state().await.report.unwrap();
    assert_matches_server_contract(&upgraded.text);
    let uj: Value = serde_json::from_str(&upgraded.text).unwrap();
    assert_eq!(uj["via"], "ferrocast");
    assert_eq!(uj["minutes"], 95);
    assert_eq!(uj["frames"], 300);
    assert_eq!(uj["late"], 4);
    assert_eq!(uj["skipped"], 1);
    assert_eq!(uj["width"], 1920);
    assert_eq!(uj["height"], 1080);
    assert_eq!(uj["fps"], 60);
    assert_eq!(uj["vertical"], false);
    assert_eq!(uj["destinations"][0]["sent"], 5000);
    assert_eq!(uj["destinations"][0]["result"], "ok");
}

#[tokio::test]
async fn destination_drops_and_returns_and_under_30s_and_failed_start_rules() {
    let (e, _dir) = test_engine(None).await;

    // 1) Quick test < 30 s where every destination reached cleanly with 0 errors: NOT reported.
    e.stream_report_golive_open();
    let h_live = Health { state: PushState::Live, kbps: 5000, dropped: 0, sent: 0, link: None, via: None, since_ms: 0 };
    e.stream_report_golive_dest_retire(
        "twitch",
        2,
        Service::Twitch,
        &PushTelemetry { reached: true, sent: 300, dropped: 0, reconnects: 0, errors: vec![] },
        &h_live,
    );
    e.stream_report_close(CloseKind::GoliveNormal).await;
    assert!(e.stream_reports_state().await.report.is_none(), "clean <30s stream must not be reported");

    // 2) Under 30 s WITH an error IS reported (dropped and returned).
    e.stream_report_golive_open();
    let h_paused = Health {
        state: PushState::Paused { until_ms: 1000, reason: "upload".into() },
        kbps: 0,
        dropped: 12,
        sent: 0,
        link: None,
        via: None,
        since_ms: 0,
    };
    e.stream_report_golive_dest_retire(
        "twitch",
        3,
        Service::Twitch,
        &PushTelemetry { reached: true, sent: 1000, dropped: 12, reconnects: 2, errors: vec![ErrorCode::NetworkLost] },
        &h_paused,
    );
    // Destination returns on a second forwarder run during the same stream: totals must add up!
    e.stream_report_golive_dest_retire(
        "twitch",
        4,
        Service::Twitch,
        &PushTelemetry { reached: true, sent: 2500, dropped: 3, reconnects: 1, errors: vec![ErrorCode::SlowUpload] },
        &h_live,
    );
    e.stream_report_close(CloseKind::GoliveNormal).await;

    let st = e.stream_reports_state().await;
    let rep = st.report.expect("<30s stream with error/reconnect must be reported");
    assert_matches_server_contract(&rep.text);
    let v: Value = serde_json::from_str(&rep.text).unwrap();
    let d = &v["destinations"][0];
    assert_eq!(d["reached"], true);
    assert_eq!(d["sent"], 3500);
    assert_eq!(d["dropped"], 15);
    assert_eq!(d["reconnects"], 3);
    assert_eq!(d["result"], "ok");
    assert_eq!(d["errors"], json!(["network_lost", "slow_upload"]));

    // 3) Failed start (< 30 s, refused key): reported with `end: "failed_start"` and `result: "refused"`.
    e.stream_report_golive_open();
    e.stream_report_golive_dest_blocked("kick", Service::Kick, ErrorCode::RefusedKey, true);
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let rep_fail = e.stream_reports_state().await.report.unwrap();
    assert_matches_server_contract(&rep_fail.text);
    let jf: Value = serde_json::from_str(&rep_fail.text).unwrap();
    assert_eq!(jf["end"], "failed_start");
    assert_eq!(jf["destinations"][0]["result"], "refused");
    assert_eq!(jf["destinations"][0]["errors"], json!(["refused_key"]));

    // 4) Studio `stream_start` failure when a destination is enabled also records `end: "failed_start"`.
    let dir_ss = e.golive_data_dir().unwrap();
    let ffmpeg_p = crate::ffmpeg_get::tools_path(&dir_ss);
    std::fs::create_dir_all(ffmpeg_p.parent().unwrap()).unwrap();
    std::fs::write(&ffmpeg_p, b"").unwrap();
    let fail_host = FakeReportHost::new(StudioSettings::default(), vec![]);
    fail_host.0.lock().unwrap().fail_stream_start = true;
    e.set_studio_host(fail_host);
    e.add_golive_destination("Custom", "rtmp://127.0.0.1:19999/app", "k", crate::golive::Canvas::Main).await.unwrap();
    assert!(e.studio_stream(true).await.is_err());
    let rep_studio_fail = e.stream_reports_state().await.report.unwrap();
    assert_ne!(rep_studio_fail.id, rep_fail.id);
    assert_matches_server_contract(&rep_studio_fail.text);
    let jsf: Value = serde_json::from_str(&rep_studio_fail.text).unwrap();
    assert_eq!(jsf["end"], "failed_start");
}

#[tokio::test]
async fn engine_restart_mid_stream_accumulates_non_negative_deltas() {
    let host = FakeReportHost::new(
        StudioSettings { width: 1080, height: 1920, fps: 60, encoder: "software".into(), ..Default::default() },
        vec![
            json!({ "engine": { "frames": 1000, "lagged": 5, "skipped": 2, "restarts": 1, "cpu": 25.0, "memory_mb": 600 } }),
        ],
    );
    let (e, _dir) = test_engine(None).await;
    e.set_studio_host(host.clone());
    e.set_studio_live(true);
    e.stream_report_golive_open();
    // Baseline sample T0
    e.sample_stream_report_for_test(true).await;

    // Step T1 before crash/restart: +300 frames, +1 late, +0 skipped, +1 source restart
    host.0.lock().unwrap().stats_seq = VecDeque::from([json!({
        "engine": { "frames": 1300, "lagged": 6, "skipped": 2, "restarts": 2, "cpu": 45.0, "gpu_pct": 80.0, "memory_mb": 850 }
    })]);
    e.sample_stream_report_for_test(true).await;

    // Step T2 AFTER engine restarted mid-stream: counters reset to 0 and ran 200 frames, 3 late, 4 skipped, 1 restart
    host.0.lock().unwrap().stats_seq = VecDeque::from([json!({
        "engine": { "frames": 200, "lagged": 3, "skipped": 4, "restarts": 1, "cpu": 50.0, "gpu_pct": 40.0, "memory_mb": 700 }
    })]);
    e.sample_stream_report_for_test(true).await;

    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;

    let rep = e.stream_reports_state().await.report.unwrap();
    assert_matches_server_contract(&rep.text);
    let v: Value = serde_json::from_str(&rep.text).unwrap();
    // 300 (pre-restart) + 200 (post-restart) = 500; skipped: 0 (delta before restart) + 4 (after reset) = 4? Wait: T0 had skipped=2 baseline, T1 skipped=2 (+0), T2 skipped=4 after reset (+4) = 4!
    assert_eq!(v["frames"], 500);
    assert_eq!(v["late"], 4);
    assert_eq!(v["skipped"], 4);
    assert_eq!(v["source_restarts"], 2);
    assert_eq!(v["engine_restarts"], 1);
    assert_eq!(v["vertical"], true);
    assert_eq!(v["encoder"], "software");
    assert_eq!(v["cpu_peak"], 50);
    // Closing sample reads T2 once more (`80, 40, 40` -> avg 53).
    assert_eq!(v["gpu_avg"], 53);
    assert_eq!(v["gpu_peak"], 80);
    assert_eq!(v["memory_peak_mb"], 850);
}

#[tokio::test]
async fn checkpoint_recovery_and_crash_between_removing_checkpoint_and_queueing() {
    let dir = tempfile::tempdir().unwrap();
    let e1 = Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), PlatformApps::default()).await.unwrap();
    e1.set_stream_report_system_for_test(test_sys_profile());
    let live_rx = e1.subscribe_live();

    // Start session and write checkpoint with one id, then "crash" (drop without close).
    e1.stream_report_golive_open();
    e1.add_stream_report_duration_for_test(Duration::from_secs(300));
    e1.write_stream_report_checkpoint_for_test().await;
    let sr_dir = stream_reports_dir(dir.path());
    assert!(sr_dir.join("checkpoint.json").exists());
    let saved_id = e1.stream_reports_state().await.report;
    assert!(saved_id.is_none());
    e1.stop_stream_report_sampler_for_test().await;
    drop(e1);

    // Next start recovers checkpoint as `unclean` with `ask: true` live frame.
    let e2 = Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), PlatformApps::default()).await.unwrap();
    let mut live_rx2 = e2.subscribe_live();
    e2.stream_report_startup().await;
    assert!(!sr_dir.join("checkpoint.json").exists(), "checkpoint must be removed during recovery");
    let st = e2.stream_reports_state().await;
    assert!(st.ask);
    let rec = st.report.unwrap();
    assert_matches_server_contract(&rec.text);
    let rj: Value = serde_json::from_str(&rec.text).unwrap();
    assert_eq!(rj["end"], "unclean");
    assert_eq!(rj["minutes"], 5);

    let frame = tokio::time::timeout(Duration::from_secs(2), live_rx2.recv()).await.unwrap().unwrap();
    let fv: Value = serde_json::from_str(&frame.text).unwrap();
    assert_eq!(fv["type"], "stream_reports");
    assert_eq!(fv["data"]["ask"], true);
    drop(live_rx);

    // Crash window simulation: take_checkpoint removes checkpoint BEFORE queueing; if process dies right
    // then, restart MUST NOT generate either `unclean` or duplicate `normal`+`unclean`.
    e2.stream_report_golive_open();
    e2.add_stream_report_duration_for_test(Duration::from_secs(45));
    e2.write_stream_report_checkpoint_for_test().await;
    e2.stop_stream_report_sampler_for_test().await;
    let cp = take_checkpoint(&sr_dir);
    assert!(cp.is_some());
    assert!(!sr_dir.join("checkpoint.json").exists());
    let crashed_report_id = cp.unwrap().snap.report_id;
    drop(e2);

    let e3 = Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), PlatformApps::default()).await.unwrap();
    e3.stream_report_startup().await;
    let after = e3.stream_reports_state().await;
    assert_ne!(after.report.as_ref().map(|r| r.id.as_str()), Some(crashed_report_id.as_str()));
}

#[tokio::test]
async fn unset_keeps_only_newest_and_old_report_id_yes_does_not_send_newer() {
    let relay_state = Arc::new(Mutex::new(FakeRelayState::default()));
    let relay_url = start_fake_relay(relay_state.clone()).await;
    let (e, dir) = test_engine(Some(relay_url)).await;

    // Stream 1 -> R1
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(45));
    e.stream_report_golive_dest_blocked("twitch", Service::Twitch, ErrorCode::Timeout, false);
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let r1 = e.stream_reports_state().await.report.unwrap().id;

    // Stream 2 -> R2 (while unset: replaces R1)
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(50));
    e.stream_report_golive_dest_blocked("kick", Service::Kick, ErrorCode::ConnectFailed, false);
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let r2 = e.stream_reports_state().await.report.unwrap().id;
    assert_ne!(r1, r2);
    assert!(load_queue(&stream_reports_dir(dir.path()), day_from_ms(now().0)).is_empty());

    // Saying yes with stale `r1` must NOT queue or send newer `r2`!
    let st = e.stream_reports_set_choice("on", Some(&r1)).await.unwrap();
    assert_eq!(st.choice, ChoiceState::On);
    assert!(!st.ask);
    e.flush_stream_reports_for_test().await;
    assert!(relay_state.lock().unwrap().uploads.is_empty(), "yes for old r1 must never upload newer r2");

    // Stream 3 while `on` DOES send, using the same reporter id as R1/R2.
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let r3 = e.stream_reports_state().await.report.unwrap().id;
    e.flush_stream_reports_for_test().await;
    let uploads = relay_state.lock().unwrap().uploads.clone();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0]["report_id"], r3);
}

#[tokio::test]
async fn off_waits_for_in_flight_upload_then_forgets_and_retries_after_restart() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let relay_state = Arc::new(Mutex::new(FakeRelayState {
        stall_first_upload: Some((entered.clone(), release.clone())),
        forget_statuses: VecDeque::from([503, 204]),
        ..Default::default()
    }));
    let relay_url = start_fake_relay(relay_state.clone()).await;
    let (e, dir) = test_engine(Some(relay_url.clone())).await;

    // Opt in, stream R1 -> its background upload pauses at `entered`.
    let _ = e.stream_reports_set_choice("on", None).await.unwrap();
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let r1_id = e.stream_reports_state().await.report.unwrap().id;
    entered.notified().await;

    // While R1's HTTP POST is paused in-flight, close Stream 2 so R2 sits in `queue.json` behind R1.
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;

    // Concurrent `off`: MUST block waiting for R1's in-flight upload to finish before forgetting & clearing R2!
    let e_off = e.clone();
    let off_task = tokio::spawn(async move { e_off.stream_reports_set_choice("off", None).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!off_task.is_finished(), "`off` must wait for the upload already in flight");

    // Release R1 upload -> `off` finishes, first forget returns 503 -> `forgetting: true`, R2 NOT uploaded!
    release.notify_one();
    let off_state = off_task.await.unwrap();
    assert_eq!(off_state.choice, ChoiceState::Off);
    assert!(off_state.report.is_none());
    assert!(off_state.forgetting, "503 forget must stay pending as forgetting=true");

    {
        let g = relay_state.lock().unwrap();
        assert_eq!(g.uploads.len(), 1, "second queued report R2 must never upload after `off`");
        assert_eq!(g.uploads[0]["report_id"], r1_id);
        assert_eq!(g.ops, vec!["upload", "forget"]);
        assert_eq!(g.forgets[0]["reporter"], g.uploads[0]["reporter"]);
    }
    let reporter_before = relay_state.lock().unwrap().forgets[0]["reporter"].as_str().unwrap().to_string();

    // Restart engine: second forget succeeds with 204 -> `forgetting` clears to false.
    drop(e);
    let e2 = Engine::start_with(
        dir.path(),
        Arc::new(MemorySecrets::default()),
        PlatformApps { relay_url: Some(relay_url), ..Default::default() },
    )
    .await
    .unwrap();
    e2.set_stream_report_dev_send_for_test(Some(Some("1")));
    e2.stream_report_startup().await;
    let st2 = e2.stream_reports_state().await;
    assert!(!st2.forgetting);
    assert_eq!(relay_state.lock().unwrap().forgets.len(), 2);

    // Later `on` + new stream generates a brand-new `reporter` id.
    let _ = e2.stream_reports_set_choice("on", None).await.unwrap();
    e2.stream_report_golive_open();
    e2.add_stream_report_duration_for_test(Duration::from_secs(60));
    e2.stream_report_close(CloseKind::GoliveNormal).await;
    let newer_json: Value = serde_json::from_str(&e2.stream_reports_state().await.report.unwrap().text).unwrap();
    assert_ne!(newer_json["reporter"].as_str().unwrap(), reporter_before);
}

#[tokio::test]
async fn upload_statuses_ttl_corrupt_choice_and_debug_send_gates() {
    // 1) Debug build gating helper checks.
    assert!(is_loopback_url("http://127.0.0.1:8799"));
    assert!(is_loopback_url("http://[::1]:8799"));
    assert!(is_loopback_url("http://localhost:8799"));
    assert!(!is_loopback_url("https://relay.ferrocast.app"));
    assert!(!sending_allowed_with(true, None, "http://127.0.0.1:8799"));
    assert!(!sending_allowed_with(true, Some("1"), "https://relay.ferrocast.app"));
    assert!(sending_allowed_with(true, Some("1"), "http://127.0.0.1:8799"));
    assert!(sending_allowed_with(false, None, "https://relay.ferrocast.app"));

    // Engine pointing to non-local relay refuses to send in debug builds even with dev override on.
    let (e_nonlocal, _) = test_engine(Some("https://relay.example.com".into())).await;
    assert_eq!(e_nonlocal.stream_report_sending_allowed("https://relay.example.com"), !cfg!(debug_assertions));

    // 2) Damaged `choice.json` fails closed ("send nothing").
    let (e_bad, dir_bad) = test_engine(None).await;
    let bad_dir = stream_reports_dir(dir_bad.path());
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join("choice.json"), b"{corrupt json").unwrap();
    let st = e_bad.stream_reports_state().await;
    assert_eq!(st.choice, ChoiceState::Off);
    assert!(!st.ask);
    assert!(st.report.is_none());

    // 3) Upload status codes: 400 drops, 413 drops, 401 keeps, 429 Retry-After keeps, 503 keeps, >14 days drops.
    let relay_state = Arc::new(Mutex::new(FakeRelayState {
        upload_statuses: VecDeque::from([
            (400, None),
            (413, None),
            (401, None),
            (429, Some(30)),
            (503, None),
            (201, None),
        ]),
        ..Default::default()
    }));
    let relay_url = start_fake_relay(relay_state.clone()).await;
    let (e, dir) = test_engine(Some(relay_url)).await;
    let sr_dir = stream_reports_dir(dir.path());
    let reporter = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    save_choice(
        &sr_dir,
        &ChoiceRecord { choice: ChoiceState::On, asked: true, reporter: Some(reporter.clone()), ..Default::default() },
    );

    let today = day_from_ms(now().0);
    let make_item = |seed: u8, ended_day: i64| -> StoredReport {
        let id = format!("{seed:02x}").repeat(16);
        let mut body: Value = serde_json::from_str(
            &serde_json::to_string(&crate::stream_report::body::ReportBody {
                schema: 1,
                report_id: id.clone(),
                reporter: reporter.clone(),
                version: "4.5.0".into(),
                os: "macos".into(),
                os_version: Some("15.2".into()),
                arch: "aarch64".into(),
                cpu_cores: Some(8),
                memory_gb: Some(16),
                gpu: Some("Apple M4".into()),
                gpu_vendor: Some(GpuVendor::Apple),
                via: SessionVia::Obs,
                age_days: 0,
                minutes: 5,
                end: EndReason::Normal,
                width: None,
                height: None,
                fps: None,
                vertical: None,
                encoder: None,
                codec: None,
                frames: None,
                late: None,
                skipped: None,
                engine_restarts: None,
                source_restarts: None,
                cpu_avg: None,
                cpu_peak: None,
                gpu_avg: None,
                gpu_peak: None,
                memory_peak_mb: None,
                destinations: vec![ReportDestination {
                    platform: DestPlatform::Twitch,
                    reached: None,
                    sent: None,
                    dropped: None,
                    reconnects: None,
                    kbps_avg: None,
                    result: None,
                    errors: vec![],
                }],
            })
            .unwrap(),
        )
        .unwrap();
        body["age_days"] = json!(0);
        StoredReport { id, ended_day, body }
    };

    // Plant an expired (15 days old) report + 3 active reports (A=400, B=413, C=401->429->201).
    let expired = make_item(0, today - 15);
    let rep_a = make_item(1, today);
    let rep_b = make_item(2, today);
    let rep_c = make_item(3, today - 3);
    save_queue(&sr_dir, &[expired, rep_a.clone(), rep_b.clone(), rep_c.clone()]);
    e.flush_stream_reports_for_test().await;

    // A dropped (400), B dropped (413), C hit 401 -> stops flush keeping C in queue!
    let q = load_queue(&sr_dir, today);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].id, rep_c.id);

    // Next flush hits 429 (sets Retry-After backoff) -> stops flush keeping C.
    e.flush_stream_reports_for_test().await;
    assert_eq!(load_queue(&sr_dir, today).len(), 1);
    // Immediate call within Retry-After window does not even hit HTTP.
    let hits_before = relay_state.lock().unwrap().uploads.len();
    e.flush_stream_reports_for_test().await;
    assert_eq!(relay_state.lock().unwrap().uploads.len(), hits_before, "429 Retry-After must gate immediate retries");
}

#[tokio::test]
async fn real_relay_server_accepts_and_forgets_engine_report() {
    let rdir = tempfile::tempdir().unwrap();
    let db = ferrocast_relay::Db::open(&rdir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let cfg = ferrocast_relay::Config {
        public_url: base.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base.clone(),
        kick_api_url: base.clone(),
    };
    let limits = ferrocast_relay::stream_reports::Limits {
        per_install_day: 100,
        per_ip_hour: 100,
        global_day: 100,
        per_reporter_day: 100,
        ..Default::default()
    };
    let rst = ferrocast_relay::AppState::new(cfg, db)
        .with_admin(ferrocast_relay::admin::AdminConfig::new(Some(&["0123456789abcdef"; 4].concat()), None))
        .with_stream_reports(limits, ferrocast_relay::stream_reports::GithubConfig::default());
    let router = ferrocast_relay::router(rst).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(l, router).await;
    });

    let (e, _edir) = test_engine(Some(base.clone())).await;
    let host = FakeReportHost::new(
        StudioSettings {
            width: 2560,
            height: 1440,
            fps: 60,
            encoder: "hardware".into(),
            video_encoder: Some("com.apple.videotoolbox.videoencoder.hevc".into()),
            ..Default::default()
        },
        vec![
            json!({ "engine": { "frames": 10, "lagged": 0, "skipped": 0, "restarts": 0, "cpu": 18.0, "memory_mb": 420 } }),
            json!({ "engine": { "frames": 5000, "lagged": 5, "skipped": 2, "restarts": 1, "cpu": 24.0, "gpu_pct": 42.0, "memory_mb": 520 } }),
        ],
    );
    e.set_studio_host(host);
    e.set_studio_live(true);
    e.stream_report_golive_open();
    e.sample_stream_report_for_test(true).await;
    e.sample_stream_report_for_test(true).await;
    e.add_stream_report_duration_for_test(Duration::from_secs(600));
    e.stream_report_golive_dest_retire(
        "yt",
        5,
        Service::Youtube,
        &PushTelemetry { reached: true, sent: 4000, dropped: 1, reconnects: 1, errors: vec![ErrorCode::Timeout] },
        &Health { state: PushState::Live, kbps: 8000, dropped: 1, sent: 0, link: None, via: None, since_ms: 0 },
    );
    e.stream_report_close(CloseKind::GoliveNormal).await;

    let preview = e.stream_reports_state().await.report.unwrap();
    assert_matches_server_contract(&preview.text);
    // Opt in with shown report_id -> real relay stores it (`201`) -> `off` forgets (`204`).
    let _ = e.stream_reports_set_choice("on", Some(&preview.id)).await.unwrap();
    e.flush_stream_reports_for_test().await;
    let stored = || async {
        let r = reqwest::Client::new()
            .get(format!("{base}/admin/v1/health/reports"))
            .bearer_auth(["0123456789abcdef"; 4].concat())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        r.json::<Value>().await.unwrap()["items"].as_array().unwrap().clone()
    };
    let kept = stored().await;
    assert_eq!(kept.len(), 1, "the relay keeps the report");
    assert_eq!(kept[0]["platforms"], json!(["youtube"]));
    let st_after_off = e.stream_reports_set_choice("off", None).await.unwrap();
    assert!(!st_after_off.forgetting, "real relay forget must return 204 and clear forgetting");
    assert!(stored().await.is_empty(), "the relay deletes it");
}

#[test]
fn gpu_cleaning_and_minutes_rounding_and_choice_not_in_settings() {
    assert_eq!(clean_gpu_name("  \x1b[31mNVIDIA\n RTX\t 4090  "), Some("[31mNVIDIA RTX 4090".into()));
    let long = format!("GPU_{}", "x".repeat(100));
    let cleaned = clean_gpu_name(&long).unwrap();
    assert_eq!(cleaned.chars().count(), 64);
    assert!(!cleaned.chars().any(char::is_control));
    assert_eq!(clean_gpu_name(" \n\t\r "), None);

    assert_eq!(round_minutes(Duration::from_secs(0)), 0);
    assert_eq!(round_minutes(Duration::from_secs(299)), 4);
    assert_eq!(round_minutes(Duration::from_secs(300)), 5);
    assert_eq!(round_minutes(Duration::from_secs(449)), 5);
    assert_eq!(round_minutes(Duration::from_secs(450)), 10);
    assert_eq!(round_minutes(Duration::from_secs(95 * 60)), 95);
}

#[derive(Default)]
struct LogCap {
    lines: Mutex<Vec<String>>,
}

struct LogSub(Arc<LogCap>);

impl tracing::Subscriber for LogSub {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Msg(String);
        impl tracing::field::Visit for Msg {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{}={v:?} ", f.name()));
            }
            fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                self.0.push_str(&format!("{}={v} ", f.name()));
            }
        }
        let mut msg = Msg(String::new());
        event.record(&mut msg);
        self.0.lines.lock().unwrap().push(msg.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn privacy_marked_secrets_never_reach_body_files_or_logs() {
    let cap = Arc::new(LogCap::default());
    let _log_guard = tracing::subscriber::set_default(LogSub(cap.clone()));

    const SECRET_KEY: &str = "SECRET_STREAM_KEY_ALPHA_9182";
    const SECRET_SERVER: &str = "secret-ingest-host-alpha.invalid";
    const SECRET_TITLE: &str = "SECRET_TITLE_BRAVO_7364";
    const SECRET_CHANNEL: &str = "SECRET_CHANNEL_CHARLIE_5512";
    const SECRET_SCENE: &str = "SECRET_SCENE_DELTA_4490";
    const SECRET_SOURCE: &str = "SECRET_SOURCE_ECHO_3381";
    const SECRET_CUSTOM_NAME: &str = "SECRET_DEST_NAME_FOXTROT_2270";
    const SECRET_RAW_ERROR: &str = "SECRET_RAW_ERROR_GOLF_1160";

    let relay_state =
        Arc::new(Mutex::new(FakeRelayState { upload_statuses: VecDeque::from([(503, None)]), ..Default::default() }));
    let relay_url = start_fake_relay(relay_state).await;
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecrets::default());
    secrets.set("golive_dest_c_priv", SECRET_KEY).unwrap();
    let e = Engine::start_with(dir.path(), secrets, PlatformApps { relay_url: Some(relay_url), ..Default::default() })
        .await
        .unwrap();
    e.set_stream_report_system_for_test(test_sys_profile());
    e.set_stream_report_dev_send_for_test(Some(Some("1")));
    e.set_studio_host(FakeReportHost::new(
        StudioSettings::default(),
        vec![json!({
            "scene": SECRET_SCENE,
            "sources": [{ "name": SECRET_SOURCE, "sent": 100 }],
            "engine": { "frames": 400, "lagged": 0, "skipped": 0, "restarts": 0, "cpu": 15.0, "memory_mb": 400 }
        })],
    ));
    e.set_studio_live(true);

    // Add custom GoLive destination with secrets in name, url, and secret store.
    e.add_golive_destination(
        SECRET_CUSTOM_NAME,
        &format!("rtmp://{SECRET_SERVER}:1935/app"),
        SECRET_KEY,
        crate::golive::Canvas::Main,
    )
    .await
    .unwrap();

    // Send Platform StreamOnline with secrets in channel & title, then open GoLive session.
    e.submit(Event::live(
        Platform::Twitch,
        Some(SECRET_CHANNEL.into()),
        Millis(1000),
        EventKind::StreamOnline { title: Some(SECRET_TITLE.into()) },
    ))
    .await
    .unwrap();
    e.stream_report_golive_open();
    e.sample_stream_report_for_test(true).await;
    e.add_stream_report_duration_for_test(Duration::from_secs(120));
    e.write_stream_report_checkpoint_for_test().await;

    // Simulate failed destination carrying a custom error message (raw error string never passes).
    e.stream_report_golive_dest_retire(
        "c_priv",
        6,
        Service::Custom,
        &PushTelemetry { reached: false, sent: 0, dropped: 0, reconnects: 1, errors: vec![ErrorCode::RefusedOther] },
        &Health {
            state: PushState::Failed {
                attempts: 3,
                reason: SECRET_RAW_ERROR.into(),
                detail: Some(format!("{SECRET_SERVER}/{SECRET_KEY}: {SECRET_RAW_ERROR}")),
                refused: true,
            },
            kbps: 0,
            dropped: 0,
            sent: 0,
            link: None,
            via: None,
            since_ms: 0,
        },
    );
    e.stream_report_close(CloseKind::GoliveNormal).await;

    let preview = e.stream_reports_state().await.report.unwrap();
    assert_matches_server_contract(&preview.text);
    let _ = e.stream_reports_set_choice("on", Some(&preview.id)).await.unwrap();
    e.flush_stream_reports_for_test().await;

    // Verify Choice is isolated from Engine Settings (not in `EngineSettings` JSON).
    let settings_val = serde_json::to_value(e.settings()).unwrap();
    let s_obj = settings_val.as_object().unwrap();
    assert!(!s_obj.contains_key("stream_reports"));

    let secrets_list = [
        SECRET_KEY,
        SECRET_SERVER,
        SECRET_TITLE,
        SECRET_CHANNEL,
        SECRET_SCENE,
        SECRET_SOURCE,
        SECRET_CUSTOM_NAME,
        SECRET_RAW_ERROR,
    ];

    for sec in secrets_list {
        assert!(!preview.text.contains(sec), "preview body leaked secret '{sec}'");
    }

    let sr_dir = stream_reports_dir(dir.path());
    for entry in std::fs::read_dir(&sr_dir).unwrap() {
        let p = entry.unwrap().path();
        let content = std::fs::read_to_string(&p).unwrap_or_default();
        for sec in secrets_list {
            assert!(!content.contains(sec), "file {:?} leaked secret '{sec}'", p.file_name());
        }
    }

    // Also inspect logs triggered during checkpoint/store/upload errors.
    let joined_logs = cap.lines.lock().unwrap().join("\n");
    for sec in secrets_list {
        assert!(!joined_logs.contains(sec), "tracing logs leaked secret '{sec}'");
    }

    // Sanity check unused import cleanup & ChoiceLoad sanity:
    assert!(matches!(load_choice(&sr_dir), ChoiceLoad::Loaded(_)));
}

#[tokio::test]
async fn golive_ingest_to_real_platform_records_ferrocast_report() {
    use ferrocast_testkit::rtmp::{Got, Obs, platform};

    let (e, _dir) = test_engine(None).await;
    let (dport, mut got) = platform("live-key-rtmp").await;
    e.add_golive_destination(
        "TestRTMP",
        &format!("rtmp://127.0.0.1:{dport}/app"),
        "live-key-rtmp",
        crate::golive::Canvas::Main,
    )
    .await
    .unwrap();

    let (server, key) = e.golive_ingest().await.unwrap();
    let port: u16 = server.rsplit(':').next().unwrap().split('/').next().unwrap().parse().unwrap();
    let mut obs = Obs::publish(port, "live", &key).await.unwrap();
    // Push AVC header + keyframes until the real destination connects and receives real keyframes.
    obs.video(0, &[0x17, 0x00, 0, 0, 0, 1, 0x42, 0, 0x1e, 0xff]).await;
    let first = obs.keyframes_until_seen(&mut got).await;
    assert_eq!(first, Got::Publish("live-key-rtmp".into()));
    let mut ts = 1000u32;
    let mut saw_real_keyframe = false;
    for _ in 0..50 {
        obs.video(ts, &[0x17, 0x01, 0, 0, 0, 0xAA]).await;
        ts += 100;
        if let Ok(Some(Got::Video(_, data))) = tokio::time::timeout(Duration::from_millis(100), got.recv()).await
            && data.get(1) == Some(&1)
        {
            saw_real_keyframe = true;
            break;
        }
    }
    assert!(saw_real_keyframe, "real platform must receive at least one keyframe beyond the AVC header");

    for _ in 0..1_500 {
        if e.stream_report_has_active_session_for_test() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(e.stream_report_has_active_session_for_test());
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.sample_stream_report_for_test(true).await;

    // Disconnect OBS cleanly -> reconcile_locked ends session & writes completed `ferrocast` report.
    drop(obs);
    for _ in 0..1_500 {
        if !e.stream_report_has_active_session_for_test() && e.stream_reports_state().await.report.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let st = e.stream_reports_state().await;
    let rep = st.report.expect("real ingest->platform stream must produce a report");
    assert_matches_server_contract(&rep.text);
    let v: Value = serde_json::from_str(&rep.text).unwrap();
    assert_eq!(v["via"], "ferrocast");
    assert_eq!(v["end"], "normal");
    assert_eq!(v["destinations"][0]["platform"], "custom");
    assert_eq!(v["destinations"][0]["reached"], true);
    assert!(v["destinations"][0]["sent"].as_u64().unwrap_or(0) > 0);
    assert_eq!(v["destinations"][0]["result"], "ok");
    // Ensure secret key and server host didn't leak.
    assert!(!rep.text.contains("live-key-rtmp"));
    assert!(!rep.text.contains(&dport.to_string()));
}

#[tokio::test]
async fn idle_studio_isolation_failed_start_over_obs_and_clean_quit_during_obs() {
    let (e, dir) = test_engine(None).await;
    let idle_host = FakeReportHost::new(
        StudioSettings { width: 1280, height: 720, fps: 30, encoder: "software".into(), ..Default::default() },
        vec![json!({
            "canvas": { "width": 1280, "height": 720 },
            "engine": { "frames": 900, "lagged": 5, "skipped": 2, "restarts": 1, "cpu": 40.0, "memory_mb": 900 }
        })],
    );
    e.set_studio_host(idle_host.clone());

    // 1) External OBS session open + Studio NOT live: Studio start failure must not close OBS session.
    e.submit(Event::live(Platform::Twitch, None, Millis(1000), EventKind::StreamOnline { title: None })).await.unwrap();
    for _ in 0..1_500 {
        if e.stream_report_has_active_session_for_test() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(e.stream_report_has_active_session_for_test());
    e.stream_report_record_studio_failed_start().await;
    assert!(e.stream_report_has_active_session_for_test(), "Studio failed start must leave active OBS session open");

    // 2) Sampling while Studio host is attached idle does NOT stamp idle Studio settings/counters,
    //    and clean Engine::shutdown() closes OBS session as `normal` without leaving `checkpoint.json`.
    e.sample_stream_report_for_test(true).await;
    e.add_stream_report_duration_for_test(Duration::from_secs(120));
    e.write_stream_report_checkpoint_for_test().await;
    let sr_dir = stream_reports_dir(dir.path());
    assert!(sr_dir.join("checkpoint.json").exists());
    e.stop_stream_report_sampler_for_test().await;
    e.shutdown();
    assert!(!sr_dir.join("checkpoint.json").exists(), "clean shutdown must remove checkpoint");

    let e2 = Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), PlatformApps::default()).await.unwrap();
    e2.stream_report_startup().await;
    let st = e2.stream_reports_state().await;
    let rep = st.report.expect("clean shutdown during OBS stream must keep normal report");
    let v: Value = serde_json::from_str(&rep.text).unwrap();
    assert_eq!(v["via"], "obs");
    assert_eq!(v["end"], "normal");
    assert!(v.get("width").is_none());
    assert!(v.get("frames").is_none());

    // 3) External OBS feeding GoLive (studio_live == false) with idle Studio attached:
    //    idle Studio settings & counters are NOT copied into the Ferrocast report.
    e2.set_studio_host(idle_host);
    e2.stream_report_golive_open();
    e2.sample_stream_report_for_test(true).await;
    e2.add_stream_report_duration_for_test(Duration::from_secs(120));
    e2.stream_report_golive_dest_retire(
        "t1",
        77,
        Service::Twitch,
        &PushTelemetry { reached: true, sent: 120, dropped: 0, reconnects: 0, errors: vec![] },
        &Health { state: PushState::Live, kbps: 4000, dropped: 0, sent: 0, link: None, via: None, since_ms: 0 },
    );
    e2.stream_report_close(CloseKind::GoliveNormal).await;
    let rep2 = e2.stream_reports_state().await.report.unwrap();
    let v2: Value = serde_json::from_str(&rep2.text).unwrap();
    assert_eq!(v2["via"], "ferrocast");
    assert!(v2.get("width").is_none(), "idle Studio width must not leak onto external OBS-via-GoLive stream");
    assert!(v2.get("frames").is_none(), "idle Studio frames must not leak onto external OBS-via-GoLive stream");
}

#[tokio::test]
async fn multiple_pending_forgets_persist_across_reopt_in_and_clear_each_on_204() {
    let relay_state =
        Arc::new(Mutex::new(FakeRelayState { forget_statuses: VecDeque::from([503; 50]), ..Default::default() }));
    let relay_url = start_fake_relay(relay_state.clone()).await;
    let (e, dir) = test_engine(Some(relay_url.clone())).await;

    // 1) Opt in and record Reporter A, then opt out while forget fails (503).
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let rep_a = e.stream_reports_state().await.report.unwrap();
    let reporter_a = serde_json::from_str::<Value>(&rep_a.text).unwrap()["reporter"].as_str().unwrap().to_string();
    let _ = e.stream_reports_set_choice("on", Some(&rep_a.id)).await.unwrap();
    let off_1 = e.stream_reports_set_choice("off", None).await.unwrap();
    assert!(off_1.forgetting);

    // 2) Re-opt in and produce a second report under Reporter B while A is still pending forget.
    let _ = e.stream_reports_set_choice("on", None).await.unwrap();
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let rep_b = e.stream_reports_state().await.report.unwrap();
    let reporter_b = serde_json::from_str::<Value>(&rep_b.text).unwrap()["reporter"].as_str().unwrap().to_string();
    assert_ne!(reporter_b, reporter_a);

    // 3) Opt out again while forget still fails -> BOTH A and B remain pending, then retry at restart clears both.
    let off_2 = e.stream_reports_set_choice("off", None).await.unwrap();
    assert!(off_2.forgetting);
    e.stop_stream_report_sampler_for_test().await;
    drop(e);
    // The relay is back.
    relay_state.lock().unwrap().forget_statuses.clear();

    let e2 = Engine::start_with(
        dir.path(),
        Arc::new(MemorySecrets::default()),
        PlatformApps { relay_url: Some(relay_url), ..Default::default() },
    )
    .await
    .unwrap();
    e2.set_stream_report_dev_send_for_test(Some(Some("1")));
    e2.stream_report_startup().await;
    let st_final = e2.stream_reports_state().await;
    assert!(!st_final.forgetting);
    let sent_forgets = relay_state.lock().unwrap().forgets.clone();
    assert!(
        sent_forgets.iter().any(|v| v["reporter"] == reporter_a),
        "older unforgotten reporter A must remain retryable"
    );
    assert!(sent_forgets.iter().any(|v| v["reporter"] == reporter_b), "newer reporter B must also be forgotten");
}

#[cfg(unix)]
#[tokio::test]
async fn failed_opt_out_save_stays_fail_closed_in_memory() {
    use std::os::unix::fs::PermissionsExt;

    let relay_state = Arc::new(Mutex::new(FakeRelayState::default()));
    let relay_url = start_fake_relay(relay_state.clone()).await;
    let (e, dir) = test_engine(Some(relay_url.clone())).await;

    // Pause background uploads while queuing a report under `choice == On`, then make dir read-only.
    e.set_stream_report_dev_send_for_test(Some(None));
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(60));
    e.stream_report_close(CloseKind::GoliveNormal).await;
    let rep = e.stream_reports_state().await.report.unwrap();
    let _ = e.stream_reports_set_choice("on", Some(&rep.id)).await.unwrap();
    e.set_stream_report_dev_send_for_test(Some(Some("1")));
    let sr_dir = stream_reports_dir(dir.path());
    std::fs::set_permissions(&sr_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    struct RestorePerm(std::path::PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = RestorePerm(sr_dir.clone());

    let res = e.stream_reports_set_choice("off", None).await;
    assert!(res.is_err(), "opt-out must fail loudly when choice file cannot be persisted");
    assert!(!e.stream_report_sending_allowed(&relay_url), "failed opt-out save must keep sending disabled in memory");
    let st = e.stream_reports_state().await;
    assert_eq!(st.choice, ChoiceState::Off);
    e.flush_stream_reports_for_test().await;
    assert_eq!(relay_state.lock().unwrap().uploads.len(), 0);
}

async fn set_platform_live_for_test(e: &Engine, at: i64, on: bool) {
    let kind = if on { EventKind::StreamOnline { title: None } } else { EventKind::StreamOffline };
    e.submit(Event::live(Platform::Twitch, None, Millis(at), kind)).await.unwrap();
    for _ in 0..1_500 {
        if e.state().live.get(&Platform::Twitch).copied().unwrap_or(false) == on {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("platform live flag never became {on}");
}

async fn finish_ferrocast_stream_for_test(e: &Engine, run_id: u64) {
    e.stream_report_golive_open();
    e.add_stream_report_duration_for_test(Duration::from_secs(600));
    e.stream_report_golive_dest_retire(
        "t1",
        run_id,
        Service::Twitch,
        &PushTelemetry { reached: true, sent: 900, dropped: 0, reconnects: 0, errors: vec![] },
        &Health { state: PushState::Live, kbps: 6000, dropped: 0, sent: 0, link: None, via: None, since_ms: 0 },
    );
    e.stream_report_close(CloseKind::GoliveNormal).await;
}

/// Twitch and YouTube keep saying "live" for a while after Ferrocast stops sending. The question
/// and the upload wait for that, and then happen without an app restart.
#[tokio::test]
async fn question_and_upload_follow_when_the_platform_goes_offline_after_the_stream() {
    let relay = Arc::new(Mutex::new(FakeRelayState::default()));
    let url = start_fake_relay(relay.clone()).await;
    let (e, _dir) = test_engine(Some(url)).await;

    e.stream_report_golive_open();
    set_platform_live_for_test(&e, 1000, true).await;
    let mut frames = e.subscribe_live();
    finish_ferrocast_stream_for_test(&e, 1).await;
    assert!(!e.stream_reports_state().await.ask, "never ask while a platform still says live");

    set_platform_live_for_test(&e, 2000, false).await;
    let asked = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let f = frames.recv().await.unwrap();
            if f.text.contains("stream_reports") && f.text.contains("\"ask\":true") {
                break;
            }
        }
    })
    .await;
    assert!(asked.is_ok(), "the question must come once the platform is offline");

    e.stream_reports_set_choice("on", None).await.unwrap();
    e.stream_report_golive_open();
    set_platform_live_for_test(&e, 3000, true).await;
    finish_ferrocast_stream_for_test(&e, 2).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(relay.lock().unwrap().uploads.is_empty(), "never upload while a platform still says live");

    set_platform_live_for_test(&e, 4000, false).await;
    for _ in 0..1_500 {
        if !relay.lock().unwrap().uploads.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(relay.lock().unwrap().uploads.len(), 1, "the report must go out once the platform is offline");
}

/// OBS streams through Ferrocast while someone tries to start Studio: that failure is not the
/// end of the stream that runs.
#[tokio::test]
async fn failed_studio_start_leaves_a_running_go_live_report_open() {
    let (e, _dir) = test_engine(None).await;
    e.golive().main_hub().start();
    e.stream_report_golive_open();
    e.stream_report_record_studio_failed_start().await;
    assert!(e.stream_report_has_active_session_for_test(), "the running stream's report was closed");
}

/// An SRT, RIST or WHIP server's first connection isn't a dropped one, and its counters are the
/// sender's own.
#[tokio::test]
async fn a_direct_destination_reports_what_its_sender_counted() {
    let (e, _dir) = test_engine(None).await;
    let host = FakeReportHost::new(StudioSettings::default(), vec![Value::Null]);
    host.0.lock().unwrap().direct_seq = VecDeque::from(vec![
        json!({ "active": false, "reconnecting": true, "bytes": 0, "frames": 0, "dropped": 0 }),
        json!({ "active": true, "reconnecting": false, "bytes": 90_000, "frames": 0, "dropped": 2,
                "telemetry": { "reached": true, "sent": 480, "dropped": 2, "reconnects": 0, "errors": [] } }),
    ]);
    e.set_studio_host(host);
    let d = e
        .add_golive_destination("SRT", "srt://192.0.2.7:9000", "", crate::golive::Canvas::Main)
        .await
        .map(|v| e.golive_config().destinations.into_iter().find(|d| d.id == v.id).unwrap())
        .unwrap();
    e.stream_report_golive_open();
    e.start_direct_for_test(&d, "srt://192.0.2.7:9000".into()).await;
    let mut seen = None;
    for _ in 0..1_500 {
        seen = e.golive_dest_telemetry_snapshot().into_iter().find(|t| t.0 == d.id).map(|t| t.3);
        if seen.as_ref().is_some_and(|t| t.reached) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let want = PushTelemetry { reached: true, sent: 480, dropped: 2, reconnects: 0, errors: vec![] };
    assert_eq!(seen, Some(want));
}

/// "Off" couldn't delete a waiting report (a locked file, say): a later "on" must not send it.
#[tokio::test]
async fn a_report_left_over_from_before_off_never_goes_out_after_on() {
    let relay = Arc::new(Mutex::new(FakeRelayState::default()));
    let url = start_fake_relay(relay.clone()).await;
    let (e, dir) = test_engine(Some(url)).await;
    finish_ferrocast_stream_for_test(&e, 1).await;
    let sr_dir = stream_reports_dir(dir.path());
    let left_over = std::fs::read(sr_dir.join("preview.json")).unwrap();
    let old: StoredReport = serde_json::from_slice(&left_over).unwrap();

    e.stream_reports_set_choice("off", None).await.unwrap();
    std::fs::write(sr_dir.join("preview.json"), &left_over).unwrap();
    assert!(save_queue(&sr_dir, std::slice::from_ref(&old)));

    let st = e.stream_reports_set_choice("on", Some(&old.id)).await.unwrap();
    assert!(st.report.is_none(), "the old report must not be shown again");
    e.flush_stream_reports_for_test().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(relay.lock().unwrap().uploads.is_empty(), "a report from before \"off\" was sent");
}

/// The relay was away when "off" asked it to forget. After "on" the next report still goes out,
/// and only once the old id is forgotten; no app restart needed.
#[tokio::test]
async fn a_waiting_forget_is_retried_before_the_next_report_goes_out() {
    let relay = Arc::new(Mutex::new(FakeRelayState::default()));
    relay.lock().unwrap().forget_statuses = VecDeque::from([503, 503]);
    let url = start_fake_relay(relay.clone()).await;
    let (e, _dir) = test_engine(Some(url)).await;
    finish_ferrocast_stream_for_test(&e, 1).await;
    assert!(e.stream_reports_set_choice("off", None).await.unwrap().forgetting);
    e.stream_reports_set_choice("on", None).await.unwrap();
    finish_ferrocast_stream_for_test(&e, 2).await;
    for _ in 0..1_500 {
        if !relay.lock().unwrap().uploads.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let g = relay.lock().unwrap();
    assert_eq!(g.uploads.len(), 1, "the report never went out: {:?}", g.ops);
    assert_eq!(g.ops.last(), Some(&"upload"), "forget first, then upload: {:?}", g.ops);
}

/// After a crash, a platform that still says live opens a new report before the recovery ran:
/// neither one may take the other's place.
#[tokio::test]
async fn a_stream_that_starts_before_the_recovery_keeps_both_reports() {
    let dir = tempfile::tempdir().unwrap();
    let start = || Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), PlatformApps::default());
    let e1 = start().await.unwrap();
    e1.set_stream_report_system_for_test(test_sys_profile());
    e1.stream_report_golive_open();
    e1.add_stream_report_duration_for_test(Duration::from_secs(300));
    e1.write_stream_report_checkpoint_for_test().await;
    let cp = stream_reports_dir(dir.path()).join("checkpoint.json");
    let id_of = |p: &std::path::Path| {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        v["snap"]["report_id"].as_str().unwrap().to_string()
    };
    let crashed = id_of(&cp);
    e1.stop_stream_report_sampler_for_test().await;
    drop(e1);

    let e2 = start().await.unwrap();
    e2.set_stream_report_system_for_test(test_sys_profile());
    e2.stream_report_obs_online(Platform::Twitch);
    e2.write_stream_report_checkpoint_for_test().await;
    let running = id_of(&cp);
    e2.stream_report_startup().await;

    let rec = e2.stream_reports_state().await.report.expect("the crashed stream's report");
    assert_eq!(rec.id, crashed);
    let v: Value = serde_json::from_str(&rec.text).unwrap();
    assert_eq!(v["end"], "unclean");
    assert_eq!(id_of(&cp), running, "the running stream's checkpoint must stay");
}

/// Switching reports off throws the crashed stream's report away too: switching them on again
/// before the recovery ran doesn't bring it back.
#[tokio::test]
async fn off_forgets_a_crashed_streams_report_that_waits_for_the_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let start = || Engine::start_with(dir.path(), Arc::new(MemorySecrets::default()), PlatformApps::default());
    let e1 = start().await.unwrap();
    e1.set_stream_report_system_for_test(test_sys_profile());
    e1.stream_report_golive_open();
    e1.add_stream_report_duration_for_test(Duration::from_secs(300));
    e1.write_stream_report_checkpoint_for_test().await;
    e1.stop_stream_report_sampler_for_test().await;
    drop(e1);

    let e2 = start().await.unwrap();
    e2.set_stream_report_system_for_test(test_sys_profile());
    e2.stream_reports_set_choice("off", None).await.unwrap();
    e2.stream_reports_set_choice("on", None).await.unwrap();
    e2.stream_report_startup().await;
    assert!(e2.stream_reports_state().await.report.is_none());
}

/// The Studio's stream is already off when its report closes: the last seconds still count. An
/// engine that stopped meanwhile adds nothing, and isn't a restart.
#[tokio::test]
async fn the_last_seconds_of_a_studio_stream_count() {
    let at = |frames: u64| {
        VecDeque::from([json!({ "engine": { "frames": frames, "lagged": 0, "skipped": 0, "restarts": 0 } })])
    };
    let host = FakeReportHost::new(StudioSettings::default(), vec![]);
    let (e, _dir) = test_engine(None).await;
    e.set_studio_host(host.clone());
    for (last, want) in [(1300, 300), (0, 0)] {
        host.0.lock().unwrap().stats_seq = at(1000);
        e.set_studio_live(true);
        e.stream_report_golive_open();
        e.sample_stream_report_for_test(true).await;
        host.0.lock().unwrap().stats_seq = at(last);
        e.set_studio_live(false);
        e.add_stream_report_duration_for_test(Duration::from_secs(60));
        e.stream_report_close(CloseKind::GoliveNormal).await;
        let v: Value = serde_json::from_str(&e.stream_reports_state().await.report.unwrap().text).unwrap();
        assert_eq!(v["frames"], want);
        assert_eq!(v["engine_restarts"], 0);
    }
}

/// The main stream restarts while another one keeps running: its next report starts from where
/// the last one ended.
#[tokio::test]
async fn a_sender_that_keeps_running_is_not_counted_twice() {
    let (e, _dir) = test_engine(None).await;
    let host = FakeReportHost::new(StudioSettings::default(), vec![Value::Null]);
    let sent = |n: u64, errors: Value| {
        VecDeque::from([json!({ "active": true, "reconnecting": false, "bytes": 1, "frames": 0, "dropped": 0,
            "telemetry": { "reached": true, "sent": n, "dropped": 3, "reconnects": 1, "errors": errors } })])
    };
    host.0.lock().unwrap().direct_seq = sent(480, json!(["network_lost"]));
    e.set_studio_host(host.clone());
    let v = e.add_golive_destination("SRT", "srt://192.0.2.7:9000", "", crate::golive::Canvas::Main).await.unwrap();
    let d = e.golive_config().destinations.into_iter().find(|d| d.id == v.id).unwrap();
    e.stream_report_golive_open();
    e.start_direct_for_test(&d, "srt://192.0.2.7:9000".into()).await;
    for (total, want_sent, want_dropped, want_reconnects, want_errors) in
        [(480, 480, 3, 1, json!(["network_lost"])), (700, 220, 0, 0, Value::Null)]
    {
        host.0.lock().unwrap().direct_seq = sent(total, json!(["network_lost"]));
        for _ in 0..1_500 {
            if e.golive_dest_telemetry_snapshot().iter().any(|t| t.3.sent == total) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        e.add_stream_report_duration_for_test(Duration::from_secs(60));
        e.stream_report_close(CloseKind::GoliveNormal).await;
        let v: Value = serde_json::from_str(&e.stream_reports_state().await.report.unwrap().text).unwrap();
        let got = &v["destinations"][0];
        assert_eq!(got["sent"], want_sent);
        assert_eq!(got["dropped"], want_dropped);
        assert_eq!(got["reconnects"], want_reconnects);
        assert_eq!(got["errors"], want_errors);
        // A platform that says live in between opens OBS's report first: Go live takes it over.
        e.stream_report_obs_online(Platform::Twitch);
        e.stream_report_golive_open();
    }
}

#[test]
fn a_destination_that_cant_start_gets_the_right_code() {
    use crate::golive::start_error_code as code;
    for (why, want) in [
        ("This server's stream key is missing: remove it and add it again.", (ErrorCode::RefusedKey, true)),
        ("YouTube refused to start the stream: Live streaming is not enabled.", (ErrorCode::RefusedOther, true)),
        ("Connect Twitch in Settings, Platforms first.", (ErrorCode::RefusedOther, true)),
        ("Twitch needs you to sign in again in Settings, Platforms.", (ErrorCode::RefusedOther, true)),
        ("Kick needs one more permission: reconnect it in Settings, Platforms.", (ErrorCode::RefusedOther, true)),
        ("Twitch didn't answer in time. Try again in a moment.", (ErrorCode::Timeout, false)),
        ("Couldn't prepare Kick: can't connect to the token endpoint", (ErrorCode::Other, false)),
    ] {
        assert_eq!(code(why), want, "{why}");
    }
}
