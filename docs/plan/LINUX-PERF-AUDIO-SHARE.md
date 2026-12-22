# Linux: pickers every start, no mic monitoring, missed frames (22 Dec 2026)

Evidence: the run of 22 Dec 17:46–17:49 UTC (`fc-dev/logs/ferrocast.log`), the KDE portal
journal, the permission store, `screencast-tokens.json`, `top`.

## 1. "I can't hear my voice"

**Root cause (sure).** Monitoring isn't built on Linux at all. Every piece of it is
`cfg(any(macos, windows))`:
- `ferrocore`: `lib.rs:65` (`mod monitor`), `engine.rs` (the field, `set_monitoring`,
  `monitoring_stats`), `audio_thread.rs` (`SetMonitor`, the `Feeder`, `DropFeeder`), and
  `mix.rs:1285`;
- `studio`: `stage.rs` 941, 4751, 4758 and 4773;
- `Cargo.toml:38`: cpal is a dependency on macOS and Windows only.

So the headphone button does nothing on Linux, and the app opened no playback stream. The mic
itself works: its meter moves.

**Fix.**
- Build monitoring on Linux too: add `target_os = "linux"` to those gates, and cpal to Linux's
  dependencies. That adds `alsa` and `alsa-sys` to the Linux build; both are already in
  Cargo.lock and the local cache, and need the owner's OK.
- cpal's ALSA host reaches PipeWire through `pipewire-alsa` (installed).
- Test: `monitoring_plays_from_the_engine_start` on Linux.

## 2. Three share pickers on every start

**What happens.** Each screen or window source opens its own portal session at once, so three
KDE dialogs stack and nothing shows which source each one is for.

**Facts.**
- Restore keys now: window `…859d`, which still has a token that the portal had already
  deleted; screen `…4511#1797881550`, keyed by "Pick again", with no token; screen `…6cb9`,
  with no token.
- No token has been written since 01:02 (local) on 22 Dec, though shares were picked later
  (02:25, and the recording). The permission store holds only the 01:02 entry. So `Start` has
  returned no `restore_token` since then.
- KDE keeps a screen by its position (`"1920x0"`). It keeps a window by app id plus a fuzzy
  title match, and with no match the picker shows again. So a window whose title changes (a
  browser, a terminal) always asks again; that is KDE's design.
- The dev app runs as `org.kde.konsole` (it was started from a terminal), so its permissions
  are Konsole's.

**Unknown.** Why `Start` returned no `restore_token` after 01:02. Candidates: KDE answering
without `restore_data` (the "Allow… next time" box, or stacked dialogs), or the frontend not
persisting it. The logs can't tell, because the app logs nothing about tokens.

**Fix.**
1. Log, at info, without the token's value: token sent yes/no, and token returned yes/no plus
   `persist_mode` from `Start`. Then one test by the owner shows which of the two is the cause.
2. One picker at a time across all sources (a global queue in place of the per-key `Picking`
   lock), and the waiting time doesn't count toward the engine's open limit. The Studio names
   the source the picker is for.
3. After that test: fix the real cause, or, if it is KDE's, say so plainly.

## 3. Missed frames ("Your computer is falling behind")

**Facts.**
- Drawing a frame takes 0.06–0.2 ms, yet 1–25 frames are missed every 5 s.
- Frame stages: `poll` p99 34 ms (max 76), `tail` p99 12 ms (max 60), `preview` mean 26 ms,
  p99 131 ms.
- Audio thread: mix average 2–6 ms, p99 10–52 ms, max 132 ms for one mic (RNNoise, expander,
  compressor, limiter), against 21 ms blocks.
- Machine: load 18 on 8 cores. Java (Gradle / Android Studio) takes about 5 cores and runs at
  nice −4 (ananicy). There is a qemu emulator, Firefox, and 8.8 GB in swap.

**Root causes.**
1. **The preview readback stalls the GPU queue (sure, in code).** `compose.rs` `read_planes`
   calls `device.poll(wait_indefinitely)` after each preview copy, about 30 times a second,
   and makes a new 5 MB buffer each time. A blocking poll waits for all queued GPU work and
   holds wgpu's fence lock, which `queue.submit` on the render thread needs. That is the
   `poll`/`tail` stall on the render thread and the 26 ms preview mean.
2. **No thread priority on Linux (sure, in code).** macOS gets QoS and Windows gets
   MMCSS/priority (`engine.rs` ~6030, ~6180), Linux nothing. Under load, the render, audio and
   encode threads wait behind Java at nice −4, so frames and sound blocks come late. Last
   night this made the sound encoder fall more than 3 s behind and split the recording.
3. **The preview's pixel conversion runs on the GTK main thread** (`apps/desktop/src/
   linux_preview.rs:133`, `rgba_to_cairo`, about 1.3 M pixels at 30 fps). It competes with the
   webview, which took 3.6 s to reach Studio tasks at start.
4. **The machine was overloaded by other apps.** No app can fully fix this. The banner was
   right.

**Fix.**
1. Asynchronous readback: two kept buffers. Map frame N with no wait, hand over N−1 when its
   map has finished (one frame later, 33 ms), and use only `PollType::Poll`. No blocking poll on
   the preview path.
2. Linux priorities: render and encode threads get high priority through RealtimeKit
   (`org.freedesktop.RealtimeKit1.MakeThreadHighPriority`, over the zbus already used). The
   audio thread gets `MakeThreadRealtime` at a low RT priority, falling back to high priority,
   then to `setpriority`. A failure is logged once and never fatal. No new dependency.
3. Convert pixels in the sink, on the engine's preview thread, not on the GTK thread.

## Not in this round
- The window thread's 3.6 s at start (engine open on the main thread) affects all platforms.
- The cost of the mic's RNNoise: measure again after the priority fix.

## Check
`cargo fmt`, clippy `-D warnings`, the tests of ferrocore, studio and desktop. A release build,
then the owner records the same three sources at 60 fps. Compare missed frames, `poll`,
`preview`, audio p99, splits, and the token log lines.

## Done (22 Dec, uncommitted)
- **Monitoring on Linux.** The gates are open and cpal is built on Linux; CI installs
  `libasound2-dev`. `monitoring_plays_from_the_engine_start` passes on Linux.
- **Async preview readback.** Three kept slots, `Poll` only, and the copy into cairo's byte order
  now happens on the preview thread (`preview.rs` `Ring`, `begin_`/`finished_preview_readback`).
- **Linux priority.** The frame loop, encoders, the sound mix and the sound helpers get nice −11
  through RealtimeKit, falling back to `setpriority` (`linux/priority.rs`). Real time was tried
  and dropped: with RealtimeKit's `RLIMIT_RTTIME` of 200 ms, one slow mix would kill the app.
- **Pickers.** One at a time for all sources. The watchdog doesn't time out a screen while a
  picker is up. The token is logged without its value (`asking to share`, `the desktop's answer
  to the share`).
