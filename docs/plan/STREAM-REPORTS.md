# Stream reports (opt-in), plan and contract

Owner's yes: 28 Dec 2026 (opt-in reports, new table on the relay, new privacy wording). Ships in the big release. Nothing here is deployed.

## Goal
Know how many people stream with Ferrocast and what goes wrong for them: dropped or late frames, reconnects, failed starts, heavy CPU/GPU, unclean ends, per version and system.

## Rules
1. **Off until a yes.** The choice is `unset` (default) | `on` | `off`. `unset` and `off` send nothing. It is **not** part of the general settings: it has its own route, so `PATCH /settings`, an import or a backup from another PC can never switch it on.
2. **One question, once**, after the first stream ends (never during a stream, never over another dialog): "Share how your streams run?" with **Yes** and **No** of the same size and "See what's sent", which shows the exact JSON of the stream that just ended. A failed start, and a first stream that crashed (asked at the next start, after the crash question), count as a first stream too: those are the ones we most need. Closing it = not answered; it is not asked again, and Settings > Backups and data (section Privacy) has the switch.
3. **What you see is what is sent**: the preview and the upload are the same saved bytes.
4. **Closed fields only.** Numbers, booleans and values from fixed lists. No free text except the graphics card name (cleaned, 64 characters). Never: names, channel, titles, chat, keys, server addresses, email, IP, paths, raw error text, start time, time zone, country, scene or source names.
5. **Reporter id**: 128 random bits made when the first report is built (so the preview is exact), not derived from the install id or account, and thrown away with that report on No. `off` first stops an upload on its way (waits for it to end), then asks the relay to forget everything sent under it (kept as "to forget" and retried at each start until it works), then erases it. The relay stores only its SHA-256, so reading the table is not enough to delete or fake somebody's reports. A later yes makes a new one.
6. **Only the PC's own window** can read the preview or change the choice: `GET /api/v1/stream-reports` -> `{ choice, ask, preview }`, `PUT /api/v1/stream-reports/choice` `{ "choice": "on|off" }`, `POST /api/v1/stream-reports/asked`. No phone, producer or API key: refused like `/diagnostics/pending-report`, and denied in all three scope lists (`crates/server/src/routes/remote_scope.rs`, `crates/relay/src/remote/scope.rs`, `ferrocast-web/packages/api/src/remote.ts`), with a test that a key and a paired phone cannot turn it on.
7. **Development builds never send** (debug builds, unless `FERROCAST_STREAM_REPORTS_DEV=1` with a local relay), so our tests don't count as people.
8. Reporting never slows or breaks a stream: failures are logged and ignored, sending happens after the stream ends.

## App (crates/engine/src/stream_report.rs)
- **Session**, two ways in, one report per stream:
  - `via: "ferrocast"`: Go live's own destinations. Opens when the first one starts sending or tries to; closes when Go live ends the stream. A destination dropping and coming back stays one session. (Platform "live" events alone would miss a stream key without an account and a start that fails.)
  - `via: "obs"`: a platform says live and Go live has no destination running (OBS sends straight to the platform). Only length and platforms are known; the picture and frame fields are left out.
  - If Go live starts while an `obs` session is open, the session becomes `ferrocast`.
- **Sampling** every 5 s from the engine's stats. Counters are the difference from the session's start (they count since the engine started, and restart at 0 if the engine restarts: add up, never negative). **Reconnects** need a new running total in the forwarder (`golive/src/push.rs`): today `attempt` goes back to 0 when the connection returns, so a sampler would read 0. `dropped` and `sent` belong to one forwarder run: add up over restarts of a destination. CPU/GPU/memory/upload: average and peak.
- **Checkpoint** to disk when the session opens and every 30 s (temp file, flush, rename; one `report_id` from the start; removed before the finished report is queued, so one stream is never both `normal` and `unclean`), so a crash or power cut becomes a report with `end: "unclean"` at the next start.
- **Queue**: at most 10 unsent reports, 14 days, sent after the stream and at the next start; the same `report_id` on a retry. While `unset`, only the newest one is kept (for the preview).
- Sessions under 30 s that reached every platform without an error are not reported (a quick test); all others are.
- The yes names the `report_id` that was shown; a newer stream's report is not sent on a yes for an older one's preview, it goes after the next stream like all later ones.

### Body of `POST /v1/stream-reports` (at most 8 KB)
```json
{ "schema": 1, "report_id": "32 hex", "reporter": "32 hex",
  "version": "4.5.0", "os": "macos|windows|linux", "os_version": "15.2", "arch": "aarch64|x86_64",
  "cpu_cores": 10, "memory_gb": 16, "gpu": "Apple M4", "gpu_vendor": "apple|nvidia|amd|intel|other|software",
  "via": "ferrocast|obs", "age_days": 0, "minutes": 95, "end": "normal|failed_start|unclean",
  "width": 1920, "height": 1080, "fps": 60, "vertical": false,
  "encoder": "hardware|software", "codec": "h264|hevc|av1",
  "frames": 334800, "late": 12, "skipped": 0, "engine_restarts": 0, "source_restarts": 1,
  "cpu_avg": 21, "cpu_peak": 48, "gpu_avg": 30, "gpu_peak": 71, "memory_peak_mb": 900,
  "destinations": [ { "platform": "twitch|youtube|kick|custom", "reached": true, "sent": 334000, "dropped": 40,
      "reconnects": 2, "kbps_avg": 5900, "result": "ok|gave_up|refused", "errors": ["network_lost"] } ] }
```
- `minutes` is rounded to 5 (a start under 5 minutes says 0 to 4). `age_days` (0 to 14) is how long the report waited on the PC when it is sent, so the relay counts it on the day of the stream; it is the one field filled in at sending, and the preview shows it as 0.
- `destinations`: at most 8. A share is only worked out with enough to go by: dropped of (sent + dropped) with 100 or more, late and skipped of `frames` with 1,000 or more.
- `errors` codes: `network_lost`, `connect_failed`, `timeout`, `dns`, `tls`, `refused_key`, `refused_other`, `server_closed`, `slow_upload`, `other`. Raw text is never kept.
- `problems` are not in the body: the relay works them out from the numbers when it stores the report: `late_frames` (>1 %), `skipped_frames` (>1 %), `dropped_frames` (>1 %), `reconnects` (>=3), `high_cpu` (avg >85), `high_gpu` (avg >90), `failed_start`, `unclean_end`.
- Unknown numbers are left out, never 0.
- Answers: 201 (also for a repeated `report_id`), 400 `invalid_field`, 401, 413, 429 with `Retry-After`, 503. `POST /v1/stream-reports/forget` `{ "reporter": "…" }` -> 204, also when none (a POST, because proxies may drop a DELETE's body).

### Local routes (PC's own window only)
- `GET /api/v1/stream-reports` -> `{ "choice": "unset|on|off", "ask": true, "report": { "id": "<report_id>", "text": "<exact JSON, pretty printed>" } | null, "forgetting": false }`
  - `ask` is true only while the choice is `unset`, a first report waits, nothing is streaming and it has not been asked. `report` is the newest one (also for "See what's sent" in Settings). `forgetting` is true while the relay still has to be told to delete.
- `POST /api/v1/stream-reports/asked` -> 204. Sent when the question is shown, so it is never shown twice.
- `PUT /api/v1/stream-reports/choice` `{ "choice": "on|off", "report_id": "<shown id>" | null }` -> the same body as GET. `on` with a `report_id` also sends that one report; without one (from Settings) only later streams are sent. 400 for another value.
- The uploaded bytes are this JSON in compact form with the same fields and values, `age_days` aside.
- Live frame `stream_reports` `{ "ask": true }` when the question becomes due. In `PC_ONLY_FRAMES` of both scope files.

## Relay (crates/relay/src/stream_reports/)
- Install auth like the other app routes, used only to stop abuse. **The install id is not stored with a report**, and this route writes no log line that holds both the install id and the reporter or report id. The wording on the privacy page is "not stored with the report", because the server's short technical logs (14 days) do hold an account id and address for requests in general.
- A report row holds the **day** it arrived, not the time (the time would give away when somebody streams).
- Limits: per install 20 a day and per address 60 an hour (memory; a stored per-install counter would tie an install to its reports), and from the database, so a restart can't loosen them: 5,000 reports a day in all, 30 a day per reporter, 500,000 rows kept (oldest day first out). Installs are free to make, so the numbers can be faked: the page says "reports", and shows a day far above its usual level as suspicious.
- Migration **24** (new tables only): `stream_reports` (one row per report, 90 days) and `health_days` (day, name, value, count: totals without any id, kept). Only checked values become a name or value there: known systems and platforms, versions that look like ours (`4.5.0`), at most 50 different values a day per name, the rest as `other`; graphics card names stay in the report rows. Different people can't be added up over days, so people per day, per week and per 28 days are each counted from the rows and saved as their own total. A day is frozen 15 days later (the app may send up to 14 days late); until then it is counted live. Deleting a reporter removes the rows and changes days that are not frozen; frozen totals hold no id and stay. The GitHub download counts, read once a day, go in `health_days` too.
- Admin routes for the Control Center, same guard as the crash reports: `GET /admin/v1/health/summary?days=30`, `GET /admin/v1/health/problems?days=30&version=`, `GET /admin/v1/health/reports?problem=&version=&os=&before=`, `GET /admin/v1/health/reports/{id}`.
- Summary: reporters per day and week, streams and hours per day, versions, systems, platforms, share of streams with each problem and how many people, newest version against the one before (share of **people** with each problem, only with 20 or more people each; one person retrying a bad key must not look like a regression). A report without a number is left out of that number's share, downloads per day.

## Control Center
Page "Health" for Ferrocast: the worst problems first with people affected, streams and people per day, versions and systems. Owner and admin only for single reports.

## Website and app text (before the release)
- privacy.astro: the summary list, "The desktop app", "What the relay receives", a new "Stream reports" section, "Why we use your data". docs/submit-to-store: "zero usage telemetry" line. Check faq.ts and showcase.ts.

## Work order
1. Relay + admin routes (free now). 2. Privacy text (free now). 3. App engine + server routes (after the Sponsor Desk worker leaves crates/engine). 4. Question and Settings switch in the dashboard. 5. Control Center API and page. 6. One real test: stream to the local relay, say yes, see it on the page, switch off, see it gone.

## Reviews
Advisor and Neon, 28 Dec 2026. Not taken: hours of random delay before sending (only the day is stored, and it would lose reports), a stored per-install counter (it would tie an install to its reports), keeping the unanswered preview in memory only (a crashed first stream must survive the restart; it stays on the person's own PC, like the last five streams already do).
