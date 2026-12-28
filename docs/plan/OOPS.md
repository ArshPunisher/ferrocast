# Oops: take back the last seconds before viewers see them

Free. The stream runs a few seconds behind. Press Oops and what is still held is thrown away;
viewers see the cover for as long, then the stream goes on. Nothing leaves the PC.

## What exists
`Delayed` (`crates/studio/src/own.rs`) holds the encoded tags for `delay_s`, one per output
(main, vertical, each quality group). `DRAINS` + `discard_delay()` reach a stream's tail only.

## Decisions
Reviewed by Neon and the advisor on 28 Dec 2026; their points are worked in.

- **O1 The delay.** Oops needs `delay_s` of 5 or more. A switch in Go live sets 8 and remembers
  it. Off (the default) changes nothing for anyone: none of this code is reached.
- **O2 The cut.** At the press every held tag except codec headers goes, on every output at once
  (one lock over the list of outputs, held only while their state changes, never while sending).
  New tags are dropped until the next keyframe, tracked per video track. Memory shrinks.
- **O3 Order.** An armed stream encodes without frame reordering (`bframes` off), so sending order
  and showing order are the same and a cut can't make time go back.
- **O4 The cover.** The gap is always filled: a frozen player is bad, and servers hang up after
  about 10 s of nothing. When an armed stream starts, a second short session with the same settings
  draws the cover for one keyframe interval. Kept: one whole closed group of at least two frames,
  and one steady silent frame per audio track (not the encoder's first ones). It is only used when
  its codec header equals the stream's byte for byte; a reshape that brings a new header makes a new
  cover. No cover, no Oops: the button is off and says why before going live. The last picture is
  never repeated: it may show what is being taken back.
- **O5 Pace.** Encoded tags keep coming in while the cover shows, so `Delayed::send` paces it:
  each call first sends the cover tags that are due, then deals with the new tag. No extra thread.
  Audio times are counted in samples (1024 / rate), not added up in rounded milliseconds.
- **O6 The way back.** The first kept keyframe goes out when it is `delay_s` old, as always. The
  cover stops at its last tag before that time; audio at or before the last sent time is dropped.
  Outputs come back at their own next keyframe, at most one interval (2 s) apart. No forced
  keyframe: the engine has none today and it isn't needed.
- **O7 Edges.** A press during the cover drops what is held by then; the cover goes on unbroken.
  Before the first tag went out: the held ones go, no cover. While the tail drains: the rest is cut.
- **O8 What it can't do.** Older than the delay is already out. The recording and the replay on
  the PC keep it (in the (i)). OBS mode: button hidden.
- **O9 Reach.** `POST /studio/stream/oops` -> `{ cut_ms, back_ms }`; 409 `not_armed`, 409
  `not_live`. Hotkey, Stream Deck and chat automations through the existing action list (chat only
  for moderators, at most once in 10 s). Phones may press it (it only takes away).
- **O10 The button.** In the live bar, only while armed. After the press it is a ring that runs
  down to the time the stream is back. No question first: speed is the point.

## First: a spike, before any UI
One H.264 and one HEVC stream on VideoToolbox, x264 and FFmpeg's encoders: is a second session's
header byte-equal, and does ffmpeg decode the joined file (live, cover x4, live) with no errors,
also when the cut falls right after a keyframe? If a hardware encoder fails this, Oops is off there.

## Tests
Unit on `Delayed` with a made-up clock: nothing held is ever sent after a cut; the first real tag is
a keyframe; times only rise across cut, cover and return, for every audio track; headers survive; two
presses; an empty queue; a press before the start and while the tail drains; a new header drops the
old cover; with Oops off the tags sent are the same as today. Real encoders: the spike, kept as a test.
