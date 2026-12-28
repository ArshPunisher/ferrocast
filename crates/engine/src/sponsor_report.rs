//! Self-contained single-file Sponsor Desk HTML report generator (S2, S4, S5, S6, S8).

use std::collections::BTreeMap;

use base64::Engine as _;
use ferrocast_store::repo::sponsors::{ShowingReportRow, SponsorReportRow};

use crate::sponsor_counter::{SponsorLabel, SponsorLang, disclosure_text};

/// Escapes all HTML-significant characters in user/external data to prevent injection.
pub(crate) fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Safe download filename (ASCII `[a-z0-9_-]`) preserving human readability without header injection.
pub(crate) fn report_filename(session: &SponsorReportRow) -> String {
    let slug: String = session
        .sponsor
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(40)
        .collect();
    let slug = if slug.is_empty() { "sponsor".to_string() } else { slug };
    let sid: String =
        session.session_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(48).collect();
    format!("sponsor-report-{slug}-{sid}.html")
}

pub(crate) fn platform_display_name(raw: &str, dest_names: &BTreeMap<String, String>) -> String {
    match raw {
        "twitch" => "Twitch".into(),
        "youtube" => "YouTube".into(),
        "kick" => "Kick".into(),
        "facebook" => "Facebook".into(),
        "x" => "X".into(),
        "instagram" => "Instagram".into(),
        other if other.starts_with("custom:") => {
            let label = dest_names.get(other).map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("Custom server");
            html_escape(label)
        }
        other => html_escape(other),
    }
}

/// `45 s`, `1 min 30 s`, `1 h 5 min`.
fn length(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    match (h, m, s) {
        (0, 0, s) => format!("{s} s"),
        (0, m, 0) => format!("{m} min"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, 0, _) => format!("{h} h"),
        (h, m, _) => format!("{h} h {m} min"),
    }
}

/// The day (`28 Dec 2026`) and the time (`10:49`), both in UTC.
fn day_and_time(ms: i64) -> (String, String) {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let total_secs = ms.div_euclid(1000);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(total_secs.div_euclid(86_400));
    let month = usize::try_from(month - 1).ok().and_then(|m| MONTHS.get(m)).copied().unwrap_or("");
    (format!("{day} {month} {year}"), format!("{:02}:{:02}", sec_of_day / 3600, sec_of_day % 3600 / 60))
}

/// `28 Dec 2026, 10:49 to 11:50 UTC`; the end's day is named only when it is another one.
fn when(start: i64, end: Option<i64>) -> String {
    let (day, from) = day_and_time(start);
    match end.map(day_and_time) {
        None => format!("{day}, from {from} UTC"),
        Some((d, to)) if d == day => format!("{day}, {from} to {to} UTC"),
        Some((d, to)) => format!("{day}, {from} to {d}, {to} UTC"),
    }
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    // Howard Hinnant's civil-from-days conversion around 1970-01-01.
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m, d)
}

fn allowed_screenshot_data_url(mime: Option<&str>, blob: Option<&[u8]>) -> Option<String> {
    let bytes = blob.filter(|b| !b.is_empty())?;
    let safe_mime = match mime? {
        "image/jpeg" => "image/jpeg",
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        _ => return None,
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{safe_mime};base64,{encoded}"))
}

/// Builds a single self-contained HTML report for one sponsor session (S2, S4, S5, S6, S8).
///
/// The streamer sends it to the brand: plain words, readable on a phone and on paper. A showing
/// that no viewer saw (Oops took it back, nothing was connected) is not in it. It says who
/// measured what, and never "verified" or "guaranteed".
pub(crate) fn build_html_report(session: &SponsorReportRow, showings: &[ShowingReportRow]) -> String {
    let sponsor = html_escape(&session.sponsor);
    let when_live = when(session.started_at, session.ended_at);
    let label = match (SponsorLabel::parse(&session.sponsor_label), SponsorLang::parse(&session.sponsor_language)) {
        (Ok(lbl), Ok(lng)) => html_escape(disclosure_text(lbl, lng)),
        _ => html_escape(&session.sponsor_label),
    };

    let mut rows = String::new();
    for (plat, &secs) in session.seconds.iter().filter(|(_, s)| **s > 0) {
        let name = platform_display_name(plat, &session.dest_names);
        let viewers = session
            .viewers
            .get(plat)
            .and_then(|v| v.average())
            .map_or_else(|| "Not available".to_string(), |n| n.to_string());
        rows.push_str(&format!("<tr><td>{name}</td><td>{}</td><td>{viewers}</td></tr>", length(secs)));
    }
    let table = if rows.is_empty() {
        "<p>The sponsor was not shown on this stream.</p>".to_string()
    } else {
        format!(
            "<table><thead><tr><th>Platform</th><th>Time shown</th><th>Average viewers</th></tr></thead>\
<tbody>{rows}</tbody></table>\
<p class=\"note\">Time: Measured by Ferrocast on the streamer&#39;s computer.<br>\
Viewers: Reported by Twitch / YouTube / Kick while the sponsor was on screen.</p>"
        )
    };
    let times = |n: u32| if n == 1 { "1 time".to_string() } else { format!("{n} times") };
    let shown = if session.shown < session.planned {
        format!("{} of {} planned times", session.shown, session.planned)
    } else {
        times(session.shown)
    };

    let mut pictures = String::new();
    for sh in showings.iter().filter(|sh| sh.seconds.values().any(|&s| s > 0)) {
        let (_, from) = day_and_time(sh.started_at);
        let seen: Vec<String> = sh
            .seconds
            .iter()
            .filter(|(_, s)| **s > 0)
            .map(|(p, &s)| {
                let name = platform_display_name(p, &session.dest_names);
                match sh.viewers.get(p).and_then(|v| v.average()) {
                    Some(n) => format!("{name} {}, {n} viewers on average", length(s)),
                    None => format!("{name} {}", length(s)),
                }
            })
            .collect();
        let picture = allowed_screenshot_data_url(sh.screenshot_mime.as_deref(), sh.screenshot_blob.as_deref())
            .map_or_else(
                || "<div class=\"none\">No picture</div>".to_string(),
                |url| format!("<img src=\"{url}\" alt=\"{sponsor} on the stream at {from} UTC\">"),
            );
        pictures.push_str(&format!(
            "<figure>{picture}<figcaption><b>{from} UTC</b><br>{}</figcaption></figure>",
            seen.join("<br>")
        ));
    }
    let pictures = if pictures.is_empty() {
        String::new()
    } else {
        format!(
            "<h2>On the stream</h2><div class=\"shots\">{pictures}</div>\
<p class=\"note\">Taken from the stream&#39;s own picture during each showing. Ferrocast can&#39;t tell whether \
something else covered the sponsor.</p>"
        )
    };

    format!(
        "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"color-scheme\" content=\"light\">\
<title>{sponsor}: sponsor report</title>\
<style>\
*{{box-sizing:border-box}}\
body{{margin:0;padding:48px 24px;background:#fff;color:#16181d;\
font:16px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif}}\
main{{max-width:760px;margin:0 auto}}\
h1{{margin:0;font-size:32px;line-height:1.2;letter-spacing:-.02em;overflow-wrap:anywhere}}\
h2{{margin:48px 0 16px;font-size:20px}}\
p{{margin:0}}\
.when{{margin-top:8px;color:#5b616e}}\
dl{{display:flex;flex-wrap:wrap;gap:16px 48px;margin:32px 0}}\
dt{{font-size:14px;color:#5b616e}}\
dd{{margin:0;font-size:22px;font-weight:600}}\
table{{width:100%;border-collapse:collapse;font-variant-numeric:tabular-nums}}\
th,td{{padding:12px 12px 12px 0;text-align:left;border-bottom:1px solid #e3e5ea;overflow-wrap:anywhere}}\
th{{font-size:14px;font-weight:500;color:#5b616e}}\
.note{{margin-top:12px;font-size:14px;color:#5b616e}}\
.shots{{display:grid;grid-template-columns:repeat(auto-fill,minmax(min(100%,320px),1fr));gap:24px}}\
figure{{margin:0;break-inside:avoid}}\
img,.none{{display:block;width:100%;border-radius:8px}}\
.none{{padding:64px 16px;text-align:center;background:#f3f4f6;color:#5b616e}}\
figcaption{{margin-top:8px;font-size:14px;overflow-wrap:anywhere}}\
@media print{{body{{padding:0}}}}\
</style></head><body><main>\
<h1>{sponsor}</h1><p class=\"when\">Sponsor report, {when_live}</p>\
<dl><div><dt>Shown</dt><dd>{shown}</dd></div><div><dt>Label on screen</dt><dd>{label}</dd></div></dl>\
{table}{pictures}\
</main></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ferrocast_store::repo::sponsors::{PlatformViewerSample, ShowingReportRow, SponsorReportRow};

    use super::*;

    #[test]
    fn s8_html_report_escapes_hostile_strings_embeds_screenshots_and_uses_exact_wording() {
        let mut secs = BTreeMap::new();
        secs.insert("twitch".into(), 90);
        secs.insert("youtube".into(), 45);
        let mut viewers = BTreeMap::new();
        viewers.insert("twitch".into(), PlatformViewerSample { sum: 300, samples: 2 });
        viewers.insert("youtube".into(), PlatformViewerSample { sum: 120, samples: 2 });

        let session = SponsorReportRow {
            session_id: "sess<script>1".into(),
            sponsor_id: "sp1".into(),
            sponsor: "Acme <script>alert('xss')</script> & \"Co\"".into(),
            sponsor_label: "ad".into(),
            sponsor_language: "en".into(),
            started_at: 1_735_344_000_000,
            ended_at: Some(1_735_347_600_000),
            shown: 1,
            planned: 3,
            seconds: secs.clone(),
            dest_names: BTreeMap::new(),
            viewers: viewers.clone(),
        };
        let showings = vec![ShowingReportRow {
            id: "sh1".into(),
            session_id: session.session_id.clone(),
            sponsor_id: "sp1".into(),
            sponsor_name: session.sponsor.clone(),
            sponsor_label: "ad".into(),
            sponsor_language: "en".into(),
            started_at: 1_735_344_060_000,
            ended_at: Some(1_735_344_080_000),
            manual: false,
            planned_s: 20,
            seconds: secs,
            viewers,
            screenshot_mime: Some("image/jpeg".into()),
            screenshot_blob: Some(b"\xff\xd8\xff\xe0test-jpg".to_vec()),
            finalized: true,
        }];

        let html = build_html_report(&session, &showings);

        // Escaping & script-free output.
        assert!(!html.contains("<script"), "raw <script> must be escaped");
        assert!(html.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt; &amp; &quot;Co&quot;"));

        // Exact S8 attribution phrases and forbidden words check.
        assert!(html.contains("Measured by Ferrocast on the streamer&#39;s computer"));
        assert!(html.contains("Reported by Twitch / YouTube / Kick"));
        let lower = html.to_ascii_lowercase();
        assert!(!lower.contains("verified"), "report must never say verified");
        assert!(!lower.contains("guaranteed"), "report must never say guaranteed");

        // Embedded screenshot data URI, S2 caveat, and S5 planned vs shown callout.
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8\xff\xe0test-jpg");
        assert!(html.contains(&format!("src=\"data:image/jpeg;base64,{expected_b64}\"")));
        assert!(html.contains("tell whether something else covered the sponsor"));
        assert!(html.contains("1 of 3 planned times"));
        assert!(html.contains("28 Dec 2024, 00:00 to 01:00 UTC"), "{html}");
        assert!(html.contains("<td>Twitch</td><td>1 min 30 s</td><td>150</td>"));
    }

    #[test]
    fn custom_destination_names_replace_raw_ids_and_zeroed_oops_ghosts_hidden() {
        let mut secs = BTreeMap::new();
        secs.insert("custom:c_alt".into(), 30);
        secs.insert("custom:c_gone".into(), 10);
        let mut dest_names = BTreeMap::new();
        dest_names.insert("custom:c_alt".into(), "OwnCast Box".into());
        let mut zero_ghost_viewers = BTreeMap::new();
        zero_ghost_viewers.insert("twitch".into(), PlatformViewerSample { sum: 0, samples: 0 });
        let session = SponsorReportRow {
            session_id: "sess1".into(),
            sponsor_id: "sp1".into(),
            sponsor: "Acme".into(),
            sponsor_label: "ad".into(),
            sponsor_language: "en".into(),
            started_at: 1_735_344_000_000,
            ended_at: Some(1_735_347_600_000),
            shown: 1,
            planned: 1,
            seconds: secs,
            dest_names,
            viewers: BTreeMap::new(),
        };
        let showings = vec![ShowingReportRow {
            id: "sh1".into(),
            session_id: "sess1".into(),
            sponsor_id: "sp1".into(),
            sponsor_name: "Acme".into(),
            sponsor_label: "ad".into(),
            sponsor_language: "en".into(),
            started_at: 1_735_344_060_000,
            ended_at: Some(1_735_344_080_000),
            manual: true,
            planned_s: 20,
            seconds: BTreeMap::new(),
            viewers: zero_ghost_viewers,
            screenshot_mime: None,
            screenshot_blob: None,
            finalized: true,
        }];
        let html = build_html_report(&session, &showings);
        assert!(html.contains("OwnCast Box"), "HTML report must use custom destination display name");
        assert!(html.contains("Custom server"), "deleted/unnamed custom server must fall back to Custom server");
        assert!(!html.contains("custom:c_alt"), "raw custom:<id> must never appear in HTML report");
        assert!(!html.contains("custom:c_gone"), "raw custom:<id> must never appear in HTML report");
        // The brand never reads about a showing that Oops took back.
        assert!(!html.contains("<figure>") && !html.contains("Twitch 0") && !html.contains("00:01"));
    }

    #[test]
    fn lengths_and_times_read_like_a_person_wrote_them() {
        let l: Vec<String> = [45, 60, 90, 3600, 3900].into_iter().map(length).collect();
        assert_eq!(l, ["45 s", "1 min", "1 min 30 s", "1 h", "1 h 5 min"]);
        let t = 1_735_428_600_000; // 28 Dec 2024, 23:30 UTC
        assert_eq!(when(t, None), "28 Dec 2024, from 23:30 UTC");
        assert_eq!(when(t, Some(t + 3_600_000)), "28 Dec 2024, 23:30 to 29 Dec 2024, 00:30 UTC");
    }
}
