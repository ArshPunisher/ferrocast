//! Relay HTTP upload and forget client for opt-in stream reports.
//!
//! Security & privacy rules:
//! - Debug builds never upload unless `FERROCAST_STREAM_REPORTS_DEV=1` AND the relay URL host is
//!   a loopback address (`localhost`, `127.0.0.1`, `::1`).
//! - Raw URLs, install credentials, report contents, or raw reqwest errors are NEVER logged.

use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;

use super::body::{ChoiceState, encode_upload_bytes};
use super::store::{
    ChoiceLoad, MAX_AGE_DAYS, StoredReport, day_from_ms, is_current_reporter, load_choice, load_queue, prune_queue,
    save_choice, save_queue, stream_reports_dir,
};
use crate::{Engine, now};

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_RETRY_AFTER_SECS: u64 = 60;
const MAX_RETRY_AFTER_SECS: u64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadStepOutcome {
    Done,
    SentOne,
    DroppedBad,
    KeepGoingLater,
}

/// Returns true iff `url`'s host is loopback (`localhost`, `127.0.0.1`, `::1`, or any loopback IP).
pub(crate) fn is_loopback_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Pure dev-build send gate. Release builds always send; debug builds only send when
/// `FERROCAST_STREAM_REPORTS_DEV=1` and the target relay URL is loopback.
pub(crate) fn sending_allowed_with(debug_build: bool, dev_env: Option<&str>, relay_url: &str) -> bool {
    if !debug_build {
        return true;
    }
    dev_env.is_some_and(|v| v.trim() == "1") && is_loopback_url(relay_url)
}

pub(crate) fn parse_retry_after_secs(headers: &HeaderMap) -> u64 {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, MAX_RETRY_AFTER_SECS))
        .unwrap_or(DEFAULT_RETRY_AFTER_SECS)
}

impl Engine {
    fn stream_report_dev_gate_allows(&self, relay_url: &str) -> bool {
        #[cfg(test)]
        {
            let override_val = self.inner.stream_report.test_dev_env();
            if let Some(val) = override_val {
                return sending_allowed_with(cfg!(debug_assertions), val, relay_url);
            }
        }
        let env_val = std::env::var("FERROCAST_STREAM_REPORTS_DEV").ok();
        sending_allowed_with(cfg!(debug_assertions), env_val.as_deref(), relay_url)
    }

    pub(crate) fn stream_report_sending_allowed(&self, relay_url: &str) -> bool {
        !self.inner.stream_report.is_sending_blocked() && self.stream_report_dev_gate_allows(relay_url)
    }

    /// Tells the relay to forget what still waits for that, then sends the queued reports.
    pub(crate) async fn stream_report_sync(&self) {
        let dir = stream_reports_dir(&self.inner.data_dir);
        let pending = {
            let _io = self.inner.stream_report.io_lock.lock().await;
            tokio::task::spawn_blocking(move || match load_choice(&dir) {
                ChoiceLoad::Loaded(rec) => rec.pending_forgets(),
                ChoiceLoad::Corrupt => Vec::new(),
            })
            .await
            .unwrap_or_default()
        };
        if !pending.is_empty() {
            let _op = self.inner.stream_report.upload_op.lock().await;
            self.try_forget_reporters_locked(&pending).await;
        }
        self.flush_stream_reports().await;
    }

    /// Uploads queued reports sequentially while `choice == on`, nothing is streaming, and no
    /// forget request or rate-limit window is active. Each HTTP POST runs under `upload_op` so a
    /// concurrent `PUT /choice { "choice": "off" }` waits cleanly for an in-flight POST and stops
    /// any remaining reports right after.
    pub(crate) async fn flush_stream_reports(&self) {
        while !self.inner.stream_report.is_sending_blocked()
            && matches!(
                self.upload_one_queued_report().await,
                UploadStepOutcome::SentOne | UploadStepOutcome::DroppedBad
            )
        {}
    }

    async fn upload_one_queued_report(&self) -> UploadStepOutcome {
        if self.inner.stream_report.is_sending_blocked() {
            return UploadStepOutcome::Done;
        }
        let _op = self.inner.stream_report.upload_op.lock().await;
        if self.inner.stream_report.is_sending_blocked() {
            return UploadStepOutcome::Done;
        }

        let Ok(url) = self.relay_url() else {
            return UploadStepOutcome::Done;
        };
        if !self.stream_report_sending_allowed(&url) {
            return UploadStepOutcome::Done;
        }
        if self.stream_report_is_streaming() {
            return UploadStepOutcome::Done;
        }
        if let Some(until) = self.inner.stream_report.retry_until()
            && Instant::now() < until
        {
            return UploadStepOutcome::KeepGoingLater;
        }

        let dir = stream_reports_dir(&self.inner.data_dir);
        let today_day = day_from_ms(now().0);
        let candidate: Option<StoredReport> = {
            let _io = self.inner.stream_report.io_lock.lock().await;
            tokio::task::spawn_blocking(move || {
                let ChoiceLoad::Loaded(choice) = load_choice(&dir) else {
                    return None;
                };
                if choice.choice != ChoiceState::On || choice.has_pending_forgets() {
                    return None;
                }
                let mut q = load_queue(&dir, today_day);
                q.retain(|r| is_current_reporter(r, &choice));
                let first = q.first().cloned();
                let _ = save_queue(&dir, &q);
                first
            })
            .await
            .unwrap_or(None)
        };
        let Some(report) = candidate else {
            return UploadStepOutcome::Done;
        };

        let age_days = u32::try_from(today_day.saturating_sub(report.ended_day).clamp(0, MAX_AGE_DAYS)).unwrap_or(0);
        let Some(body) = encode_upload_bytes(&report.body, age_days) else {
            tracing::warn!("stream_report: queued report exceeded max size; dropping");
            return if self.remove_queued_report(&report.id).await {
                UploadStepOutcome::DroppedBad
            } else {
                UploadStepOutcome::KeepGoingLater
            };
        };

        let Ok(auth) = self.relay_auth().await else {
            tracing::info!("stream_report: relay auth unavailable, keeping queued report");
            return UploadStepOutcome::KeepGoingLater;
        };

        if self.stream_report_is_streaming() {
            return UploadStepOutcome::Done;
        }

        let endpoint = format!("{}/v1/stream-reports", url.trim_end_matches('/'));
        let res = self
            .relay_http_with_timeout(UPLOAD_TIMEOUT)
            .post(endpoint)
            .bearer_auth(auth)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;

        let resp = match res {
            Ok(r) => r,
            Err(e) => {
                tracing::info!(timeout = e.is_timeout(), "stream_report: relay upload unreachable");
                return UploadStepOutcome::KeepGoingLater;
            }
        };

        let status = resp.status().as_u16();
        match status {
            200 | 201 | 204 => {
                if self.remove_queued_report(&report.id).await {
                    UploadStepOutcome::SentOne
                } else {
                    tracing::warn!("stream_report: couldn't remove uploaded report from queue; stopping flush");
                    UploadStepOutcome::KeepGoingLater
                }
            }
            400 | 413 => {
                tracing::warn!(status, "stream_report: relay rejected report; dropping");
                if self.remove_queued_report(&report.id).await {
                    UploadStepOutcome::DroppedBad
                } else {
                    tracing::warn!("stream_report: couldn't remove rejected report from queue; stopping flush");
                    UploadStepOutcome::KeepGoingLater
                }
            }
            429 => {
                let wait = parse_retry_after_secs(resp.headers());
                tracing::info!(status, wait_secs = wait, "stream_report: rate limited, keeping queued report");
                self.inner.stream_report.set_retry_until(Instant::now() + Duration::from_secs(wait));
                UploadStepOutcome::KeepGoingLater
            }
            _ => {
                tracing::info!(status, "stream_report: relay upload deferred, keeping queued report");
                UploadStepOutcome::KeepGoingLater
            }
        }
    }

    async fn remove_queued_report(&self, report_id: &str) -> bool {
        let dir = stream_reports_dir(&self.inner.data_dir);
        let id = report_id.to_string();
        let today_day = day_from_ms(now().0);
        let _io = self.inner.stream_report.io_lock.lock().await;
        tokio::task::spawn_blocking(move || {
            let mut q = load_queue(&dir, today_day);
            let before = q.len();
            q.retain(|r| r.id != id);
            if q.len() != before {
                let pruned = prune_queue(q, today_day);
                save_queue(&dir, &pruned)
            } else {
                true
            }
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) async fn try_forget_reporters_locked(&self, reporters: &[String]) {
        for rep in reporters {
            let _ = self.try_forget_reporter_locked(rep).await;
        }
    }

    /// Sends any persisted `to_forget` reporter deletion request to the relay. Clears `reporter`
    /// only when the relay accepts it (`2xx`); otherwise leaves it persisted to retry on next start.
    /// Caller holds `upload_op` or ensures sequential access.
    pub(crate) async fn try_forget_reporter_locked(&self, reporter: &str) -> bool {
        let Ok(url) = self.relay_url() else {
            return false;
        };
        if !self.stream_report_dev_gate_allows(&url) {
            return false;
        }
        let Ok(auth) = self.relay_auth().await else {
            tracing::info!("stream_report: relay auth unavailable for forget, will retry");
            return false;
        };
        let payload = serde_json::json!({ "reporter": reporter });
        let Ok(body) = serde_json::to_vec(&payload) else {
            return false;
        };
        let endpoint = format!("{}/v1/stream-reports/forget", url.trim_end_matches('/'));
        let res = self
            .relay_http_with_timeout(UPLOAD_TIMEOUT)
            .post(endpoint)
            .bearer_auth(auth)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;

        let status = match res {
            Ok(r) => r.status().as_u16(),
            Err(e) => {
                tracing::info!(timeout = e.is_timeout(), "stream_report: relay forget unreachable, will retry");
                return false;
            }
        };

        if (200..300).contains(&status) {
            let dir = stream_reports_dir(&self.inner.data_dir);
            let expected = reporter.to_string();
            let _io = self.inner.stream_report.io_lock.lock().await;
            let _ = tokio::task::spawn_blocking(move || {
                if let ChoiceLoad::Loaded(mut rec) = load_choice(&dir)
                    && rec.mark_forgotten(&expected)
                {
                    let _ = save_choice(&dir, &rec);
                }
            })
            .await;
            true
        } else {
            tracing::info!(status, "stream_report: relay forget deferred, will retry");
            false
        }
    }
}
