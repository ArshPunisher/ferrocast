# Producer Seat: a friend runs the show from a browser

Pro. The streamer sends one link. The friend opens it, sees and hears the show, and changes scenes,
sound and alerts while the streamer plays. Nothing to install. Planned 28 Dec 2026, reviewed by
Neon the same day (its points are worked in); not built.

## What we have
Phone remote (Pro F2): one-use links, a tunnel, two roles checked on the relay and again on the PC,
an audit log, 20 calls a second a device. Guest calls: WebRTC straight between browser and PC
(`crates/guest`, str0m).

## Decisions
- **P1 A third role, `producer`,** in both scope files, written from nothing as a list of what is
  allowed (not taken from `STUDIO_CONTROL_ALLOWED`, which holds undo, crop and record). First version:
  scenes, volume and mute, replay save, markers, alert pause, skip and replay, Oops, BRB, reading chat.
  Paths with `..` or an encoded slash are refused before matching.
- **P2 Never for a producer:** starting or ending the stream or a recording, destinations and keys,
  titles, settings, undo and redo, crop and position, showing hidden items, sources being added or
  edited, the virtual camera, files, tips and their private words, notes about viewers, Pro, accounts,
  other devices.
- **P3 Answers of its own.** A producer gets small answers made for this screen (ids, names, live, mute,
  volume, levels), for calls and live events alike. Nothing is stripped from a bigger answer.
- **P4 The picture and the sound** go straight from PC to browser over WebRTC: one small encode of
  its own (H.264 baseline, 540p, 30 a second, no reordering, at most 1.5 Mbps, less when the line is busy)
  plus the program's sound. It runs only while somebody watches. The stream's own H.264 is not reused:
  browsers can't play its reordered frames, a lost packet would wait 2 s for a keyframe, and its
  bitrate would eat the streamer's upload.
- **P5 Private scenes and sounds.** The streamer can mark a scene or a sound "Private". The producer
  can't pick, hear or unmute it, and the picture is blank while a private scene is on air. Scenes
  that show a whole screen start as private.
- **P6 Talkback is not in the first version.** Instead: five silent cues ("Check mic", "Check camera",
  "Too loud", "Wrap up", "Look at chat") that show on the Studio screen only.
- **P7 The streamer is always in charge.** After the streamer touches a scene or a fader, a producer's
  change to the same thing is refused for 3 s. One button and one hotkey remove the producer, which
  cuts control and picture at once.
- **P8 One seat.** A new link replaces the old one after one question.
- **P9 The link** is taken by pressing "Join" on the page (opening it, as chat apps do for a preview, uses
  nothing up). That browser stays in after a reload. It ends with the stream, after 8 hours at most, or
  when removed. Everything a producer does is in the audit log, by name.
- **P10 If the connection drops,** the show stays as it is. Oops and BRB stay on.
- **P11 Without Pro** links can't be made. If Pro ends during a stream, the seat stays until it ends.
- **P12 Calls.** Reading comes over one live connection. Faders send at most 8 changes a second. Oops,
  BRB and mute are never refused for sending too much.

## Open: the owner decides
- **A direct picture shows the streamer's internet address (IP) to the friend.** The page that makes the
  link says so. Hiding it, and reaching friends on mobile networks that block direct calls, needs a
  relay for video (TURN), which costs money per hour watched. Without it: a still every second through
  the tunnel, no sound, and the screen says so.

## Screens
- **Producer (browser, computer or phone):** the picture on top with one line under it (live, time, bitrate,
  lost frames), scenes as big buttons, a small mixer with levels, Oops, BRB and alert buttons, chat beside it
  (below on a phone). The sound of the picture can be muted. On a phone, BRB asks for a second tap.
- **Streamer (Studio):** one button, "Producer": make a link, copy it, see who is in, remove them.

## Tests
Every route against the role on both sides; every answer and event a producer can get, searched for
secrets, paths and private scenes; a link opened by a preview, used, expired, removed and replaced; a
reload; removal while a picture plays; the streamer and the producer changing the same thing at the same
moment; a lost connection during Oops; a blocked direct path; the stream's frames and bitrate unchanged
while a producer watches; Pro ending in the middle.
