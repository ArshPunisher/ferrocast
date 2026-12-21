<p align="center">
  <a href="https://ferrocast.clearcraftlabs.com"><img src="docs/media/banner.webp" alt="Ferrocast: go live everywhere, own everything. The Ferrocast dashboard with a new subscriber alert." width="100%"></a>
</p>

<p align="center">
  <a href="https://github.com/ArshPunisher/ferrocast/releases/latest"><img src="https://img.shields.io/github/v/release/ArshPunisher/ferrocast?style=flat-square&color=ffa424&labelColor=101216&label=download" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-GPL--3.0-33d4ff?style=flat-square&labelColor=101216" alt="GPL-3.0 licence"></a>
  <img src="https://img.shields.io/badge/macOS%20%C2%B7%20Windows%20%C2%B7%20Linux-eef0f4?style=flat-square&labelColor=101216&label=runs%20on" alt="Runs on macOS, Windows and Linux">
  <img src="https://img.shields.io/badge/engine-Ferrocore%20(Rust)-eef0f4?style=flat-square&labelColor=101216&logo=rust&logoColor=white" alt="Engine: Ferrocore, written in Rust">
</p>

<p align="center">
  <b>The free, open-source stream studio with multistreaming built in.</b><br>
  Scenes, alerts, chat and moderation for Twitch, YouTube, Kick and Facebook, in one app on your own computer.
</p>

<p align="center">
  <a href="https://github.com/ArshPunisher/ferrocast/releases/latest"><b>Download</b></a>
  &nbsp;&nbsp;|&nbsp;&nbsp;
  <a href="https://ferrocast.clearcraftlabs.com"><b>Website</b></a>
  &nbsp;&nbsp;|&nbsp;&nbsp;
  <a href="CHANGELOG.md"><b>What's new</b></a>
  &nbsp;&nbsp;|&nbsp;&nbsp;
  <a href="#questions"><b>Questions</b></a>
</p>

<br>

## In one line

Ferrocast is a complete streaming app: a studio with scenes and sources, multistreaming, alerts and overlays, one chat for every platform, moderation and a chatbot. It runs on **Ferrocore**, its own video and sound engine written in Rust. It does **not** use OBS or libobs, and it needs no plugins. It's free, GPL-3.0, and works without a Ferrocast account.

## Go live everywhere at once

Press one button and your stream goes to Twitch, YouTube, Kick and Facebook together, wide and vertical at the same time. Your title, thumbnail and description go to every platform in one go. Any other service works too: add your own **RTMP, SRT, RIST or WHIP** server.

No paid plan and no plugin are needed to multistream. Ferrocast sends each platform its own copy straight from your computer, so your upload speed needs to cover every stream you send.

<p align="center"><img src="docs/media/shot-studio.webp" alt="The Studio's Go live tab with Twitch, YouTube and Kick switched on" width="88%"></p>

## A full studio, built in

- **Scenes and sources:** cameras, screen and window capture, images, text, browser sources, media, countdowns and audio visualisers.
- **Studio Mode:** preview a scene, then cut or fade it live.
- **Recording and replay buffer:** MKV, MP4, MOV or FLV.
- **Hardware encoding:** NVIDIA NVENC, AMD AMF, Intel Quick Sync and Apple VideoToolbox, or x264. H.264 and HEVC.
- **Sound:** a mixer, noise removal and VST plugins.
- **Video effects:** colour key (green screen), background removal, LUTs and filters.
- **Extras:**
  - A virtual camera, so other apps can use your scene.
  - NDI in and out.
  - Guests who join from a browser.

Already happy with OBS? Keep it. Point OBS at Ferrocast and still get the alerts, the shared chat and multistreaming.

## Alerts that look like yours

Themes, alerts and widgets that play the real thing, on stream or in OBS. Use one as it is, change its style in a few clicks, or write your own HTML and CSS.

<table>
  <tr>
    <td width="50%"><img src="docs/media/alert-fires.gif" alt="An alert playing on stream" width="100%"></td>
    <td width="50%"><img src="docs/media/shot-designs.webp" alt="The Designs page with starting-soon themes" width="100%"></td>
  </tr>
</table>

## All your chats, one ban button

Twitch, YouTube, Kick and Facebook chat in one feed. Ban a spammer once and they're gone from Twitch, YouTube and Kick. On Facebook you can remove their comments, because Facebook doesn't let apps ban viewers from a Page. One panic button locks chat everywhere it can during a hate raid.

<table>
  <tr>
    <td width="50%"><img src="docs/media/shot-chat.webp" alt="Chat from three platforms in one feed, with the event list" width="100%"></td>
    <td width="50%"><img src="docs/media/ban-everywhere.gif" alt="One ban removing a spammer from every platform" width="100%"></td>
  </tr>
</table>

## More, with no add-ons

<table>
  <tr><td width="26%"><b>Show styles</b></td><td>Just go live, or a countdown and starting scene first. Ending your stream runs the ending.</td></tr>
  <tr><td width="26%"><b>Live captions</b></td><td>On screen as you talk, in many languages, made on your computer.</td></tr>
  <tr><td width="26%"><b>Voice control</b></td><td>Say "clip that", "brb", "switch to" a scene, or start a recording.</td></tr>
  <tr><td width="26%"><b>Clips</b></td><td>Subtitled, with vertical copies ready for Shorts and Reels.</td></tr>
  <tr><td width="26%"><b>Follow my face</b></td><td>The vertical stream keeps you, or the action, in the middle.</td></tr>
  <tr><td width="26%"><b>A scene per game</b></td><td>Open a game and its scene comes up on its own.</td></tr>
  <tr><td width="26%"><b>Ready check</b></td><td>Your mic, cameras, captures and disk are checked when the Studio starts, and it recovers if it crashes.</td></tr>
  <tr><td width="26%"><b>Your phone</b></td><td>Open the same dashboard on your phone, over your Wi-Fi or with a free account.</td></tr>
  <tr><td width="26%"><b>Tips, bot, goals</b></td><td>A tip page, chat commands, points and goals, all yours to export.</td></tr>
</table>

Captions, voice control and follow my face need a Mac for now.

## How it compares

| | Ferrocast | OBS Studio |
|---|---|---|
| Price | Free | Free |
| Open source | Yes (GPL-3.0) | Yes (GPL-2.0) |
| Video engine | Ferrocore (own, Rust) | libobs |
| Multistream to several platforms | Built in | Needs a plugin |
| Wide and vertical at the same time | Built in | Needs a plugin |
| One chat for every platform | Built in | No |
| One ban on Twitch, YouTube and Kick | Built in | No |
| Alerts, overlays, chatbot, tips | Built in | Needs other tools |
| Account needed to stream | No | No |

Compared with Streamlabs Desktop, Ferrocast gives you multistreaming, the shared chat and the full desktop app for free, keeps your data on your computer, and needs no account. Streamlabs supports more platforms (such as TikTok) and has mobile and console apps. Check each product's current plans before you choose.

OBS has a much larger plugin library and many years of community guides, and Ferrocast is a newer, smaller project.

## Why Ferrocast

- **You own your setup.** Overlays, sounds, commands, points and tip history live on your machine. One click exports all of it.
- **Light while you game.** Ferrocore draws your scenes on the GPU and uses your hardware encoder. The window closes to the tray, and overlays are plain HTML.
- **Few clicks.** Sign in, pick a look, press Go live.
- **Free and open.** The whole desktop app is GPL-3.0, with nothing locked. Ferrocast Pro is optional and only adds cloud extras (see the [pricing page](https://ferrocast.clearcraftlabs.com/pricing/)).

## Install on Linux

One command puts Ferrocast in your apps menu (x64, no password needed), and the app then updates itself:

```sh
curl -fsSL https://raw.githubusercontent.com/ArshPunisher/ferrocast/main/packaging/linux/install.sh | sh
```

To remove it, put `sh -s -- --uninstall` in place of `sh`. Your settings stay. There's also a `.deb`, a `.rpm` and a portable `.AppImage` on the [releases page](https://github.com/ArshPunisher/ferrocast/releases/latest).

## Questions

**Is Ferrocast built on OBS?**
No. Early versions used OBS's libobs, but since version 3 Ferrocast runs on Ferrocore, its own engine written in Rust: GPU compositor (wgpu), capture, encoders and mixer. You can still connect OBS to Ferrocast if you prefer OBS's studio.

**Which platforms can I stream to?**
Twitch, YouTube, Kick and Facebook (Pages) with sign-in. You can also add any service that accepts RTMP, SRT, RIST or WHIP.

**Is it really free?**
Yes. The desktop app, multistreaming, alerts, the shared chat and moderation are free, with no time limit and no watermark. Pro is a paid plan for cloud extras, such as a chatbot that keeps running when your computer is off.

**Do I need an account or the internet?**
No Ferrocast account is needed to stream. A small hosted relay is used only for things that need a public address: Kick events, tip payments and signing in with platforms. Its code is in this repo.

**Which systems does it run on?**
macOS, Windows and Linux. Live captions, voice control and follow my face are Mac-only for now. On a Linux Wayland desktop (KDE, GNOME), screen capture goes through the desktop's share dialog and the system's GStreamer PipeWire plugin: install `gstreamer1.0-tools` and `gstreamer1.0-pipewire` (Fedora: `gstreamer1` and `pipewire-gstreamer`), also with the AppImage.

**Can I bring my OBS scenes?**
Yes. The Studio can import an OBS scene collection.

## What's in this repo

This repo holds the engine, the local server, the desktop app and the small relay server. The dashboard, overlays and website live in [`ferrocast-web`](https://github.com/ArshPunisher/ferrocast-web).

| Path | What it is |
|---|---|
| `crates/core` | Events, dedupe, alert queue, templates, filters, commands. Pure Rust, no I/O. |
| `crates/engine` | Wires adapters, the bot, moderation and alerts together. |
| `crates/ferrocore` | **Ferrocore**, our own video and sound engine: GPU compositor (wgpu), capture, encoders, mixer. No libobs. |
| `crates/studio` | The built-in Studio: scenes, sources and outputs, run on Ferrocore. |
| `crates/golive` | Go live everywhere: a local ingest and one forwarder per platform, no re-encode. |
| `crates/twitch`, `crates/youtube`, `crates/kick`, `crates/facebook` | One adapter per platform. |
| `crates/obs` | OBS WebSocket v5 control, for people who keep OBS. |
| `crates/server` | The local HTTP + WebSocket server for overlays and the dashboard. |
| `crates/store`, `crates/secrets` | SQLite storage, and tokens kept out of the database. |
| `crates/relay` | The hosted relay: Kick webhooks, tip payments, sign-in broker. |
| `apps/desktop` | The Tauri 2 desktop app (tray and one window). |
| `apps/headless` | The engine without a window, for servers and spare PCs. |

## Licence

GPL-3.0-or-later. See [LICENSE](LICENSE). "Ferrocast" is a trademark of ClearCraft Labs; forks must use a different name.

Contributions are signed off with the [Developer Certificate of Origin](https://developercertificate.org/) (`git commit -s`). There is no CLA, so the licence can never be taken away from contributors.
