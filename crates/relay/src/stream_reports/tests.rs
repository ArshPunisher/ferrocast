//! TDD tests for stream reports and Health admin routes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rsa::sha2::{Digest, Sha256};
use serde_json::{Value, json};

use super::*;
use crate::admin::AdminConfig;
use crate::stream_reports::store::{DAY_MS, day_num_from_ms, format_day};
use crate::{Config, Db, router};

fn admin_token() -> String {
    ["0123456789abcdef"; 4].concat()
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_id(seed: u64) -> String {
    format!("{seed:032x}")
}

struct W {
    base: String,
    st: AppState,
    http: reqwest::Client,
    dir: tempfile::TempDir,
}

async fn world(limits: Limits) -> W {
    world_with(limits, GithubConfig::default()).await
}

async fn world_with(limits: Limits, github: GithubConfig) -> W {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let cfg = Config {
        public_url: base.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base.clone(),
        kick_api_url: base.clone(),
    };
    let st = AppState::new(cfg, db)
        .with_admin(AdminConfig::new(Some(&admin_token()), None))
        .with_stream_reports(limits, github);
    let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await });
    W { base, st, http: reqwest::Client::new(), dir }
}

fn limits() -> Limits {
    Limits { per_install_day: 1000, per_ip_hour: 1000, global_day: 1000, per_reporter_day: 1000, ..Limits::default() }
}

fn good_report(report_id: &str, reporter: &str) -> Value {
    let mut base = json!({
        "schema": 1,
        "report_id": report_id,
        "reporter": reporter,
        "version": "4.5.0",
        "os": "macos",
        "os_version": "15.2",
        "arch": "aarch64",
        "cpu_cores": 10,
        "memory_gb": 16,
        "gpu": "Apple M4",
        "gpu_vendor": "apple",
        "via": "ferrocast",
        "age_days": 0,
        "minutes": 95,
        "end": "normal",
    });
    let extra = json!({
        "width": 1920,
        "height": 1080,
        "fps": 60,
        "vertical": false,
        "encoder": "hardware",
        "codec": "h264",
        "frames": 334800,
        "late": 12,
        "skipped": 0,
        "engine_restarts": 0,
        "source_restarts": 1,
        "cpu_avg": 21,
        "cpu_peak": 48,
        "gpu_avg": 30,
        "gpu_peak": 71,
        "memory_peak_mb": 900,
        "destinations": [
            {
                "platform": "twitch",
                "reached": true,
                "sent": 334000,
                "dropped": 40,
                "reconnects": 2,
                "kbps_avg": 5900,
                "result": "ok",
                "errors": ["network_lost"]
            }
        ]
    });
    if let (Some(dst), Some(src)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    base
}

impl W {
    fn install(&self) -> (String, String) {
        let id = format!("inst{}", crate::random(9));
        let secret = crate::random(24);
        self.st.db.add_install(&id, &crate::hash(&secret)).unwrap();
        (format!("{id}.{secret}"), id)
    }

    async fn send_raw(
        &self,
        path: &str,
        auth: Option<&str>,
        ip: Option<&str>,
        body: Vec<u8>,
    ) -> (u16, reqwest::header::HeaderMap, Value) {
        let mut r = self.http.post(format!("{}{path}", self.base)).body(body);
        if let Some(a) = auth {
            r = r.bearer_auth(a);
        }
        if let Some(ip) = ip {
            r = r.header("cf-connecting-ip", ip);
        }
        let res = r.send().await.unwrap();
        let (s, h) = (res.status().as_u16(), res.headers().clone());
        (s, h, res.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, auth: &str, body: &Value) -> (u16, reqwest::header::HeaderMap, Value) {
        self.send_raw("/v1/stream-reports", Some(auth), None, serde_json::to_vec(body).unwrap()).await
    }

    async fn forget(&self, auth: &str, reporter: &str) -> (u16, reqwest::header::HeaderMap, Value) {
        self.send_raw(
            "/v1/stream-reports/forget",
            Some(auth),
            None,
            serde_json::to_vec(&json!({ "reporter": reporter })).unwrap(),
        )
        .await
    }

    async fn admin_raw(&self, path: &str) -> (u16, reqwest::header::HeaderMap, axum::body::Bytes) {
        let res = self
            .http
            .get(format!("{}/admin/v1/health{path}", self.base))
            .bearer_auth(admin_token())
            .send()
            .await
            .unwrap();
        (res.status().as_u16(), res.headers().clone(), res.bytes().await.unwrap())
    }

    async fn admin_get(&self, path: &str) -> Value {
        let (s, h, b) = self.admin_raw(path).await;
        assert_eq!(s, 200, "{path}: {}", String::from_utf8_lossy(&b));
        assert_eq!(h["cache-control"], "no-store");
        serde_json::from_slice(&b).unwrap()
    }
}

#[tokio::test]
async fn auth_is_required_and_nothing_secret_is_in_stored_rows_or_db_file() {
    let w = world(limits()).await;
    let raw_reporter = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let report_id = hex_id(1);
    let body = serde_json::to_vec(&good_report(&report_id, raw_reporter)).unwrap();

    assert_eq!(w.send_raw("/v1/stream-reports", None, None, body.clone()).await.0, 401);
    let (auth, install_id) = w.install();
    assert_eq!(w.send_raw("/v1/stream-reports", Some(&format!("{install_id}.bad")), None, body.clone()).await.0, 401);
    assert_eq!(w.send_raw("/v1/stream-reports/forget", None, None, b"{}".to_vec()).await.0, 401);

    let (s, h, v) = w.send_raw("/v1/stream-reports", Some(&auth), None, body).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(h["cache-control"], "no-store");

    // Flush WAL into the main DB file and inspect the entire database file bytes.
    w.st.db.c().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let db_bytes = std::fs::read(w.dir.path().join("relay.db")).unwrap();
    assert!(
        !db_bytes.windows(raw_reporter.len()).any(|win| win == raw_reporter.as_bytes()),
        "raw reporter must never appear anywhere in the database file"
    );

    // Neither raw reporter nor install_id may appear in stream_reports or health_days rows.
    let dump = {
        let c = w.st.db.c();
        let mut all = String::new();
        for t in ["stream_reports", "health_days"] {
            let mut st = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let n = st.column_count();
            let mut rows = st.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for i in 0..n {
                    match row.get_ref(i).unwrap() {
                        rusqlite::types::ValueRef::Text(b) => {
                            all.push_str(&String::from_utf8_lossy(b));
                        }
                        v => all.push_str(&format!("{v:?}")),
                    }
                    all.push('|');
                }
            }
        }
        all
    };
    assert!(!dump.contains(raw_reporter));
    assert!(!dump.contains(&install_id));
    assert!(dump.contains(&sha256_hex(raw_reporter)));
    // And verify the stored report itself via admin detail returns reporter_hash, never raw reporter.
    let detail = w.admin_get(&format!("/reports/{report_id}")).await;
    assert_eq!(detail["reporter_hash"], sha256_hex(raw_reporter));
    assert!(detail.get("reporter").is_none());
    assert!(detail.get("install_id").is_none());
}

#[tokio::test]
async fn repeat_report_id_same_reporter_is_201_other_reporter_is_409() {
    let w = world(limits()).await;
    let (auth, _) = w.install();
    let rid = hex_id(10);
    let rep_a = hex_id(0xaa);
    let rep_b = hex_id(0xbb);

    assert_eq!(w.post(&auth, &good_report(&rid, &rep_a)).await.0, 201);
    let mut changed = good_report(&rid, &rep_a);
    changed["minutes"] = json!(240);
    assert_eq!(w.post(&auth, &changed).await.0, 201);
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 1);
    assert_eq!(w.st.db.stream_report_get(&rid).unwrap().unwrap().minutes, 95, "duplicate left stored row unchanged");

    let (s, _, v) = w.post(&auth, &good_report(&rid, &rep_b)).await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(w.st.db.stream_report_get(&rid).unwrap().unwrap().reporter_hash, sha256_hex(&rep_a));
}

#[tokio::test]
async fn every_refused_field_unknown_field_and_body_over_cap() {
    let w = world(limits()).await;
    let (auth, _) = w.install();
    let base = good_report(&hex_id(20), &hex_id(0xcc));

    let mut huge = serde_json::to_vec(&base).unwrap();
    huge.resize(MAX_BODY + 1, b' ');
    let (s, _, v) = w.send_raw("/v1/stream-reports", Some(&auth), None, huge).await;
    assert_eq!((s, v["error"]["code"].as_str()), (413, Some("too_large")));

    let with = |k: &str, val: Value| {
        let mut r = base.clone();
        r[k] = val;
        r
    };
    let without = |k: &str| {
        let mut r = base.clone();
        r.as_object_mut().unwrap().remove(k);
        r
    };
    let mut with_extra = base.clone();
    with_extra["extra_field"] = json!(1);

    let mut with_problems = base.clone();
    with_problems["problems"] = json!(["late_frames"]);

    let mut bad_dest_extra = base.clone();
    bad_dest_extra["destinations"][0]["secret"] = json!("x");

    let mut too_many_dests = base.clone();
    too_many_dests["destinations"] = json!(vec![base["destinations"][0].clone(); 9]);

    let mut too_many_errs = base.clone();
    too_many_errs["destinations"][0]["errors"] = json!(vec!["timeout"; 9]);

    let mut bad_err_code = base.clone();
    bad_err_code["destinations"][0]["errors"] = json!(["raw error text"]);

    let mut bad_dest_plat = base.clone();
    bad_dest_plat["destinations"][0]["platform"] = json!("facebook");

    let mut bad_dest_res = base.clone();
    bad_dest_res["destinations"][0]["result"] = json!("crashed");

    let mut bad_dest_reached = base.clone();
    bad_dest_reached["destinations"][0]["reached"] = json!("yes");

    let mut bad_dest_sent = base.clone();
    bad_dest_sent["destinations"][0]["sent"] = json!(-1);

    let mut bad_dest_dropped = base.clone();
    bad_dest_dropped["destinations"][0]["dropped"] = json!(-1);

    let mut bad_dest_reconn = base.clone();
    bad_dest_reconn["destinations"][0]["reconnects"] = json!(-1);

    let mut bad_dest_kbps = base.clone();
    bad_dest_kbps["destinations"][0]["kbps_avg"] = json!(-1);

    let mut bad_dest_item = base.clone();
    bad_dest_item["destinations"] = json!(["twitch"]);

    let cases = vec![
        without("schema"),
        without("report_id"),
        without("reporter"),
        without("version"),
        without("os"),
        without("arch"),
        without("via"),
        without("age_days"),
        without("minutes"),
        without("end"),
        without("destinations"),
        with("schema", json!(2)),
        with("schema", json!("1")),
        with("report_id", json!("not-hex")),
        with("report_id", json!("A".repeat(32))),
        with("reporter", json!("short")),
        with("version", json!("v4.5.0")),
        with("version", json!("4.5")),
        with("os", json!("freebsd")),
        with("os_version", json!("")),
        with("os_version", json!("15 2\n")),
        with("arch", json!("arm32")),
        with("cpu_cores", json!(0)),
        with("cpu_cores", json!(1025)),
        with("memory_gb", json!(0)),
        with("memory_gb", json!(16385)),
        with("gpu", json!("")),
        with("gpu", json!("   ")),
        with("gpu", json!("g".repeat(65))),
        with("gpu", json!("Apple\x1bM4")),
        with("gpu_vendor", json!("voodoo")),
        with("via", json!("streamlabs")),
        with("age_days", json!(-1)),
        with("age_days", json!(15)),
        with("age_days", json!(1.5)),
        with("minutes", json!(-1)),
        with("minutes", json!(43_201)),
        with("minutes", json!(12.5)),
        with("end", json!("exploded")),
        with("width", json!(0)),
        with("width", json!(16385)),
        with("height", json!(0)),
        with("height", json!(16385)),
        with("fps", json!(0)),
        with("fps", json!(1001)),
        with("vertical", json!("no")),
        with("encoder", json!("nvenc")),
        with("codec", json!("vp9")),
        with("frames", json!(-1)),
        with("frames", json!(1_000_000_001)),
        with("late", json!(-1)),
        with("skipped", json!(-1)),
        with("engine_restarts", json!(-1)),
        with("engine_restarts", json!(10_001)),
        with("source_restarts", json!(-1)),
        with("source_restarts", json!(100_001)),
        with("cpu_avg", json!(101)),
        with("cpu_peak", json!(101)),
        with("gpu_avg", json!(101)),
        with("gpu_peak", json!(101)),
        with("memory_peak_mb", json!(0)),
        with("destinations", json!("twitch")),
        with_extra,
        with_problems,
        bad_dest_extra,
        too_many_dests,
        too_many_errs,
        bad_err_code,
        bad_dest_plat,
        bad_dest_res,
        bad_dest_reached,
        bad_dest_sent,
        bad_dest_dropped,
        bad_dest_reconn,
        bad_dest_kbps,
        bad_dest_item,
    ];
    for (i, case) in cases.iter().enumerate() {
        let (s, _, v) = w.post(&auth, case).await;
        assert_eq!((s, v["error"]["code"].as_str()), (400, Some("invalid_field")), "case {i}: {case}");
    }
    for raw in [b"not json".to_vec(), b"[1,2]".to_vec(), b"\"str\"".to_vec(), Vec::new()] {
        let (s, _, v) = w.send_raw("/v1/stream-reports", Some(&auth), None, raw).await;
        assert_eq!((s, v["error"]["code"].as_str()), (400, Some("bad_json")));
    }
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 0);
}

#[tokio::test]
async fn parallel_uploads_cannot_exceed_db_or_memory_caps() {
    let w = Arc::new(world(Limits { per_reporter_day: 5, global_day: 100, ..limits() }).await);
    let mut tasks = Vec::new();
    let rep = hex_id(0x1111);
    for i in 1..=12u64 {
        let (w, rep) = (w.clone(), rep.clone());
        let (auth, _) = w.install();
        tasks.push(tokio::spawn(async move { w.post(&auth, &good_report(&hex_id(i), &rep)).await.0 }));
    }
    let mut ok = 0;
    for t in tasks {
        if t.await.unwrap() == 201 {
            ok += 1;
        }
    }
    assert_eq!(ok, 5, "parallel uploads respected per_reporter_day");
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 5);

    let wg = Arc::new(world(Limits { global_day: 4, per_reporter_day: 100, ..limits() }).await);
    let mut tasks = Vec::new();
    for i in 1..=10u64 {
        let wg = wg.clone();
        let (auth, _) = wg.install();
        tasks.push(tokio::spawn(
            async move { wg.post(&auth, &good_report(&hex_id(100 + i), &hex_id(200 + i))).await.0 },
        ));
    }
    let mut ok = 0;
    for t in tasks {
        if t.await.unwrap() == 201 {
            ok += 1;
        }
    }
    assert_eq!(ok, 4, "parallel uploads respected global_day");
    assert_eq!(wg.st.db.stream_reports_count().unwrap(), 4);
}

#[tokio::test]
async fn forget_removes_rows_changes_unfrozen_days_only_and_handles_none() {
    let w = world(limits()).await;
    let (auth, _) = w.install();
    let rep = hex_id(0xdead);

    // Forget with no rows is still 204.
    assert_eq!(w.forget(&auth, &rep).await.0, 204);

    // Old report (14 days ago) + today's report (0 days ago).
    let mut old = good_report(&hex_id(1), &rep);
    old["age_days"] = json!(14);
    assert_eq!(w.post(&auth, &old).await.0, 201);

    let recent = good_report(&hex_id(2), &rep);
    assert_eq!(w.post(&auth, &recent).await.0, 201);

    // Advance sweep by 2 days -> day (T - 14) is 16 days old (>15), so it freezes; day T stays unfrozen.
    let now = now_ms();
    sweep_at(&w.st, now + 2 * DAY_MS).await;

    let frozen_day = format_day(day_num_from_ms(now) - 14);
    let today = format_day(day_num_from_ms(now));
    assert!(w.st.db.health_day_rows(&frozen_day).unwrap().contains_key(&("frozen".into(), "1".into())));

    // Now forget!
    assert_eq!(w.forget(&auth, &rep).await.0, 204);
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 0, "all rows removed");

    let summary = w.admin_get("/summary?days=30").await;
    let per_day = summary["per_day"].as_array().unwrap();
    let frozen_entry = per_day.iter().find(|d| d["day"] == frozen_day).unwrap();
    let today_entry = per_day.iter().find(|d| d["day"] == today).unwrap();
    assert_eq!(frozen_entry["streams"], 1, "frozen day stays");
    assert_eq!(frozen_entry["people"], 1, "frozen people stay");
    assert_eq!(today_entry["streams"], 0, "unfrozen day cleared");
    assert_eq!(today_entry["people"], 0, "unfrozen people cleared");
}

#[tokio::test]
async fn freeze_twice_is_idempotent_late_report_lands_on_own_day_and_90_day_prune_freezes_first() {
    let w = world(limits()).await;
    let (auth, _) = w.install();
    let rep = hex_id(0xf001);

    let mut late = good_report(&hex_id(1), &rep);
    late["age_days"] = json!(14);
    let (_, _, resp) = w.post(&auth, &late).await;
    let expected_day = format_day(day_num_from_ms(now_ms()) - 14);
    assert_eq!(resp["day"], expected_day);
    assert_eq!(w.st.db.stream_report_get(&hex_id(1)).unwrap().unwrap().day, expected_day);

    // Freeze at +2 days twice -> identical health_days rows.
    let t_freeze = now_ms() + 2 * DAY_MS;
    sweep_at(&w.st, t_freeze).await;
    let first = w.st.db.health_day_rows(&expected_day).unwrap();
    sweep_at(&w.st, t_freeze).await;
    let second = w.st.db.health_day_rows(&expected_day).unwrap();
    assert_eq!(first, second);

    // At day +76 after expected_day (= +90 days from expected_day): still kept.
    let expected_day_ms = (day_num_from_ms(now_ms()) - 14) * DAY_MS;
    sweep_at(&w.st, expected_day_ms + 90 * DAY_MS).await;
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 1);

    // At +91 days: row deleted, frozen health_days kept.
    sweep_at(&w.st, expected_day_ms + 91 * DAY_MS).await;
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 0);
    assert_eq!(w.st.db.health_day_rows(&expected_day).unwrap()[&("totals".into(), "reports".into())], 1);
}

#[tokio::test]
async fn people_counts_shares_and_version_comparison_rules() {
    let w = world(limits()).await;
    let (auth, _) = w.install();

    // One person streams on 3 different days (0, 2, 10 days ago) and has 25 failed starts on day 0.
    let whale = hex_id(0x9999);
    for (idx, age) in [(1u64, 10), (2, 2), (3, 0)] {
        let mut r = good_report(&hex_id(idx), &whale);
        r["age_days"] = json!(age);
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }
    for idx in 10..35u64 {
        let mut r = good_report(&hex_id(idx), &whale);
        r["end"] = json!("failed_start");
        r.as_object_mut().unwrap().remove("cpu_avg");
        r.as_object_mut().unwrap().remove("frames");
        r.as_object_mut().unwrap().remove("late");
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }

    // Another person streams normally WITH cpu_avg = 95 (high_cpu) and 1 report without cpu_avg.
    let other = hex_id(0x8888);
    let mut hi = good_report(&hex_id(40), &other);
    hi["cpu_avg"] = json!(95);
    assert_eq!(w.post(&auth, &hi).await.0, 201);

    let summary = w.admin_get("/summary?days=30").await;
    // Only 2 distinct people total, 2 in 7d, 2 in 28d (whale streaming 28 times across days is still 1 person!).
    assert_eq!(summary["totals"]["people"], 2);
    assert_eq!(summary["totals"]["people_7d"], 2);
    assert_eq!(summary["totals"]["people_28d"], 2);

    // 25 failed starts from 1 person -> 1 person affected on failed_start, NOT 25!
    let probs = w.admin_get("/problems?days=30").await;
    let items = probs["items"].as_array().unwrap();
    let failed = items.iter().find(|p| p["problem"] == "failed_start").unwrap();
    assert_eq!(failed["streams"], 25);
    assert_eq!(failed["people"], 1);

    // high_cpu: 25 failed_start reports omitted cpu_avg; 4 reports included cpu_avg (1 hit = 95, 3 missed = 21).
    // Share MUST be 1/4 = 0.25, NOT 1/29!
    let hcpu = items.iter().find(|p| p["problem"] == "high_cpu").unwrap();
    assert_eq!(hcpu["eligible_streams"], 4);
    assert_eq!(hcpu["streams"], 1);
    assert!((hcpu["stream_share"].as_f64().unwrap() - 0.25).abs() < 1e-6);

    // Version comparison needs >= 20 people in both versions; with fewer, ready = false and explains why.
    assert_eq!(summary["version_comparison"]["ready"], false);
    assert!(summary["version_comparison"]["reason"].as_str().unwrap().contains("20"));
}

#[tokio::test]
async fn github_downloads_fetches_all_pages_respects_ua_and_leaves_no_zero_on_error() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_mode = Arc::new(AtomicUsize::new(0));
    let seen_ua = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_auth = Arc::new(AtomicUsize::new(0));

    let calls_c = calls.clone();
    let fail_c = fail_mode.clone();
    let ua_c = seen_ua.clone();
    let auth_c = seen_auth.clone();
    let app = axum::Router::new().route(
        "/repos/ArshPunisher/ferrocast/releases",
        axum::routing::get(move |headers: axum::http::HeaderMap, axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
            let calls = calls_c.clone();
            let fail = fail_c.clone();
            let ua_c = ua_c.clone();
            let auth_c = auth_c.clone();
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                if headers.contains_key(axum::http::header::AUTHORIZATION) {
                    auth_c.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(ua) = headers.get(axum::http::header::USER_AGENT).and_then(|v| v.to_str().ok()) {
                    ua_c.lock().unwrap().push(ua.to_string());
                }
                if fail.load(Ordering::Relaxed) == 1 {
                    return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({ "err": true })));
                }
                let page = q.get("page").map(String::as_str).unwrap_or("1");
                match page {
                    "1" => (
                        axum::http::StatusCode::OK,
                        axum::Json(json!([
                            { "tag_name": "v4.5.0", "draft": false, "assets": [
                                { "name": "Ferrocast_4.5.0_universal.dmg", "download_count": 100 },
                                // Fetched by every running app's update check, or not an installer at all.
                                { "name": "latest.json", "download_count": 5000 },
                                { "name": "Ferrocast.app.tar.gz", "download_count": 700 },
                                { "name": "Ferrocast_4.5.0_x64-setup.exe.sig", "download_count": 30 },
                                { "name": "SHA256SUMS.txt", "download_count": 9 },
                                { "name": "ferrocast.rb", "download_count": 4 }
                            ] },
                            { "tag_name": "v4.6.0-draft", "draft": true, "assets": [{ "name": "d.dmg", "download_count": 999 }] }
                        ])),
                    ),
                    "2" => (
                        axum::http::StatusCode::OK,
                        axum::Json(json!([
                            { "tag_name": "v4.4.1", "draft": false, "assets": [{ "name": "b.exe", "download_count": 55 }] }
                        ])),
                    ),
                    _ => (axum::http::StatusCode::OK, axum::Json(json!([]))),
                }
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });

    // Failing run leaves NO row (no zero!).
    fail_mode.store(1, Ordering::Relaxed);
    let w = world_with(limits(), GithubConfig { enabled: true, api_base: gh_base.clone(), ..GithubConfig::default() })
        .await;
    let today = day_num_from_ms(now_ms());
    assert!(sync_github_downloads_at(&w.st, today).await.is_err());
    assert!(w.st.db.health_day_rows(&format_day(today)).unwrap().is_empty(), "failure leaves no wrong 0 row");

    // Successful run fetches all pages with plain ferrocast-relay User-Agent and no token.
    fail_mode.store(0, Ordering::Relaxed);
    calls.store(0, Ordering::Relaxed);
    assert!(sync_github_downloads_at(&w.st, today).await.unwrap());
    assert_eq!(calls.load(Ordering::Relaxed), 3); // page 1, page 2, page 3 ([])
    assert_eq!(seen_auth.load(Ordering::Relaxed), 0);
    assert!(seen_ua.lock().unwrap().iter().all(|ua| ua == "ferrocast-relay"));
    assert_eq!(w.st.db.health_day_rows(&format_day(today)).unwrap()[&("github_downloads".into(), "total".into())], 155);

    // Calling again on the same day is a no-op (once a day).
    assert!(!sync_github_downloads_at(&w.st, today).await.unwrap());
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn admin_guard_on_every_route_and_tie_safe_paging() {
    let w = world(limits()).await;
    for p in ["/summary", "/problems", "/reports", &format!("/reports/{}", hex_id(1))] {
        assert_eq!(
            w.http.get(format!("{}/admin/v1/health{p}", w.base)).send().await.unwrap().status().as_u16(),
            401,
            "{p} requires token"
        );
        assert_eq!(
            w.http
                .get(format!("{}/admin/v1/health{p}", w.base))
                .bearer_auth("x".repeat(64))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401,
            "{p} rejects wrong token"
        );
        assert_eq!(
            w.http
                .get(format!("{}/admin/v1/health{p}", w.base))
                .bearer_auth(admin_token())
                .header("cf-connecting-ip", "203.0.113.1")
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            403,
            "{p} refuses proxied"
        );
    }

    // Off (503 admin_off) when RELAY_ADMIN_TOKEN is unset.
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_off = format!("http://{}", l.local_addr().unwrap());
    let cfg = Config {
        public_url: base_off.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base_off.clone(),
        kick_api_url: base_off.clone(),
    };
    let st_off = AppState::new(cfg, db).with_admin(AdminConfig::new(None, None));
    let app_off = router(st_off).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app_off).await });
    for p in ["/summary", "/problems", "/reports", &format!("/reports/{}", hex_id(1))] {
        let res = w.http.get(format!("{base_off}/admin/v1/health{p}")).bearer_auth(admin_token()).send().await.unwrap();
        assert_eq!(res.status().as_u16(), 503, "{p} is 503 when admin is off");
    }

    // 5 reports on the exact same day -> paging with limit=2 is tie-safe and returns all 5 once.
    let (auth, _) = w.install();
    for i in 1..=5u64 {
        assert_eq!(w.post(&auth, &good_report(&hex_id(i), &hex_id(100 + i))).await.0, 201);
    }
    let p1 = w.admin_get("/reports?limit=2").await;
    assert_eq!(p1["items"].as_array().unwrap().len(), 2);
    let c1 = p1["next"].as_str().unwrap();
    let p2 = w.admin_get(&format!("/reports?limit=2&before={c1}")).await;
    assert_eq!(p2["items"].as_array().unwrap().len(), 2);
    let c2 = p2["next"].as_str().unwrap();
    let p3 = w.admin_get(&format!("/reports?limit=2&before={c2}")).await;
    assert_eq!(p3["items"].as_array().unwrap().len(), 1);
    assert_eq!(p3["next"], Value::Null);
    let mut seen_ids: Vec<String> = [&p1, &p2, &p3]
        .into_iter()
        .flat_map(|p| p["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()))
        .collect();
    seen_ids.sort();
    assert_eq!(seen_ids, (1..=5u64).map(hex_id).collect::<Vec<_>>());
}

#[tokio::test]
async fn version_comparison_with_20_people_in_both_versions_and_19_vs_20_boundary() {
    let w = world(limits()).await;
    let (auth, _) = w.install();

    // 20 distinct people on 4.5.0 (2 of them have high_cpu; 1 has 25 failed starts)
    // and 19 distinct people on 4.4.1 -> must report ready: false.
    for i in 1..=20u64 {
        let rep = hex_id(1000 + i);
        let mut r = good_report(&hex_id(1000 + i), &rep);
        r["version"] = json!("4.5.0");
        if i <= 2 {
            r["cpu_avg"] = json!(90);
        }
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }
    // 24 extra failed starts from person #1 on 4.5.0 (still only 1 person for failed_start!).
    let person1 = hex_id(1001);
    for j in 1..=24u64 {
        let mut r = good_report(&hex_id(5000 + j), &person1);
        r["version"] = json!("4.5.0");
        r["end"] = json!("failed_start");
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }

    for i in 1..=19u64 {
        let rep = hex_id(2000 + i);
        let mut r = good_report(&hex_id(2000 + i), &rep);
        r["version"] = json!("4.4.1");
        if i <= 4 {
            r["cpu_avg"] = json!(92);
        }
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }

    let s1 = w.admin_get("/summary?days=30").await;
    assert_eq!(s1["version_comparison"]["ready"], false);
    assert_eq!(s1["version_comparison"]["newest"]["people"], 20);
    assert_eq!(s1["version_comparison"]["previous"]["people"], 19);

    // Add the 20th person to 4.4.1 -> now ready: true!
    let mut r20 = good_report(&hex_id(2020), &hex_id(2020));
    r20["version"] = json!("4.4.1");
    assert_eq!(w.post(&auth, &r20).await.0, 201);

    let s2 = w.admin_get("/summary?days=30").await;
    let cmp = &s2["version_comparison"];
    assert_eq!(cmp["ready"], true, "{cmp}");
    assert_eq!(cmp["reason"], Value::Null);
    assert_eq!(cmp["newest"]["version"], "4.5.0");
    assert_eq!(cmp["previous"]["version"], "4.4.1");

    let probs = cmp["problems"].as_array().unwrap();
    let hcpu = probs.iter().find(|p| p["problem"] == "high_cpu").unwrap();
    assert_eq!(hcpu["newest_people"], 2);
    assert_eq!(hcpu["newest_eligible_people"], 20);
    assert!((hcpu["newest_share"].as_f64().unwrap() - 0.1).abs() < 1e-6);
    assert_eq!(hcpu["previous_people"], 4);
    assert_eq!(hcpu["previous_eligible_people"], 20);
    assert!((hcpu["previous_share"].as_f64().unwrap() - 0.2).abs() < 1e-6);
    assert!((hcpu["delta"].as_f64().unwrap() - (-0.1)).abs() < 1e-6);

    let failed = probs.iter().find(|p| p["problem"] == "failed_start").unwrap();
    assert_eq!(failed["newest_people"], 1, "24 failed starts from 1 person still count as 1 person");
    assert!((failed["newest_share"].as_f64().unwrap() - 0.05).abs() < 1e-6);
}

#[tokio::test]
async fn problem_thresholds_and_boundaries_exact_and_obs_omits_picture_fields() {
    let w = world(limits()).await;
    let (auth, _) = w.install();

    // Boundary negatives: exactly 1.0%, below sample thresholds (999 frames, 99 dest packets),
    // cpu_avg=85, gpu_avg=90, reconnects=2.
    let mut neg = good_report(&hex_id(1), &hex_id(101));
    neg["frames"] = json!(1000);
    neg["late"] = json!(10);
    neg["skipped"] = json!(10);
    neg["cpu_avg"] = json!(85);
    neg["gpu_avg"] = json!(90);
    neg["destinations"] = json!([{ "platform": "twitch", "sent": 99, "dropped": 1, "reconnects": 2 }]);
    assert_eq!(w.post(&auth, &neg).await.0, 201);
    assert!(w.st.db.stream_report_get(&hex_id(1)).unwrap().unwrap().problems.is_empty());

    // Below min sample count even with 50% late/dropped: must NOT trigger problems or enter eligible denominator.
    let mut small = good_report(&hex_id(2), &hex_id(102));
    small["frames"] = json!(999);
    small["late"] = json!(500);
    small["skipped"] = json!(500);
    small["destinations"] = json!([{ "platform": "kick", "sent": 50, "dropped": 49 }]);
    assert_eq!(w.post(&auth, &small).await.0, 201);
    assert!(w.st.db.stream_report_get(&hex_id(2)).unwrap().unwrap().problems.is_empty());

    // Boundary positives + multi-destination dropped_frames + unclean end.
    let mut pos = good_report(&hex_id(3), &hex_id(103));
    pos["frames"] = json!(1000);
    pos["late"] = json!(11);
    pos["skipped"] = json!(11);
    pos["cpu_avg"] = json!(86);
    pos["gpu_avg"] = json!(91);
    pos["end"] = json!("unclean");
    pos["destinations"] = json!([
        { "platform": "twitch", "sent": 10000, "dropped": 0, "reconnects": 1 },
        { "platform": "youtube", "sent": 80, "dropped": 20, "reconnects": 3 }
    ]);
    assert_eq!(w.post(&auth, &pos).await.0, 201);
    let stored_pos = w.st.db.stream_report_get(&hex_id(3)).unwrap().unwrap();
    assert_eq!(
        stored_pos.problems,
        vec!["late_frames", "skipped_frames", "dropped_frames", "reconnects", "high_cpu", "high_gpu", "unclean_end",]
    );

    // Minimal OBS report without picture, frame, CPU/GPU numbers.
    let obs = json!({
        "schema": 1,
        "report_id": hex_id(4),
        "reporter": hex_id(104),
        "version": "4.5.0",
        "os": "windows",
        "arch": "x86_64",
        "via": "obs",
        "age_days": 0,
        "minutes": 60,
        "end": "normal",
        "destinations": [{ "platform": "twitch" }]
    });
    assert_eq!(w.post(&auth, &obs).await.0, 201);
    let stored_obs = w.st.db.stream_report_get(&hex_id(4)).unwrap().unwrap();
    assert_eq!(stored_obs.via, "obs");
    assert!(stored_obs.frames.is_none());
    assert!(stored_obs.problems.is_empty());

    // Confirm obs & small-sample reports didn't lower eligible_streams for late_frames (only neg & pos are eligible = 2).
    let probs = w.admin_get("/problems?days=7").await;
    let lf = probs["items"].as_array().unwrap().iter().find(|p| p["problem"] == "late_frames").unwrap();
    assert_eq!(lf["eligible_streams"], 2);
    assert_eq!(lf["streams"], 1);
    assert!((lf["stream_share"].as_f64().unwrap() - 0.5).abs() < 1e-6);
}

#[tokio::test]
async fn memory_install_ip_limits_forget_after_cap_and_retry_at_db_cap() {
    // 1. Per-install memory cap (parallel) + forget still succeeds after hitting upload cap.
    let w = Arc::new(world(Limits { per_install_day: 3, per_ip_hour: 1000, ..limits() }).await);
    let (auth, _) = w.install();
    let rep = hex_id(0x33);
    let mut tasks = Vec::new();
    for i in 1..=6u64 {
        let (w, auth, rep) = (w.clone(), auth.clone(), rep.clone());
        tasks.push(tokio::spawn(async move { w.post(&auth, &good_report(&hex_id(i), &rep)).await.0 }));
    }
    let mut ok = 0;
    let mut limited = 0;
    for t in tasks {
        match t.await.unwrap() {
            201 => ok += 1,
            429 => limited += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!((ok, limited), (3, 3));
    assert_eq!(w.forget(&auth, &rep).await.0, 204, "forget works even after upload cap hit");

    // 2. Per-IP memory cap across distinct installs.
    let wip = world(Limits { per_ip_hour: 2, per_install_day: 100, ..limits() }).await;
    for i in 1..=2u64 {
        let (a, _) = wip.install();
        let (s, ..) = wip
            .send_raw(
                "/v1/stream-reports",
                Some(&a),
                Some("198.51.100.7"),
                serde_json::to_vec(&good_report(&hex_id(i), &hex_id(i))).unwrap(),
            )
            .await;
        assert_eq!(s, 201);
    }
    let (a3, _) = wip.install();
    let (s, h, v) = wip
        .send_raw(
            "/v1/stream-reports",
            Some(&a3),
            Some("198.51.100.7"),
            serde_json::to_vec(&good_report(&hex_id(3), &hex_id(3))).unwrap(),
        )
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (429, Some("rate_limited")));
    assert!(h.get("retry-after").is_some());

    // 3. Idempotent retry of existing report_id returns 201 even at per_reporter_day & global_day caps.
    let wc = world(Limits { per_reporter_day: 1, global_day: 1, ..limits() }).await;
    let (auth, _) = wc.install();
    assert_eq!(wc.post(&auth, &good_report(&hex_id(1), &hex_id(99))).await.0, 201);
    assert_eq!(wc.post(&auth, &good_report(&hex_id(2), &hex_id(99))).await.0, 429);
    assert_eq!(wc.post(&auth, &good_report(&hex_id(1), &hex_id(99))).await.0, 201);
}

#[tokio::test]
async fn max_rows_evicts_oldest_day_first_and_freezes_before_delete() {
    let w = world(Limits { max_rows: 3, freeze_after_days: 15, ..limits() }).await;
    let (auth, _) = w.install();
    let now = now_ms();

    // Insert 1 old row directly on day T - 20 (> 15 days old) via post with age=14 then wait?
    // Even simpler: test eviction order across age_days 14, 10, 5, 0!
    for (id, age) in [(1u64, 5), (2, 14), (3, 1)] {
        let mut r = good_report(&hex_id(id), &hex_id(100 + id));
        r["age_days"] = json!(age);
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 3);

    // 4th report (age 0) evicts oldest day (report 2, age 14).
    assert_eq!(w.post(&auth, &good_report(&hex_id(4), &hex_id(104))).await.0, 201);
    assert_eq!(w.st.db.stream_reports_count().unwrap(), 3);
    assert!(w.st.db.stream_report_get(&hex_id(2)).unwrap().is_none(), "oldest day was evicted");
    assert!(w.st.db.stream_report_get(&hex_id(1)).unwrap().is_some());

    // Now simulate sweep 20 days later when remaining rows are > 15 days old and another row arrives past cap.
    let w2 = world(Limits { max_rows: 2, freeze_after_days: 15, ..limits() }).await;
    let (a2, _) = w2.install();
    // Insert a report on T - 14; then sweep_at T + 20 freezes it? Wait: sweep_at T+20 freezes T-14.
    // What if a row > 15 days old was NOT swept yet and max_rows triggers during upload?
    let old_day = format_day(day_num_from_ms(now) - 20);
    w2.st
        .db
        .c()
        .execute(
            "INSERT INTO stream_reports (report_id, reporter_hash, day, received_day, schema_version, version, os, arch, via, age_days, minutes, end_reason, destinations, problems)
             VALUES (?1, ?2, ?3, ?3, 1, '4.5.0', 'macos', 'aarch64', 'ferrocast', 0, 30, 'normal', '[]', '[]')",
            rusqlite::params![hex_id(50), sha256_hex(&hex_id(50)), old_day],
        )
        .unwrap();
    assert_eq!(w2.post(&a2, &good_report(&hex_id(51), &hex_id(51))).await.0, 201);
    assert_eq!(w2.post(&a2, &good_report(&hex_id(52), &hex_id(52))).await.0, 201);
    assert_eq!(w2.st.db.stream_reports_count().unwrap(), 2);
    assert!(w2.st.db.stream_report_get(&hex_id(50)).unwrap().is_none());
    // Must have been frozen into health_days BEFORE deletion!
    assert_eq!(w2.st.db.health_day_rows(&old_day).unwrap()[&("totals".into(), "reports".into())], 1);
}

#[tokio::test]
async fn health_days_caps_distinct_values_at_50_per_day_and_folds_rest_to_other() {
    let w = world(limits()).await;
    let (auth, _) = w.install();
    for i in 1..=55u64 {
        let mut r = good_report(&hex_id(i), &hex_id(i));
        r["version"] = json!(format!("4.5.{i}"));
        r["age_days"] = json!(14);
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }
    let now = now_ms();
    let frozen_day = format_day(day_num_from_ms(now) - 14);
    sweep_at(&w.st, now + 2 * DAY_MS).await;

    let rows = w.st.db.health_day_rows(&frozen_day).unwrap();
    let ver_rows: Vec<(&String, &i64)> =
        rows.iter().filter_map(|((n, v), c)| (n == "version").then_some((v, c))).collect();
    assert_eq!(ver_rows.len(), 50, "at most 50 version entries per day");
    let total_sum: i64 = ver_rows.iter().map(|(_, c)| **c).sum();
    assert_eq!(total_sum, 55);
    let other_count = rows[&("version".into(), "other".into())];
    assert_eq!(other_count, 6);
}

#[tokio::test]
async fn github_off_by_default_size_cap_and_timeout_leave_no_zero() {
    let hits = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(AtomicUsize::new(0));
    let hits_c = hits.clone();
    let mode_c = mode.clone();

    let app = axum::Router::new().route(
        "/repos/ArshPunisher/ferrocast/releases",
        axum::routing::get(move || {
            let hits = hits_c.clone();
            let mode = mode_c.clone();
            async move {
                hits.fetch_add(1, Ordering::Relaxed);
                match mode.load(Ordering::Relaxed) {
                    1 => {
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        "[]".to_string()
                    }
                    2 => "x".repeat(2048),
                    _ => "not json".to_string(),
                }
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    let today = day_num_from_ms(now_ms());

    // Off by default -> 0 HTTP requests made.
    let w_off =
        world_with(limits(), GithubConfig { enabled: false, api_base: gh_base.clone(), ..GithubConfig::default() })
            .await;
    assert!(!sync_github_downloads_at(&w_off.st, today).await.unwrap());
    assert_eq!(hits.load(Ordering::Relaxed), 0);

    // Timeout -> error, no row written, summary shows null downloads.
    mode.store(1, Ordering::Relaxed);
    let w_to = world_with(
        limits(),
        GithubConfig {
            enabled: true,
            api_base: gh_base.clone(),
            timeout: std::time::Duration::from_millis(50),
            ..GithubConfig::default()
        },
    )
    .await;
    assert!(sync_github_downloads_at(&w_to.st, today).await.is_err());
    assert!(w_to.st.db.health_day_rows(&format_day(today)).unwrap().is_empty());
    assert_eq!(w_to.admin_get("/summary?days=7").await["totals"]["downloads"], Value::Null);

    // Response size cap exceeded -> error, no row written.
    mode.store(2, Ordering::Relaxed);
    let w_sz = world_with(
        limits(),
        GithubConfig { enabled: true, api_base: gh_base, max_bytes: 512, ..GithubConfig::default() },
    )
    .await;
    assert!(sync_github_downloads_at(&w_sz.st, today).await.is_err());
    assert!(w_sz.st.db.health_day_rows(&format_day(today)).unwrap().is_empty());
}

#[tokio::test]
async fn streamed_over_cap_without_content_length_slow_body_408_and_bad_forget() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let w = world(Limits { body_timeout: std::time::Duration::from_millis(200), ..limits() }).await;
    let (auth, _) = w.install();
    let addr = w.base.trim_start_matches("http://").to_string();

    // Chunked body over 8 KB (no Content-Length header) -> 413 too_large.
    let chunk_data = "x".repeat(MAX_BODY + 100);
    let mut cs = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let req_head = format!(
        "POST /v1/stream-reports HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {auth}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{chunk_data}\r\n0\r\n\r\n",
        chunk_data.len()
    );
    cs.write_all(req_head.as_bytes()).await.unwrap();
    let mut chunk_reply = String::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut buf = vec![0u8; 4096];
        loop {
            match cs.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    chunk_reply.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if chunk_reply.contains("too_large") {
                        break;
                    }
                }
            }
        }
    })
    .await;
    assert!(chunk_reply.starts_with("HTTP/1.1 413"), "{chunk_reply}");
    assert!(chunk_reply.contains("too_large"), "{chunk_reply}");

    // Stalled body -> 408 request_timeout.
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "POST /v1/stream-reports HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {auth}\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{{\"a\":"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let mut reply = String::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut buf = vec![0u8; 2048];
        while !reply.contains("request_timeout") {
            match s.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => reply.push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
    })
    .await;
    assert!(reply.starts_with("HTTP/1.1 408"), "{reply}");

    // Bad forget payloads -> 400.
    for bad in [json!({}), json!({ "reporter": "bad" }), json!({ "reporter": hex_id(1), "extra": 1 })] {
        let (s, _, v) =
            w.send_raw("/v1/stream-reports/forget", Some(&auth), None, serde_json::to_vec(&bad).unwrap()).await;
        assert_eq!((s, v["error"]["code"].as_str()), (400, Some("invalid_field")));
    }
}

#[tokio::test]
async fn admin_filters_bad_queries_and_missing_report_ids() {
    let w = world(limits()).await;
    let (auth, _) = w.install();

    let mut r1 = good_report(&hex_id(1), &hex_id(10));
    r1["version"] = json!("4.5.0");
    r1["os"] = json!("macos");
    r1["cpu_avg"] = json!(95);

    let mut r2 = good_report(&hex_id(2), &hex_id(20));
    r2["version"] = json!("4.4.1");
    r2["os"] = json!("windows");
    r2["end"] = json!("failed_start");

    assert_eq!(w.post(&auth, &r1).await.0, 201);
    assert_eq!(w.post(&auth, &r2).await.0, 201);

    let f_prob = w.admin_get("/reports?problem=high_cpu").await;
    assert_eq!(f_prob["items"].as_array().unwrap().len(), 1);
    assert_eq!(f_prob["items"][0]["id"], hex_id(1));

    let f_os = w.admin_get("/reports?os=windows&version=4.4.1").await;
    assert_eq!(f_os["items"].as_array().unwrap().len(), 1);
    assert_eq!(f_os["items"][0]["id"], hex_id(2));

    let p_ver = w.admin_get("/problems?days=7&version=4.4.1").await;
    assert_eq!(p_ver["total_streams"], 1);

    for bad in [
        "/summary?days=0",
        "/summary?days=91",
        "/problems?days=0",
        "/problems?days=91",
        "/problems?version=bad%0a",
        "/problems?version=bad%20x",
        "/reports?problem=nope",
        "/reports?os=solaris",
        "/reports?limit=0",
        "/reports?limit=201",
        "/reports?before=not-a-cursor",
        "/reports?before=2026-02-30:1",
    ] {
        let (s, _, b) = w.admin_raw(bad).await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!((s, v["error"]["code"].as_str()), (400, Some("bad_query")), "{bad}");
    }

    for missing in ["/reports/not-hex", &format!("/reports/{}", hex_id(999))] {
        let (s, _, b) = w.admin_raw(missing).await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")), "{missing}");
    }
}

#[tokio::test]
async fn people_are_counted_from_kept_reports_only_after_a_forget_of_a_frozen_day() {
    let w = world(limits()).await;
    let (auth, _) = w.install();
    for n in 1..=20u64 {
        let mut r = good_report(&hex_id(5000 + n), &hex_id(n));
        r["age_days"] = json!(14);
        r["cpu_avg"] = json!(if n == 1 { 95 } else { 21 });
        assert_eq!(w.post(&auth, &r).await.0, 201);
    }
    w.st.db.stream_report_sweep(day_num_from_ms(now_ms()) + 3, &limits()).unwrap();
    assert_eq!(w.forget(&auth, &hex_id(1)).await.0, 204);

    let summary = w.admin_get("/summary?days=30").await;
    assert_eq!(summary["totals"]["streams"], 20, "frozen stream totals stay");
    assert_eq!(summary["totals"]["people"], 19, "only people whose reports are kept");
    let problems = w.admin_get("/problems?days=30").await;
    assert_eq!(problems["total_people"], 19);
    for list in [&summary["problems"], &problems["items"]] {
        let cpu = list.as_array().unwrap().iter().find(|p| p["problem"] == "high_cpu").unwrap();
        assert_eq!((&cpu["streams"], &cpu["eligible_streams"]), (&json!(1), &json!(20)));
        // Both halves of the share come from the same people: never a frozen 1 over 19 kept.
        assert_eq!((&cpu["people"], &cpu["eligible_people"]), (&json!(0), &json!(19)));
        assert_eq!(cpu["people_share"], 0.0);
    }
}

#[test]
fn a_full_rate_limiter_stays_bounded_and_still_lets_new_keys_in() {
    let l = SlidingLimiter::<u32>::new(1_000, 3);
    for k in 0..3 {
        l.take(k, 1, i64::from(k)).unwrap();
    }
    l.take(9, 1, 10).unwrap();
    let kept = l.entries.lock().unwrap();
    assert_eq!(kept.len(), 3, "never more than max_keys");
    assert!(!kept.contains_key(&0), "the longest unused key goes");
    drop(kept);
    assert!(l.take(2, 1, 11).is_err(), "the others keep their limit");
}

#[tokio::test]
async fn an_unfinished_list_of_github_releases_is_never_saved() {
    let app = axum::Router::new().route(
        "/repos/ArshPunisher/ferrocast/releases",
        axum::routing::get(|| async {
            axum::Json(json!([{ "tag_name": "v4.5.0", "assets": [{ "name": "a.dmg", "download_count": 7 }] }]))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    let w =
        world_with(limits(), GithubConfig { enabled: true, api_base, max_pages: 2, ..GithubConfig::default() }).await;
    let today = day_num_from_ms(now_ms());
    assert!(sync_github_downloads_at(&w.st, today).await.is_err());
    assert!(w.st.db.health_day_rows(&format_day(today)).unwrap().is_empty());
}
