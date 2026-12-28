# Sponsor Desk and Creator Page

Status: plan, 28 Dec 2026. No code yet. Two parts, in this order, because the first needs no server.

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
- **S8 The report is one self-contained HTML file**, made on the PC. It says "Measured by Ferrocast on the streamer's computer" beside minutes and "Reported by Twitch / YouTube / Kick" beside viewers. Never "verified" or "guaranteed".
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

Reviewed by Neon on 28 Dec 2026; the smaller first version, the per platform counting, the fixed label and dropping our own redirect come from that review.
