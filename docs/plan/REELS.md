# Reels: find the moments, make the reels, edit them

Owner approved 28 Dec 2026. Branch `feat/reels` in both repos (local, never pushed without the
owner). This file is the contract: an agent that needs something else asks, it doesn't change it.

## Decisions

| # | Decision | Why |
|---|---|---|
| D1 | **Free:** finding moments, layouts, Keep/Skip, the whole editor, resource packs, export, YouTube upload. **Pro:** Smart titles (our server sends the reel's caption words and the game to the model, and keeps neither). Smart pick is left for later. | Terms: "We will never move a free feature into Pro" and Pro = what runs on our servers. Everything else runs on the PC, and the clip library is free already. |
| D2 | Without Pro the title box works by hand, with the moment's own words filled in. The Smart button shows the calm Pro chip and opens the plan sheet. Nothing else changes, nothing is blocked. | No dead ends. |
| D3 | `/reels/**` is **PC only**, like `/clips/**` (server middleware and `remote_scope`). Phone review is a later slice after its own security review. | Files of the PC. |
| D4 | One edit document (below) drives both preview and export. Preview: `<video>` elements into a WebGL2 canvas, text in DOM. Export: ffmpeg filtergraph, text by libass. No WebCodecs. | Spike 28 Dec: preview and export within about 2 px at 1080x1920, Devanagari included. WebCodecs in WebKitGTK is unconfirmed. |
| D5 | Every colour look and adjustment is a **baked 33³ LUT** (`lut3d` in ffmpeg, a 3D texture in WebGL2). | Same numbers on both sides. |
| D6 | Font size in the document is the **ASS size**. CSS size = size × unitsPerEm / (winAscent + winDescent); outline = `-webkit-text-stroke` of 2 × outline, `paint-order: stroke fill`, `stroke-linejoin: round`. | Measured in the spike. |
| D7 | Documents are JSON files in `<data>/reels/`. No database migration. | Easy to back up, nothing to migrate. |
| D8 | Packs hold only CC0, OFL, MIT, Apache-2.0, BSD assets or ones we made. Each asset names its source and licence. No Pixabay, Mixkit, Sonniss, Uppbeat, popular songs. | We redistribute the files. |
| D9 | Packs are release files of `ferrocast-store`, fetched on "Install", checked by size and SHA-256 (D22), usable offline. | Free traffic, off the shared Oracle 10 TB. |
| D10 | Existing clip routes, screens and tests stay as they are. Only additions. | No regressions. |
| D11 | YouTube upload is built in. When YouTube's shared daily limit is used up the reel stays saved and the screen offers "Show in folder". | Owner, 28 Dec. |
| D12 | New libraries need a GPL-3.0 compatible licence and a line in "Libraries" below. | Licence safety. |

| D13 | Text breaks only at its own new lines (`\\q2`), plates are drawn as shapes under the text, letter spacing is off for joined scripts (Devanagari and others). Colour goes through BT.709 full range and `lut3d` trilinear, WebGL2 linear. Zooms are `scale` + `crop`, never `zoompan`. | Neon's review: these are where preview and export drift. |
| D14 | Animated stickers are sprite sheets, not APNG or WebP. | A page can't seek an animated picture; a sheet is exact on both sides. |
| D15 | Where a separate camera file has no picture for a time, the layout's back shows. Sound levelling and ducking are approximate in the preview. | Said plainly instead of pretending. |
| D16 | Long recordings are never scrubbed directly: opening a reel makes a small proxy of just its parts (720p, a keyframe every half second). Export always reads the original. | Smooth on slow PCs and in WebKit. |
| D17 | Built-in fonts (Mukta, Anton) ship with the app, so captions work before any download. | Captions must work offline on day one. |

| D18 | Pack files end in `.ferroreel`. `.ferropack` is the app's own backup file. | Two different things must not share a name. |
| D19 | `/reels/**` is denied to phones in both places: `remote_scope::OWNER_DENIED` in the engine and the same list on the relay. | The list exists twice. |
| D20 | The look of the screens is `ferrocast/design/reels/` (`review.html`, `editor.html`). | One target for every coder. |
| D21 | A segment has `cam_area` (0 to 1 of the main picture): the webcam inside the recording. Layouts take the camera pane from it when there is no camera file. | Most streamers record one file with the webcam in a corner. |
| D22 | The list of packs, with each file's size and SHA-256, is built into the app (`crates/engine/assets/reels/packs.json`); no signed catalog online. | The app's own signature covers it, no key to hold, and a file swapped on the way is refused. A new pack comes with an app update. |
| D23 | The user's own sounds in OGG or FLAC are kept as M4A; WebM and MKV can't be added. | Every system's web view plays what is kept. |

## The edit document (v1)

Times are integer milliseconds on the reel's timeline, sizes are canvas pixels (1080x1920 unless
the canvas says otherwise), `crop` is a fraction (0 to 1) of the source picture.
Types: `ferrocast-web/packages/api/src/reels.ts` (TS) and `crates/engine/src/reels/doc.rs` (Rust).
Both read `docs/plan/reels-fixtures/*.json` in their tests, so they can't drift.

- `media`: id → `{ kind: "clip" | "import" | "pack", ref }`. `clip` = a clip id (file name in the
  clips folder), `import` = the `id` the server gave when it was added (a file name in `<data>/reels/media`), `pack` = `<pack>/<path>`.
  **Never a path.**
- `main`: the magnetic main track. Segments play one after another; a segment's place is the sum of
  those before it, minus transition overlaps.
- `overlays`: images and animated stickers (PNG, WebP; moving ones are sprite sheets, D14). `texts`: titles. `captions`: words with
  times and one style. `audio`: sounds, music, voice-over.
- Everything on top has `at` and `dur`, and a `lane` for the timeline.

### What the numbers mean (the preview and the export both follow this)

- **Ease**, `p` from 0 to 1: `linear` p; `out` 1-(1-p)^3; `in_out` p^2(3-2p). `hold`: a moving picture
  stays at its key until the next one; a zoom is there at once and stays to its end.
- **Pane**: the part of `crop` with the pane's own shape, trimmed evenly. Never stretched.
- **Captions**: a new line after `max_words` words or a pause over 700 ms. A word stays lit until the
  next one starts when the pause between them is 700 ms or less.
- **Built-in fonts**: `Mukta` (weight 800) and `Anton`, the same files in the engine and the dashboard.
- **Text size**: a size of 100 is 100 px between the font's own top and bottom (`winAscent + winDescent`),
  on both sides. The export finds a font by its full name, so `Mukta ExtraBold` is never swapped for plain Mukta.
- **Look files** (`.cube`): `DOMAIN_MIN` and `DOMAIN_MAX` say where the input lies; sizes 2 to 65.
- **Blurred back**: the main picture filling the canvas, `boxblur=20:2` at export; the preview comes close.

### Limits (checked in `doc.rs` when a reel is saved, loaded and drawn; `core/validate.ts` copies them)

- A reel: up to 3 minutes, 200 parts, 300 items on top, 2,000 words, 4 MiB as a file. A part: 0.1 s or more.
- Times inside a source file, sound starts and word ends: up to 48 hours.
- A pane may use the camera when its part has a camera file or a `cam_area`.
- Found only while drawing, each with its own message: a side over 8192 px (`too_big_to_draw`), a still
  picture as a part (`bad_media_kind`), a start past the file's end (`past_the_end`), a sticker sheet
  that can't be cut (`bad_sticker`), a font (`bad_font`) or look (`bad_lut`) that can't be read.

### Finished reels

An export is noted in `<data>/reels/exported.clips`, so the clips list shows it as an edit and it is not
offered as a recording to find moments in. The note survives deleting the reel and renaming the clip.

## Routes (all PC only, all additions)

| Method | Path | Body → answer |
|---|---|---|
| GET | `/reels` | → `{ reels: ReelSummary[], ffmpeg_ready, speech_ready, essentials_ready }` |
| POST | `/reels/find` | `{ clip, max? }` → 202 job (`find`): makes drafts from a recording |
| POST | `/reels` | `{ clip }` or `{ doc }` → `Reel` |
| GET, PUT, DELETE | `/reels/{id}` | `Reel`; PUT `{ doc, rev }` → `Reel`, 409 `reel_changed` on an old `rev`; DELETE → trash |
| POST | `/reels/{id}/decision` | `{ keep: boolean \| null }` → `ReelSummary` |
| GET | `/reels/{id}/thumbnail` | → `{ image }` |
| POST | `/reels/{id}/frame` | `{ at }` → `{ image }`: that frame as the export will draw it |
| POST | `/reels/{id}/export` | `{ name?, height?: 1920 \| 1280, fps?: 30 \| 60 }` → 202 job (`export`); its output is a normal clip |
| POST | `/reels/{id}/words` | → 202 job (`words`): what is said in the reel, with times. It never changes the reel |
| GET | `/reels/{id}/words` | → `{ words }` from the last such job; the editor puts them in the document |
| POST | `/reels/{id}/proxy` | → 202 job (`proxy`): the small copies the editor plays. GET `/reels/{id}/proxy/{media}` plays one, with `{ media: { id: { from, to } } }` at GET `/reels/{id}/proxy` |
| GET | `/reels/{id}/peaks/{media}` | → `{ rate, from, peaks: number[] }` (0 to 100) for the waveform, `from` = where in the file it begins |
| GET, POST | `/reels/media` | → `{ media: ImportedMedia[] }` / add the user's own file (video, picture, sound, font; checked by its bytes) |
| GET, DELETE | `/reels/media/{id}` | play it / to the Trash, 409 `file_in_use` while a reel uses it |
| POST | `/clips/{id}/show` | the clip in Finder or Explorer |
| GET | `/reels/packs` | → `{ packs: PackView[], used_bytes }` |
| POST, DELETE | `/reels/packs/{id}` | install (202 job `pack`) / remove |
| GET | `/reels/packs/{id}/file/{path}` | an installed pack's file |
| GET, PUT | `/reels/styles` | the user's saved styles |
| POST | `/reels/{id}/smart` | Pro. → `{ titles, hashtags }`. 402 `pro_required`. Smart pick is left for later (local `find` stays strong and free) |

Jobs are the clip jobs (`/clips/jobs`) with new kinds `find`, `export`, `words`, `proxy`, `pack`. They run
one at a time. A failed speech job says `speech_failed`.
`PackView` has `licences`: the short names shown under a pack before it is installed.

Every file route answers `X-Content-Type-Options: nosniff`, `Content-Security-Policy: sandbox;
default-src 'none'` and a type from the checked bytes. SVG and HTML are never accepted or served.
Packs: the list is part of the app (D22), ids are `[a-z0-9-]+`, names plain, no
links in the archive, sizes and counts capped both packed and unpacked.

## Finding moments

Score per second = markers (chat spike, big tip, raid, gifted subs, "clip that") + loudness above the
stream's own usual level + words from the list (English, Hinglish, Hindi). Chat reacts late, so a
marker counts for the 25 s before it. Peaks closer than 20 s join. A clip is 12 to 58 s, starts and
ends in a pause, at most 10 per recording. A clip says why it was picked (`why`).

## Slices and who owns which files

| Slice | Files | Done when |
|---|---|---|
| S0 contract | `docs/plan/REELS.md`, `reels-fixtures`, `doc.rs`, `packages/api/src/reels.ts` | both sides read the fixtures |
| S1 engine render | `crates/engine/src/reels/{ass,graph,export}.rs` | golden frames match, real files exported |
| S2 engine library, find, routes | `crates/engine/src/reels/{mod,find,store,media}.rs`, `crates/server/src/routes/reels.rs` | routes, PC-only tests, API.md |
| S3 editor | `apps/dashboard/src/components/reels/editor/**` | every tool works by mouse, touch and keyboard |
| S4 review, resources, styles screens | `apps/dashboard/src/components/reels/{review,resources}/**`, `screens/Reels.tsx` | Keep/Skip and install flows |
| S5 packs | `ferrocast-store/reels/**`, `crates/engine/src/reels/packs.rs` | hash and licence checked, offline |
| S6 smart titles | `crates/relay/src/smart/`, `smart_titles` in the engine | quota, 402, privacy text |
| S7 policy text | `apps/site/src/pages/{terms,privacy}.astro` | matches what is stored and sent |

## Hard rules for every agent

- Own files only. No new dependency without a line below. No commits, pushes, deploys or releases.
- Caption text, names, imported files and packs are untrusted: escape for ASS and filter syntax,
  inputs through `clips::input_args`, never a path from the document, never a shell.
- Every failure is a plain message with a next step. Loading, empty, error and done states.
- `clips.test.tsx` and `clips/edit/tests.rs` pass unchanged.
- One Rust build at a time (disk: about 15 GB free), the normal `target` folder.
- No browser e2e on this Mac (it plays sounds), never touch the volume.

## Libraries

| Library | Licence | For |
|---|---|---|
