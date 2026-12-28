# Sponsor Desk and Creator Page

Status: being built, 28 Dec 2026. Two parts, in this order, because the first needs no server.

## What a streamer gets

1. **Sponsor Desk.** Add a sponsor: name, picture or short clip, link, how often it shows and for how long. While live, Ferrocast shows it by itself. After the stream there is a report to send to the brand.
2. **Creator Page.** The tip page grows into one page: live now, next stream, tips, menu, and a "Work with me" part with real numbers.

We never touch sponsor money and never find sponsors for anyone.

## Part 1: Sponsor Desk (on the PC, no relay change)

First version, kept small on purpose:

- **S1 One picture, no video clips.** A clip can talk over the streamer and needs its own sound rules. PNG, JPEG or WebP.
- **S2 Counts only what a viewer could see.** At least half of the picture inside the canvas, at least 50% opacity, in the scene on air, item visible. Preview counts nothing. The app can't tell whether another layer covers it, so the report shows one program screenshot per showing and says so.
- **S3 Counted per platform.** Time counts for a platform only while its own output is connected and sending. Twitch down for 20 minutes means 20 minutes less for Twitch, not for YouTube. Recording alone counts nothing. Time cut by Oops comes off.
- **S4 Viewers from the same minutes.** Average viewers per platform are taken only from samples inside the showings, never the stream's peak, and never added up across platforms.
- **S5 Simple timer.** Show now, Hide, and "every N minutes for N seconds". It waits while a Ferrocast alert is on screen and during Oops or Be right back. It can't see alerts from other tools or guess what a scene called "AFK" means, and doesn't pretend to. It says when fewer showings happened than planned.
- **S6 A label that can't be removed or shrunk.** Drawn inside the sponsor picture at a fixed minimum size and contrast, picked from set words in the stream's language ("Ad", "Paid partnership", "Werbung", "Collaboration commerciale" and so on), not free text. A reminder before going live to say it aloud and to switch on the platform's paid promotion setting. The app never claims this makes a stream legal.
- **S7 Clock and crashes.** Durations use a steady clock, not the wall clock. A showing is written when it starts and every few seconds after, so a crash loses seconds, not the log.
- **S8 The report is one self-contained HTML file**, made on the PC. It says "Measured by Ferrocast on the streamer's computer" beside minutes and "Reported by Twitch / YouTube / Kick" beside viewers. Never "verified" or "guaranteed". Light, plain words, readable on a phone and on paper. A showing no viewer saw (Oops took it back) is not in it.
- **S9 No link field yet**: a picture in a video can't be clicked. It comes with part 2, a QR code or a chat command.

Order: the counter (pure, tested with a fake clock) → the layer in the Studio → the report → screens.

## Part 2: Creator Page (needs the relay)

- **C1 Same address as the tip page.** Nothing moves; a streamer without it sees no change.
- **C2 Off until switched on**, part by part. Viewer numbers are never public by default.
- **C3 "Live now"** comes from the PC's own link to the relay and goes away when that link does. Saying "offline" wrongly is better than saying "live" wrongly.
- **C4a First check the platforms' terms.** YouTube, Twitch and Kick limit how long their numbers may be kept and how they may be shown. Not checked yet; public numbers wait for that.
- **C4 Numbers for brands**: averages over the last 28 days from stream history, with the date and "from Ferrocast". They come from the streamer's PC, so they are not called verified until the relay reads them from the platforms itself.
- **C6 Sponsor links open directly, not through our address.** A scammer's link behind our own domain could get every streamer's tip page flagged as unsafe. So no click count at first; if brands ask for one, it gets its own separate domain, with a way to report and block links.
- **C7 Script-free page**, same security rules as the tip page today.

Needs the owner's yes before it is built into the live relay: a new table and a deploy.

## Before building part 1

- Ask 5 to 10 streamers whether they have sponsors and what those ask for. Both research reports say small streamers may have none.
- Ask 2 or 3 brands or agencies what proof they accept.
- Decide the free and Pro line. Suggested: free while it is new, Pro only once brands accept the report.
- Have the disclosure words checked for India, the US, the UK and the EU. The list in S6 is a start, not legal advice.

The owner approved building both parts on 28 Dec 2026 before those talks. Free/Pro line for now: Sponsor Desk free, Creator Page parts Pro.

## Contract: Sponsor Desk (PC, `/api/v1/sponsors`, never open to a phone, a mod or a producer)
- `Sponsor {id, name, label, position, size, every_min|null, show_s, enabled, has_image, image_version}`. `label`: `ad | sponsored | paid_partnership`
  plus `language` (`en de fr es pt it hi`); the drawn words come from a fixed table. `position`: `top_left | top_right | bottom_left |
  bottom_right`; `size`: `small | medium | large`; `every_min` 5 to 180; `show_s` 5 to 120; name up to 60 characters; at most 20 sponsors.
  `place`: `{x, y, w} | null` (28 Dec): fractions of the picture, top left corner and width; the height follows the card. `null`
  means `position` and `size` count. Clamped inside the picture, `w` at most 0.6 and never narrower than the width where the
  label has its smallest allowed size (S6). Not on the vertical picture.
- `GET /sponsors` → `{sponsors, showing: {id, since, until}|null, waiting: "alert"|"oops"|"brb"|"offline"|null, due: {id, at}|null}`;
  `POST /sponsors` → 201; `PUT /sponsors/{id}`; `DELETE /sponsors/{id}` 204; `PUT /sponsors/{id}/image` (raw PNG, JPEG or WebP up to 10 MB: 413,
  415, 422 corrupt); `GET /sponsors/{id}/image`.
- `POST /sponsors/{id}/show` → the same answer as `GET /sponsors`; 409 `not_ready` without a picture or a Studio; `POST /sponsors/hide`.
- `GET /sponsors/reports` → `[{session_id, sponsor_id, sponsor, started_at, ended_at, shown, planned, seconds}]`, newest first;
  `seconds` is a map of platform to seconds on screen (`{"twitch": 60, "youtube": 58}`), `ended_at` is null while the stream still runs.
  `GET /sponsors/reports/{session_id}/{sponsor_id}` → the HTML file (S8), as a download.
- Live frame `sponsors`: the answer of `GET /sponsors`, when it changes.
- A recording set to "Same as stream" is the stream's own encode, so the sponsor picture is in that file too. Every other recording,
  the vertical canvas, the virtual camera and replays never have it.

## Contract: Creator Page (relay `/v1/pro/tips/creator`, PC `/api/v1/tips/creator`)
- `GET`, `PUT` → `{live: bool, next: {on, at|null, title}, work: {on, text, contact|null}, links: {on, items: [{platform, url}]}}`; `DELETE` puts
  all off. Title up to 80, text up to 600, contact an email address or an https link, links up to 6, https only, hosts of the platform named
  (`twitch youtube kick instagram x tiktok discord facebook`). `at` is text, RFC 3339 with the streamer's own UTC offset on that date
  (`"2027-03-14T20:00:00+05:30"`), never a number and never `Z` unless the streamer's zone is UTC. The part hides 2 hours after `at`.
- On the tip page (same address, no scripts): "Live now" with links only while the PC's link to the relay says so; the next stream with a
  time every viewer can read (UTC and the streamer's own zone); "Work with me" with one contact button (opens directly, C6).
- Public viewer numbers are NOT in this version (C4a). The page shows none.
- Pro feature flag `creator_page` in the relay's list and the app's `ProFeatures`. Pro ending hides the parts, the tip page stays.

Reviewed by Neon on 28 Dec 2026; the smaller first version, the per platform counting, the fixed label and dropping our own redirect come from that review.
