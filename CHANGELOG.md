# What's new in Ferrocast

Each release's section is what the app shows under "What's new" before you update, and
the text of its GitHub release. Write it for streamers: what changed for them, in plain
words. The Release workflow reads the section whose heading is the version being released
(`packaging/release-notes.sh`).

## 5.1.0

Broadcast loudness, VOD-safe music routing, Auto-Frame 2.0, viral reel captions, and Pro local neural voices.

- **Live broadcast loudness & 1-click VOD-safe music**: Track 1 now shows a live BS.1770 LUFS and true-peak meter right inside the Audio mixer, with a 1-click **Broadcast level** toggle (`-14 LUFS`, `-1 dBTP` ceiling) and a 1-click **Keep out of VOD** switch that routes music off your Twitch VOD track.
- **Auto-Frame 2.0**: built-in cross-platform face tracking now works on macOS, Windows, and Linux with no extra setup, smoothly framing two people on a couch when they fit inside a 9:16 crop and keeping live Smart Vertical cameras centered on the speaker.
- **Reels viral captions & pause cutting**: captions group into natural phrases at 180 ms pauses, highlight the active word with a gentle pop, and offer 1-click keyword highlighting for English, Hindi, and Hinglish. Reels also gains neural pause cutting and aspect-aware 1080p/720p exports.
- **Pro local neural voices**: optional offline Kokoro-82M voices run locally on CPU with seamless fallback so Pro streamers keep natural alert voices even when cloud quota runs out.
- **Audio, alerts, Store & mobile fixes**: a 30 ms lookahead Voice Gate stops clipped consonants, Smart Duck only gates when sidechained, alert sounds unlock immediately on browser interaction, macOS Vision camera effects run faster without PNG round-trips, and the mobile bottom tab bar highlights the active section accurately.

## 5.0.1

A stability release fixing issues found while streaming live on 5.0.0.

- **Smoother camera filters**: rounded corners, borders, sharpen, LUTs and chroma key no longer
  flicker or show edge halos during live streams.
- **Instant alert sounds**: overlays added to Studio route sound into the mixer automatically,
  alert audio plays cleanly from the very first beat without overlapping, and the Alerts page
  warns when no overlay has an alerts widget yet.
- **Producer Seat**: fixed a 405 pairing error when a friend opens a hosted Producer link.
- **Voices and audio**: macOS novelty voices are hidden from backup voice pickers, TTS fallback
  notices stay clear and accurate, and hardware-gated mics or exempt scenes no longer spam
  "No sound from Mic." notices.
- **Studio & Moderation**: raising Stream quality while live stays within platform size caps,
  browsers controlling a Mac hide Virtual Camera, the LIVE countdown stays in one row at 1280 px,
  and Moderation now includes the "VIPs may post links" switch.

## 5.0.0

Turn your stream into reels, take a mistake back, and let a friend run the show.

- **Reels**: Ferrocast finds the good moments of a recording and makes upright videos from them,
  with your camera and game laid out for a phone. Save them to your PC, or upload to YouTube.
- **A full video editor**: a timeline with separate picture and sound tracks, captions you can edit
  word by word, titles, stickers, overlays, looks, 44 transitions, text animations and key frames.
  Fonts, music, sounds and effects are free packs you install only if you want them.
- **Oops button**: with a stream delay of 5 seconds or more, one press takes back the last seconds
  before viewers see them. It works from the Studio, a shortcut, chat or your phone.
- **Sponsors**: put a sponsor's card on your stream, drag it to any place and size, show it by hand
  or on a timer, and get a report of how long it was on screen.
- **A friend runs the show (Pro)**: send one link, and a friend switches scenes, sound and alerts
  from their browser. You choose which scenes stay private, and one press removes them.
- **Paid Menu (Pro)**: viewers pick a song, a sound or a request from your tip page. The money goes
  straight to you and Ferrocast takes nothing.
- **Creator Page (Pro)**: your tip page can also show that you are live, your next stream, your links
  and how sponsors can reach you.
- **Clips**: one window with the trim always in view, captions as a list you can edit, and a button
  that opens the clip in the editor.
- **Help us find problems**: after a stream Ferrocast asks once if it may send a small health report.
  Nothing is sent unless you say yes, and saying no later deletes it.
- **Fixes**: live captions no longer stop at random, tips arrive after a restart when you only use a
  tip page, the last moments of a stream are sent before it ends, and pairing your phone now needs
  only a free account, not Pro.

## 4.4.1

A new tip page editor and smoother screens.

- **Tip page editor**: click any part of the preview to edit it. Crop your photo and banner
  freely, and pictures can be up to 10 MB.
- **Banner as cropped**: your banner shows on the tip page exactly as you cropped it.
- **Recent tips (Pro)**: your tip page shows the last 5 tips with the name and message, for 30
  days. Refunded tips come off.
- **Goal card**: clicking the goal on your tip page no longer opens a separate page.
- **Phone layout**: a new More menu that slides up from the bottom, and cleaner Home, Chat and
  Alerts headers.
- **Smoother**: pages open without a loading flash, and menus and windows no longer jump when
  they open.

## 4.4.0

A fresh theme Store and cleaner alerts.

- **Theme Store**: every pack has new, sharp pictures, and you see a pack's own artwork before you
  install it. The Store now updates only from this version on, so please update.
- **Cleaner alerts**: Store theme alerts show the Ferrocast bot reacting next to the text, with no
  dark box behind it.
- **Medium size**: chat, goals, socials and music in the built-in themes are a little smaller and
  neater on stream.
- **Themes page**: built-in themes now come first, before the Store packs.
- **Pro fixes**: smart replies answer only from the facts you wrote (they no longer guess things
  like your graphics card), stream recaps no longer invent a comparison with an earlier stream,
  and pairing your phone now opens your PC even if you used cloud mode on the website before.

## 4.3.1

Pro outside India, and a much better Linux app.

- **Pro outside India**: pay in US dollars ($13 a month or $129 a year) through Dodo
  Payments. In India Pro stays ₹399 a month through Razorpay.
- **Linux screen sharing**: share a screen or window on Wayland through the desktop's own picker,
  one at a time.
- **Linux Studio**: the Studio preview now draws on Linux, monitored sources can be heard, and
  sound and picture run smoother.
- **Easy Linux install**: one command installs Ferrocast with a menu entry, and a downloaded
  AppImage offers to add itself to your apps.
- **Linux fixes**: microphones show the names you know, and recordings save in Videos.
- **Fixes**: NVIDIA's strict bitrate cap stays inside its limit, and a safety update for the window
  library on Linux.

## 4.3.0

A calmer alert editor, your own shadows, and a quick way to change the alert design.

- **Change design** on the Alerts page: pick another alert design even when a theme set it. You're
  asked before unsaved changes are lost, and you can always go back to the one that's live.
- **A calmer editor**: settings sit in clear cards instead of rows of buttons. "Follow art" is now
  "Event icon", and Sparky's characters come first.
- **Motion in a dropdown**: Entrance, Text, Letters and Exit each have a dropdown that plays each
  choice when you point at it.
- **Shadows your way**: set the shadow's colour, strength, blur, distance and angle. New alerts
  start with a soft shadow and an outline, and white words stay readable on light scenes.
- **Easier to tune**: type any value, font size in px, a sound list that plays on hover, and custom
  CSS in one place under Advanced.
- **Fixes**: alerts end on time, uploads check size and type first, and the app's own Reduce motion
  setting is followed.

Designs saved with 4.3.0 need 4.3.0 or later.

## 4.2.0

Your own widget styles, cloud designs that keep working offline, and a calmer scene editor.

- **Style any widget**: pick a font, colours, corners, a border, a text shadow or outline, the
  goal bar's thickness, and how it comes in and goes out. Save a look as your own theme, or
  apply it to every widget in one go. Reset puts the theme back.
- **Custom code for widgets**: write your own HTML and CSS for a widget, with test values to see
  it live. Scripts and outside links are blocked, so it stays safe on stream.
- **Clean glass** is the new starting look for scenes, with two more themes to pick from.
- **Scene editor**: one slim toolbar under the canvas, a wider Inspector you can drag, and a
  phone layout with a Layers and Inspector switch.
- **A new alert editor**: your events on the left, a big preview in the middle, and the settings
  in tabs on the right. Drag the columns to the width you like; on a phone the platform and the
  event are two dropdowns. Preview at stream size, play the whole run, and reset an alert from the
  top bar. Real mountain backdrops, and the text width and number of lines you choose.
- **Character alerts**: Sparky and Spark, easy to read on light and dark backgrounds. New installs
  start with Sparky peeks.
- **More ways to alert**: give a look a chance so one alert can pick between its looks, keep a
  look for one platform only, and test the read-aloud voice with your own text.
- **Designs from the cloud**: new alerts and themes arrive without an app update. They are
  signed, a copy is kept for when you're offline, and a design that is taken down swaps to the
  default instead of breaking your stream.
- **Add a camera with its sound**: the camera's microphone is now really added, even when its
  name is taken, and you're told if something goes wrong.
- **Pro**: a free test plan no longer hides a paid plan on the Account page.
- **Faster and steadier**: USB cameras keep their frame rate, and many small fixes.

## 4.1.2

A new alert editor, and the Sparky character alerts.

- **A new alert editor**: your events on the left, a big preview in the middle, and the settings in
  tabs on the right (Look, Text, Style, Sound, When, Advanced). Drag the columns to the width you
  like; Ferrocast remembers it. On a phone the platform and the event are two dropdowns.
- **Preview at stream size**: Zoomed (the default), Fit or Real size. Live keeps the alert on
  screen so you can adjust it; Play once plays the whole run, exit included. Picking a different
  character plays the alert again from the start.
- **Character alerts**: built-in alerts can show Sparky or Spark and keep them in the copy you
  make. New installs start with Sparky peeks, and an alert design that is gone opens as Sparky
  peeks. The text is centred on the visible character in the side layouts.
- **Chance**: give a look a chance, so one alert can pick between its looks now and then.
- **Test voice**: a button in Read aloud plays the voice with your own text.
- **Looks for one platform**: a look can play only on Twitch, YouTube or Kick. Older per-platform
  looks can be moved into the list with one button (an event that is full keeps its older looks).
- **Custom rules** keep to what a rule can save, and custom code saved for one platform no
  longer changes the others. Unsaved custom code stays when you switch tab or event.
- **Easier with a keyboard and a screen reader**: the platform picker says which platform is
  picked, focus stays where you are after Move up or down and after opening a search result, and
  a design card shows where the focus is.
- **Store**: cards show what a pack really looks like.

## 4.1.1

Community Store cards now show what a pack really looks like.

- **Real preview pictures**: a Store card and its details show the pack's own preview pictures
  (with next and back in the details). Video packs used to show an almost empty dark scene,
  because their clips only exist after install.
- **No broken-picture icon** in the middle of a Store preview before a pack is installed.
- **Fairer performance score**: a video pack is scored by the scene on air and the clips playing
  at once, not by its download size or all its scenes added together, so Flow packs no longer
  show "Demanding" for no reason.

## 4.1.0

Text that moves while it shows, 65 new fonts, and see-through alert videos on a Mac.

- **Text entrances**: five new ways for an alert, label or text layer to arrive: Fade up, Zoom in,
  Flip in, Slide in and Word rise. The whole line has landed within a second.
- **Letters while showing**: 13 loops that keep the text alive after it arrives: Wave, Wiggle,
  Bounce, Jello, Rubber band, Swing, Tada, Heartbeat, Pulse, Wobble, Shake, Float and Halo. They
  work on alerts, alert rules, text layers and stream labels. Reduced motion turns them off.
- **65 fonts built in**: pick by style (Bold, Script, Retro, Pixel, Horror, Fantasy, Cute, Tech,
  Elegant) and see each one in its own letters. All are free to use on stream (SIL OFL).
- **See-through alert videos on a Mac**: an alert video can now have a "Mac copy" (HEVC with
  alpha), like video layers, so the background stays clear on a Mac.
- **No more moving light sweeps**: the shine and shimmer effects now glow softly in place, and the
  gold and holo frame rings are no longer offered for new layers. Looks that already use them still
  load.
- **Stream labels** got the Text motion setting they were missing.

## 4.0.0

A new overlay editor, video layers, a follower counter and alerts for each platform.

- **New overlay editor**: layers on the left, the picture in the middle (align and zoom), settings on
  the right. On a small window the side panels slide out.
- **Add panel**: search widgets and layers, filter by kind, see each one in your theme's style, and
  click once to add it.
- **Video layers**: add a looping WebM or MP4 (up to 50 MB) with a poster picture, fit, speed,
  volume, rounded corners and hue. For see-through video on a Mac, add an HEVC MP4 with alpha as the
  "Mac copy".
- **Moving text and new backgrounds**: 17 text motions for text and stream labels, a rolling
  countdown, a slow drift for layers, and Confetti, Embers, Snow and Sparkles backgrounds.
- **Follower and sub counter**: live totals from Twitch, YouTube and Kick in four looks, with a
  rolling or popping number and an optional goal bar.
- **Alerts for each platform**: set up Twitch, YouTube, Kick and Tips on their own, with "When" rules
  and a drag-to-order list of looks. Your old alert rules are kept and split per platform.
- **Test alerts**: **Test** shows the alert in the editor, **Send to stream** runs it live, and
  **Clear queue** stops the ones waiting. Test alerts take Twitch, YouTube (Jewels too), Kick or
  Tips. Facebook has none, and a tip test is sent as Tips.
- **New overlay asks for its size first**: pick a size, type your own pixels, match your Studio
  canvas, or copy an overlay you have and fit it to the new size.
- **Five new packs in the Store**: the themes Neon Grid Night and Paper Cut Spring, and the alerts
  Pixel Pop, Liquid Chrome and Minimal Ink. They download from the Theme Store.
- **One Themes library**: Store, built-in and your own themes in one place. If the Store can't be
  reached, built-in and your own themes still work.
- **Smoother editing**: moving or resizing a picture or video no longer reloads it or restarts it.
  Arrow keys move and resize a layer, Delete removes it, Cmd or Ctrl + Z undoes.
- **Notes on each platform**: short tips in the counter and alert editors say what a platform can
  and can't give.
- **No lost edits across tabs**: if you save an alert or design from a screen that is out of date,
  Ferrocast refuses the save, keeps what you typed, and offers Reload. Before, it could silently undo
  the other change and an alert would stop showing.
- **A file in use can't be deleted**: a file used by an alert, a design or an overlay layer now
  says where it is used and stays, instead of leaving a broken picture.
- **Alerts**: when two looks match with the same priority, the first one in your list wins.
- **Overlay labels**: a label with no value yet (no latest follower) is hidden, instead of showing
  only its words ("Latest:"). A hype train label no longer replays its text motion every second.
- **Headless server**: stopping it with Ctrl+C or a service stop (SIGTERM) is a clean stop, so the
  next start no longer opens in Safe Mode. "Start normally" on that screen works, and the dashboard
  no longer asks it for Studio stats it cannot give.
- **Go live**: pressing Stop and then Go live quickly could start the stream but send nothing to
  your platforms. And a quality switch, a pause or a resume could leave the old connection open for a
  moment, so the platform refused the new one. Ferrocast now closes the old connection before it
  opens the new one.
- **Screen readers**: Recap and History say they are loading.
- **Good to know**: YouTube has no live new-subscriber event, so its alerts are for Members, gifted
  Members, Super Chat, Super Stickers and Jewels. YouTube rounds big subscriber counts, lets channels
  hide them, and has no paid-member total. Twitch sub counts need Affiliate or Partner. Kick followers
  are the new follows Ferrocast saw since you connected. Facebook has chat only: no alerts.

## 3.8.6

Steadier sound, microphones and capture cards, and clearer messages.

- **Sound on its own path**: sound no longer waits while the picture is being drawn, so it
  doesn't come late or make the delay grow after a busy moment.
- **Microphones**: unplugging a USB mic is noticed, and it comes back by itself when you plug it in.
  On the vertical picture you can use the mic you already have, with its filters.
- **Capture cards and cameras**: a card or camera keeps its full picture size, and comes back at it
  after a reconnect.
- **Messages at the bottom right**: notices now show as small messages in the corner. Problems stay
  until they are fixed or you close them; the rest close by themselves.
- **Stats**: four equal charts for CPU, graphics card, drawing a frame and missed frames, with a
  warning when the graphics card is nearly full.
- **Dialogs**: every dialog now dims the page behind it, in light mode too.
- **Shadows and previews**: wide shadows cost much less, and a preview that fails to resize recovers.

## 3.8.5

Steadier going live, and dialogs that no longer freeze.

- **Going live**: a stream that started before Ferrocast had looked for it now reaches your
  platforms. A platform that answers slowly no longer holds up starting or stopping your stream.
- **No false warnings**: the bitrate and keyframe advice waits for steady readings, so one busy
  moment doesn't raise it or clear it, and it starts fresh after a quality change.
- **Bitrate limits on every encoder**: the room kept for your sound now also counts on Windows, and
  at low bitrates too.
- **CPU figure**: Stats shows a steady figure instead of jumping when several screens ask for it.
- **Faster dialogs**: choosing themes and scenes no longer freezes on a Mac, and the scene tabs
  always answer your click.
- **Small windows**: the overlay editor fits a short window at once.

## 3.8.4

A much lighter load on your graphics card while you stream, so frames don't drop when you look at
the vertical preview.

- **Previews cost almost nothing while you're live**: they show the picture your stream already
  drew instead of drawing it again. Seeing the main and vertical previews together no longer takes
  frames from your stream.
- **Filters run once**: a camera's filters are worked out once for each picture it sends, and
  shared by your main picture, the vertical one, smaller copies and the previews.
- **Smaller copies** (a 1080p stream from a 1440p picture) are made from the finished picture
  instead of drawing the scene again.
- **Wide blurs** look the same and are much cheaper.
- **Your stream comes first**: if the graphics card can't keep up, the previews slow down before
  your stream does, and speed up again by themselves.

## 3.8.3

Sound on the vertical picture works the way you expect, steadier mics, and no false red errors
while you're live.

- **Vertical sound**: a sound you add on the vertical picture plays there only, its meter moves
  even before you go live, and its volume and mute can follow the main ones (the link button) or be
  its own. "Every scene" is per picture now, and removing a sound from one picture keeps it on the
  other. The mute shortcut mutes a sound everywhere it plays. New sounds start in the scene you add
  them to.
- **Steadier mics**: if a camera or USB device drops, your mics come back within a fraction of a
  second instead of two, and Stats says which devices reconnected.
- **No false red errors**: Twitch's bitrate stays under its limit (audio included), so "Over
  Twitch's 6,000 kbps limit" no longer flickers. Advice shows in amber; red is only for a real
  problem with a platform.
- **Capture cards**: a card that comes back at a tiny size after a reconnect is moved to its best
  picture again.
- **Smoother**: the picture keeps one more frame ready, so a busy graphics card no longer makes
  frames drop.
- **Fixes**: the source drawer keeps all its tabs when a sound leaves the current scene (and says
  where it plays), and has a border along its top.

## 3.8.2

A much smoother stream, separate vertical sound, one Apply for your platforms, and the filter
sliders back as they were.

- **Smoother streams**: overlays and browser sources that nothing is showing no longer get drawn
  in the background, and browser sources never run faster than your canvas. On a busy scene this
  cut Ferrocast's CPU by more than half and stopped the missed frames. Previews also rest while the
  window is minimised or covered, and videos nobody is showing stop making pictures.
- **Vertical has its own sound**: the vertical stream mixes its own scene's sounds (plus anything
  set to play everywhere), with its own faders and mute in the Audio panel on the vertical side.
- **Your platforms**: change anything for any platform, then one Apply saves it all (Cancel undoes
  it all). Platforms on "Match main stream" keep your full main quality; when your computer is
  short of encoders, Twitch's extra smaller versions are dropped first.
- **Filters**: the sliders look and work as before. The source drawer no longer closes when you
  click outside it, clicking empty space folds an open filter, and the empty "None yet." line is gone.
- **Add a source**: camera and capture card tiles show a fresh picture when you open the window.
- **Fixes**: quitting after a stream no longer says you're live; the Go live list's summary line
  is gone; and Kick's and Twitch's notes now say exactly which encode they share.

## 3.8.1

A smoother Studio when you resize, clearer frame stats, and an optional way to send us a crash
report.

- **Resizing the window**: both pictures, the main one and the vertical one, stay in their
  places while you drag the window or a panel divider, and settle at once when you let go. No
  more black strip, no picture drawn over the other one, and the vertical picture no longer
  disappears. Fullscreen, a second monitor and projector windows resize cleanly too.
- **Frame rate in Stats**: the last minute comes first, so an old hiccup no longer keeps it red.
  It says why frames were missed (window resize, drawing fell behind, encoder overloaded or upload
  too slow), shows a small graph of the last minute, and turns red only while it is still
  happening.
- **Crash reports, only if you say yes**: if Ferrocast closes unexpectedly, the next start asks
  whether to send a report. "See what's sent" shows the exact text first. Stream keys,
  passwords, tokens and emails are stripped before it's sent, and memory dumps are never sent. Settings > Privacy has Ask, Always or Never.
- **Go live**: the "places · Mbps · encodes" line at the bottom of the Go live list is gone. The
  totals are in Your platforms.
- **Fixes**: the vertical picture now shows in Go live's phone preview.

## 3.8.0

Pick the quality for each platform, see who is watching, run real polls, let chat talk, and a
steadier Studio that stays smooth when you resize it.

- **Quality per platform**: tap a platform's quality in Go live (or the gear) to open one
  "Your platforms" window: your platforms on the left, that platform's quality on the right.
  Choose "Match main stream" or set your own resolution, frame rate and bitrate. With Match main
  you see your main stream next to what the platform really gets, for example Kick gets 1080p60
  at 8 Mbps because it closes anything bigger, and Twitch gets 6 Mbps with a one-tap "Use 1080p60"
  tip. Only values the platform accepts and your computer can encode are offered. Platforms that
  want the same quality share one encode, and you can change it while live: only that platform
  switches, your main stream and recording keep going.
- **Go live list**: every platform row is two steady lines, its quality or a short coloured status
  (live, reconnecting, error, switching), and tapping a problem shows the reason and one fix.
- **Your bitrate, explained**: next to the bitrate setting you now see what each platform really
  gets (for example "Twitch 6 Mbps (max)").
- **Watching now and Peak**: viewer counts from Twitch, YouTube and Kick, live on Home while you
  stream. Peak never goes down during a stream.
- **Real polls**: polls run as native Twitch and YouTube polls where your account allows it, and
  as "!vote" in chat everywhere else. New "No timer" option: the poll ends when you press End.
- **Read chat aloud**: Settings > Text-to-speech can read chat messages: everyone, subs and mods,
  or only "!tts" messages. Links, emote spam, slurs and your blocked words are skipped, it waits
  between messages, and Panic mode or deleting a message stops it at once.
- **Mic**: Clean up my mic never raises the room noise while you are silent, and has an Auto boost
  switch. The "mic is very quiet" warning only appears while you are actually speaking quietly,
  and you can dismiss it for the rest of the stream. Remove a sound straight from the Audio list's
  "..." menu (undo brings it back).
- **Steadier Studio**: every menu, tooltip and dialog opens fully visible, never hidden behind
  the preview. Resizing the window is smooth (the preview holds a still picture while you drag),
  the sidebar folds instantly, and below 900 px the Studio switches to a compact layout.
- **macOS**: after an update or a restart, Ferrocast opens again in your pinned Dock icon instead
  of a second one.
- **Sources**: Camera and Capture card are now one "Video device" entry (both list the same
  devices), and you can add the same camera or capture card more than once in a scene: each copy
  shows the same feed with its own size and crop, and the device is still opened only once.
- **Scene collections and profiles**: switching a scene collection no longer leaves the preview stuck on the old one with 0 FPS; the preview, Studio Mode, vertical picture and projectors follow the new collection at once. Switching profiles keeps your settings safe (a damaged profile falls back to its backup instead of resetting), and quick clicks or switches can no longer save one collection over another.
- **Fixes**: Selected buttons that sit side by side (stage toolbar, mixer) no longer merge into one block. A thin line of the preview no longer shows across dialogs on the Mac, an unplugged sound device's meter drops to silence instead of freezing, Advanced audio's Push to talk, Push to mute and This is a mic switches no longer overlap the next sound, the Ready check chip can be closed, toasts stay readable over dialogs, Escape returns you to where you were, no dialog opens on top of another, and many long names, narrow docks and phone layouts no longer cut off buttons or text. Kick closing the stream now says why (over 1080p) instead of blaming multistreaming,
  chat's pin button no longer overlaps messages, clearer missed-frame and falling-behind details
  in Stats and the log, and graphics card errors after a restart are gone.
- **API**: new `GET /api/v1/golive/quality-options` and `PUT /api/v1/golive/destinations/{id}/quality`,
  `GET /api/v1/polls/capabilities`, chat settings in `/api/v1/tts`, and new fields on Go live
  destinations (effective quality, shared encode, capped reason). Twitch asks for the
  `channel:manage:polls` permission the next time you reconnect it.

## 3.7.0

Your own names and links in every overlay, a calmer layout editor, picking only the parts of a theme
you want, and scenes you can drag into order.

- **My links**: one place in Settings > Accounts for your channel links (filled in from your
  connected Twitch, YouTube and Kick accounts, including your YouTube @handle) plus Discord,
  Instagram, X, TikTok, your website and a "next stream" line. Every theme and overlay reads from
  it and updates live, also in OBS. Text you typed yourself is never changed, and a platform you
  have not connected is left out instead of showing "yourname".
- **Real names in previews**: overlay and theme previews show your latest follower, sub and tip
  instead of made-up names (samples only until you have real ones).
- **Layout editor**: one scroll area, the canvas fills the window, the save bar sits right under
  the editor, and the canvas no longer jumps or flickers when you change an option. Backspace or
  Delete removes the selected layer (undo brings it back) instead of leaving the page. Saving
  keeps your undo history.
- **Use part of a theme**: tick the screens you want (all ticked by default, Select all/none),
  see which ones you already added, use just one screen, or add one part of a theme (chat, goal,
  event list) to an overlay you already have. Studio setup only covers what you ticked.
- **Scenes in order**: drag scenes in the Studio's Scenes list, or move them with Alt+Up/Down.
  Dragging never puts a scene on air. In Studio Mode the buttons under the list act on the scene
  you picked, as in OBS. Scenes on the Vertical canvas can be reordered too.
- **Fixes**: adding a theme screen twice gives the copy its own name ("2"), a scene dropped back
  in place no longer adds an empty undo step, and a few more small fixes in these screens.
- **API**: accounts include their login and channel link; new `GET/PUT /api/v1/links` (fields you
  leave out are kept) and `GET /api/v1/labels`; overlays receive your links in their live state.

## 3.6.1

Fixes for the problems found with 3.6.0: the setup mic meter, iPhone cameras, flip and crop in
Studio, and the bitrate numbers.

- **Setup mic meter**: the level meter in first setup moves again, even before anything is on air.
- **iPhone and other cameras**: a camera that drops out for a moment keeps being retried and comes
  back on its own, also when it is unplugged and plugged in again. A capture card with no signal
  still stops after a few tries so it is not hammered. Two identical USB cameras on Windows now
  open the right one each.
- **"No buffer space available (os error 55)"**: Ferrocast waits and tries again to open its local
  server, and a start that fails no longer makes the next launch offer Safe Mode.
- **Planned streams**: a tab of its own in Studio.
- **Flip and turn**: a flipped or turned source stays where it was on the canvas, also inside a
  group.
- **Source screenshot**: includes the source's filters, crop, flip and turn.
- **Alt+drag crop**: shows a crop cursor, dragging an edge crops instead of moving the source, and
  the visible picture stays put while you crop. A quick crop followed by a nudge no longer loses
  the crop, and undo steps match what you did.
- **Bitrate**: the Go live screen now explains why a stream can send 6.2 Mbps per place: one
  shared encode, Twitch's 6,000 kbps limit, and the total upload for all places. A Twitch that is
  not connected no longer caps your YouTube stream.
- **Updates**: Ferrocast waits for a recording or replay buffer to stop before it installs an
  update, and shuts down cleanly on Windows when it does.
- **A tidier Studio**: a 100% zoom button that works on every click, bordered tiles for Start show
  and Your platforms, a clearer alert editor (buttons, Rule switch, narrow dock), themed Accounts
  tiles, a tidier Advanced settings page and one tile for Clean up my mic.
- **API**: the screenshot route can take a single source, and the API documents describe it.

## 3.6.0

A Community Store, clips, more places to go live, a fuller Studio and a redesigned dashboard.

- **Community Store**: browse and install themes, alerts, widgets, overlays and plugins made by
  other creators, with one-click undo. Every package is checked on your PC before it is used,
  and a ferrocast:// link opens the Store at the right package.
- **Clips**: trim a moment, add captions, join several into one video and upload it to YouTube
  as a clip or a Short. Uploads show their progress and can resume.
- **More places to go live**: X, Instagram and Facebook (Facebook sign-in goes through the
  Ferrocast relay), add or remove a destination while you're live, and turning every
  destination off keeps your stream running.
- **Schedule a stream**: plan a YouTube or Facebook broadcast for later. Ferrocast reminds you
  and never starts it for you.
- **A better first setup**: a test that finds the encoder settings your computer can keep up
  with, with a way back to your old settings, and an import preview of an OBS or Streamlabs
  setup the first time you open Ferrocast.
- **Alerts and widgets**: a new alert editor, three new widgets (End Credits, Emote Wall and
  Chat Highlight), alerts that can interrupt each other or pick a random look by weight, and a
  switch to mute the alert queue. Custom alerts run in a closed frame and cannot run scripts.
- **Overlay packs**: import Streamlabs and OWN3D .overlay packs, with their fonts.
- **Studio**: named transitions with a from/to matrix, snapping to other sources and to the
  centre, moving several items as one undo step, showing an item on the stream, in the
  recording or both, performance mode that pauses the preview, push-to-show and push-to-hide
  hotkeys, and copy and paste of sources and filters between collections.
- **Overflow stripes**: Ferrocast draws stripes over what a source runs past the canvas, and
  the app has ten themes.
- **For developers**: local API keys with their own scopes, OpenAPI and AsyncAPI documents, more
  obs-websocket requests and events, and Node and Python examples.
- **Help**: a "Report a problem" file with your private details removed, and a hardware report.
- **A new look**: Overlays are a full-width card grid, Designs have a filter rail and a dense
  gallery, the Store has a category rail, and the alert editor is a full-screen three-pane
  view. Nothing scrolls sideways at any window width.

## 3.5.0

Smoother video, a stream that warns you before viewers notice, and many OBS features.

- **Smoother video**: frames go straight to the encoder with no copy, and sound is encoded on
  its own thread, so a busy computer no longer makes the picture stutter. In our tests late
  frames fell from about 230 to 8 per 6 minutes, and recordings hold 60 fps.
- **Warnings while you're live**: Ferrocast tells you when you're talking but your mic is
  muted (with Unmute and "Muted on purpose"), when your voice is very quiet (with +6 dB), when a
  mic gives no sound, and when viewers see a black screen. The same checks run before you go
  live. A capture card's sound is never mistaken for your mic.
- **Cleaner sound**: "Remove background noise" now uses RNNoise, light and with almost no
  delay; "Strong noise removal" removes more. No more clicks when you turn noise removal on or
  off, and a loud mic no longer distorts it.
- **Vertical**: a camera in the vertical picture can have its own filters, and new shortcuts
  show or hide the vertical picture and take a vertical screenshot.
- **From OBS**: push-to-talk and push-to-mute, Video Delay, obs-websocket for Stream Deck and
  Touch Portal (off until you turn it on, with a password), a Mac menu bar, more shortcuts
  (several keys per action), projector options, preview lock and zoom with safe-area guides,
  text size, row spacing and colour-blind meter colours.
- **Safer quitting**: quitting while live or recording always asks first, also from the Dock.
- **Fixes**: "A show is already running" can't get stuck, a stream can't stay on Be right back
  after the computer sleeps, a stream delay no longer makes platforms reconnect, and YouTube
  uses the right stream key.

## 3.4.0

Stream and record 4K60 at once, steadier sound, and a Windows app that never freezes.

- **Stream and record 4K60 together**: with Recording quality "Same as stream", the recording
  uses the stream's own encode, so both run at full 60 fps (a Mac's video encoder has room for
  one 4K60 encode; two dropped to half speed). Settings warns before you pick something your
  encoder can't keep up with, and says why when the two can't share.
- **Pause while live**: pausing a "Same as stream" recording pauses only the file; your stream
  goes on. The file has no gap and the sound stays in step.
- **No more Windows freezes**: on a slow graphics card every click could wait seconds while the
  engine drew; the app now answers at once, and stopping a recording never hangs.
- **Sound**: edits no longer drop the sound or flash black, noise removal never holds up the
  mix, monitoring comes back after a change and doesn't crackle, and a mic with noise removal
  twice runs it once. New: true peak meters, low latency monitoring, and the noise gate shows
  the level it hears.
- **Windows and screens found again**: a captured window or screen is found again when its
  number changes (a game restarting, a monitor plugged back in), never swapped for another; a
  window minimised or on another desktop keeps its place.
- **Every recording format works**: MOV, MKV and MP4; older settings with FLV, TS or HLS record
  MKV instead of failing.
- **Health**: the stream's health says when the video encoder itself is holding frames back.
- **Windows camera**: the classic Ferrocast Camera now always stays beside Windows 11's, so
  every app finds one; if Windows has camera access off, Ferrocast says where to turn it on.
- **Linux**: the app runs on Ubuntu 22.04 and Debian 12, and starts without a tray.
- **Captions** say when a processor is too old to run them instead of crashing.

## 3.3.0

A smoother stream, sharper pictures, and filters you can see as you set them.

- **Smoother streams**: Ferrocast hands finished frames to the encoder while it draws the next
  ones, so a busy graphics card no longer drops frames. The status bar warns only when your
  upload really struggles, and Auto quality steps down only when most of your platforms do.
- **Optimize while live**: change the frame rate or quality mid-stream; viewers keep watching.
- **Kick stays connected**: Ferrocast now tells Kick what it sends before the first frame.
- **Categories**: when you type a game, Stream info shows what Twitch, YouTube and Kick will each
  pick, before you go live.
- **Adjust colour**: a new filter with exposure, contrast, highlights, shadows, saturation and
  warmth, like a photo app. OBS's colour correction contrast now matches OBS.
- **See your filters**: the Filters tab shows the picture with its filters; hold Before to
  compare. Sliders change the picture as you drag, and a double-click puts one back.
- **Filters that work properly**: Shape lets you pick a circle, hexagon, diamond, star or heart;
  Blur or pixelate an area has a box you drag over the picture; Colour look has its looks. A
  new shadow spills outside its source instead of shrinking it.
- **Capture cards**: a card's Size and Frame rate lists show only what it really sends, and it's
  never opened twice (adding it again uses the one you have). Its sound is one tap away.
- **Screens and apps**: the drawer shows each screen's picture; an app capture says when the app
  has no windows on that screen, with a button to switch; "Hide these apps" finds WhatsApp.
- **Sharper**: Mac windows are captured at their exact size, screens look crisp in the preview,
  and recordings use high quality by default. Screen and app captures on a Mac carry their sound.
- **Windows virtual camera**: send your scene, or one source, to Zoom, Meet, Discord and other
  apps as "Ferrocast Camera".
- **Fixes**: a fitted source stretches from a side handle; the resize cursor stays over the Mac
  preview; ⌘Z updates an open drawer; scenes added elsewhere show up; clearer names everywhere.

## 3.2.1

Your own sound plugins, Studio Mode as OBS has it, and groups that work properly.

- **VST sound plugins**: add your EQ, compressor or noise gate to a mic (Add a filter › VST
  plugin). Each runs on its own, so a plugin that crashes can't take Ferrocast with it. On a
  Mac for now.
- **Plugin catalog** (Settings › Plugins): install effects from Ferrocast's signed list in one
  click. The page is tidier too.
- **Studio Mode**: change a scene on the left while viewers still see the right, then send it
  on air with the bar between the two pictures.
- **Twitch Enhanced Broadcasting**: Go live › Twitch › Enhanced Broadcasting sends Twitch the
  lower qualities from your PC, so viewers can pick 720p or 480p straight away.
- **Groups work like OBS's**: put sources in a group and out again without them moving or
  vanishing, resize a source inside a group, hear it in the mixer, and undo any of it.
  Duplicate, Center, Fit and Duplicate scene all work on grouped sources.
- **The Show tab** is one tidy column: what to fix before you go live, how the stream starts,
  then Breaks, Scene control, Clips and Captions.
- **Clearer buttons**: muted and "hear it" are solid in the mixer, the remove question is a small
  card, and the group menu lists your groups as folders.
- **Screens and cameras**: Add a source shows each screen's picture, and cameras can open at the
  size and frame rate you pick.
- **Fixes**: Set up for me works before you've picked a platform; the canvas no longer goes
  blank when a scene has an empty group; Screenshot works on any source; follows that came in
  while you were disconnected still show up.

## 3.1.0

Popular OBS plugins, built in, and plugins you can add safely.

- **Instant replay in a scene**: add Instant replay to a scene; each replay you save plays
  there, the scene goes on air and comes back when the clip ends.
- **When X, do Y** (Settings › Automations): when someone follows, raids, subs, tips, redeems a
  reward, types a chat command, or the stream starts or ends, switch scenes, show or hide a
  source, turn a filter on or off, save the replay, record or say something in chat.
- **Top layer over every scene**: a scene's menu, "Show over every scene", for a logo or frame.
- **New sources**: Countdown ("Starting in 4:59"), Sound bars that move with the music, Web
  text (a number from any web address, like a viewer count), Keys on screen (your keys and
  mouse buttons while you play), and Copy of a source.
- **New filters**: Freeze, and Effects: CRT, Pixelate, Vignette, Colour split, Glitch, Wave,
  Old film and Night vision.
- **Plugins** (Settings › Plugins): effects, logic that answers events, and panels with
  buttons. They can't read your files, keys or accounts, and do only what they list when you
  add them.

## 3.0.6

- Settings are easier to read: each page is a short list, one setting per row with a line
  saying what it does. Settings that need another one show only once it's on.
- Selected tabs, scenes and sources are now Ferrocast blue instead of grey.
- First-time setup is shorter: it ends after connecting your accounts. Pick a look and add the
  overlay any time in Overlays.
- A steadier frame rate when your Mac is busy or Ferrocast is in the background.
- If the browser doesn't open when you sign in, click "Finish in browser" to open it again.

## 3.0.5

- On a Mac, Ferrocast keeps its place in the Dock when it updates. Before, an update could leave
  your pinned icon behind and open Ferrocast as a second icon.
- A plan change shows without restarting: Pro given to you, or bought on the website, appears
  when you come back to the window (and within a few minutes while it's open).
- Pro given to you for good says it never ends.

## 3.0.4

- Quitting Ferrocast with the Studio running no longer ends in a crash: the Studio now closes
  first, so the Mac doesn't show a "quit unexpectedly" report and the next start doesn't think
  Ferrocast stopped by accident.

## 3.0.3

A security update for the database Ferrocast keeps your chat, alerts and settings in: it now uses
a SQLite with a fix for a memory bug (CVE-2026-119375). Nothing else changes; 3.0.2's new filters
and settings are all here.

## 3.0.2

Easier source settings and filters, and fixes from your first days with 3.0.

- Screen capture on a Mac is now three buttons: Whole screen, One window or One app. Only the
  list you need shows, so a window capture no longer shows a Display and an App list that did
  nothing.
- Show Cursor works: switched off, the mouse arrow stays out of your stream and recordings.
- Crop is a box you drag on the source's own picture, with the four edges as numbers underneath.
  The outline on the canvas now follows the crop.
- Filters are compact: one line per setting, values in percent, the main settings first and the
  rest under More. Reset and More sit in each filter's header.
- Green screen: pick Green, Blue, or click any colour on your picture. Each colour starts at a
  strength that keeps black, white and greys, and Ferrocast warns you if you push it past that.
- Recording quality shows how big a minute and an hour of recording will be, what it uses on your
  computer and when to choose it. Save to shows your real folder.
- Removing a filter asks with a clear red Remove button.

## 3.0.1

Ferrocast now has its own engine. The Studio no longer uses any part of OBS: Ferrocast draws,
encodes, streams and records everything itself, so it's lighter on your computer and the download
is smaller.

- Windows gets its own capture for screens, windows and games, and can take one app's sound on
  its own. Two-graphics-card laptops draw on the fast card.
- A new Windows setup that installs without asking for admin.
- Add a source opens straight away and lists your cameras, screens and windows at once, as tiles
  or a list. If nothing is plugged in, it says so and what to try.
- New sources: Application Capture on a Mac, slideshows and video playlists, NDI in and out,
  shader effects, and screens and cameras on Linux, with a Linux virtual camera.
- More ways to go live: SRT, RIST, WebRTC (WHIP) and SRTLA, which sends over all your internet
  connections at once. Test connection checks a server before you go live.
- Steadier streams:
  - each destination can have a backup;
  - a failing stream moves to another connection;
  - auto quality lowers the bitrate when your upload struggles;
  - a health score sits in the status bar.
- While live, Ferrocast warns you when your mic goes silent, a camera goes black or freezes, or
  a platform stops getting your stream, and the warning stays until it's fixed. It can also switch to BRB by itself when your camera goes black.
- The privacy guard keeps chosen apps out of a screen capture.
- Steady loudness, and music that dips under your voice.
- Moments become YouTube chapters in your video's description.
- Stats show your busiest sources and name a capture that shows nothing.

## 2.3.0

- The Studio works without OBS installed, on Mac and now on Windows too: Ferrocast brings OBS's
  engine with it.
- Guest cameras: send a guest a link, they open it on their phone or computer, and their camera
  and mic come straight into your Studio, hidden until you show them. Add a source › Guest.
- Remove background: takes out or blurs what's behind you, no green screen. Now on Windows too.
- Strong noise removal for your mic: loud keyboards and busy rooms go, your voice stays natural.
- New filters: rounded corners, border, shadow and glow, shapes, blur or pixelate an area, and
  colour looks.
- Move transition: a source both scenes share glides to its new place instead of cutting.
- Record one source on its own beside your main recording.
- Twitch VOD track: music you play only on stream stays out of your Twitch VODs.
- Lighter stream: send a 720p copy to a platform that wants less, the others keep full quality.
- Event rules in the Studio: when something happens (a raid, a big tip), switch scenes or show a
  source on its own.

## 2.2.2

- The Show tab asks how your stream should start: Just go live, Countdown first (a Starting screen
  and a countdown, then your stream) or Full show (adds alerts, the bot, a Discord post and a
  thank-you at the end). Pick one and it's saved; Customise has the details.
- Go live runs the style you picked, and ending your stream runs its ending. There's no separate
  Start show or Start streaming button any more. While a show runs, its countdown can still be
  skipped or cancelled.
- The BRB scene and the show's scene lists show your Studio scenes even before you start the
  Studio, and never say OBS isn't connected when you use the Studio.

## 2.2.1

This update also brings 2.2.0, which wasn't released on its own: live captions in any language,
voice commands, Shorts with captions, follow my face, the stream doctor and more (below).

- YouTube: your main live starts by itself. If YouTube Studio had a broadcast waiting for its Go
  live button, Ferrocast now sets it to start with your stream, and with no broadcast at all it
  makes one. Updating Stream info never asks you to create a broadcast first.
- YouTube Shorts live gets your title, description and thumbnail too, instead of YouTube's own
  picture.
- A new stream starts with an empty chat: the chat panel and chat overlays no longer show the last
  stream's messages (they stay in History).
- The Send to buttons beside the chat box are bigger and as tall as the box, with the platforms'
  own colours.

## 2.2.0

The Studio gets smarter: live captions in any language, Shorts with captions, a face that stays in
the middle of the vertical picture, and a stream doctor that says what's wrong and fixes it.
Everything runs on your computer; nothing you say or show is sent anywhere.

- Live captions: what you say appears on stream in a Captions box (one click adds it). On a Mac
  use the Mac's own recognition, or Whisper on any computer: Hindi and many more languages, and
  captions in English whatever you speak. Whisper downloads once (60 MB, or 191 MB for better
  Hindi).
- Your voice can do things while captions listen: say "clip that" to save a clip, "be right
  back", "I'm back", "switch to" a scene, "start recording" or "stop recording". A viewer's
  message read aloud can't trigger them.
- Clips get subtitles: a subtitle file beside each one, and the words burned into its vertical
  copy for Shorts, TikTok and Reels. Each clip can also get a vertical copy by itself.
- Keep a transcript of what you said and search it in Moments.
- Follow my face: a camera or your whole picture in the vertical scene slides to keep your face
  in the middle. Or follow the action, for games.
- Stream doctor: when the stream struggles, the status bar says why and offers one click: a
  lighter encoder, 720p, or a lower bitrate that applies while you're live.
- A capture showing black or nothing is spotted and explained, with an Allow button when screen
  recording permission is the cause.
- Clean up my mic: noise removal, an even level and a limiter in one click, and a meter that says
  if you're too quiet or too loud.
- Away: BRB comes on after a few quiet minutes while live, and goes off when you talk.
- A scene per game: when a game comes to the front, its scene goes on air.
- After you press Start, a ready check looks at your mic, cameras, captures and disk and shows
  only what needs fixing. If Ferrocast closed unexpectedly, Start brings back the replay buffer
  and recording (never the stream on its own).
- On a Mac the picture is drawn with Metal by default: smoother and steadier. OpenGL is still
  in Settings, Picture, Drawing.
- The preview stops drawing while the window is hidden, to save your computer's power.

## 2.1.8

This update also brings 2.1.7, which wasn't released on its own: a vertical picture of its own
streamed to YouTube Shorts, the Studio as the main way to stream, redesigned Show, Stream info and
Moments, YouTube title and thumbnail before going live, and Optimize for your upload.

- Record and Go live answer the moment you press them, show Starting while the stream or
  recording gets going, then turn red with the time. Pause and Resume switch at once, and a
  paused recording stands still.
- Going live with no title or category asks first: set up Stream info, or go live anyway.
  Stream info is the Studio's second tab, and the Go live panel is just your platforms.
- A source's drawer has two tabs: Sound & filters, and Settings. Mute and Hear it sit beside the
  volume, and Add a filter opens a picker with search; screen and window captures get picture
  filters too (Crop, Green screen, Colour).
- Settings shows one area at a time, picked from a list grouped into Streaming, Extras and App.
  Studio settings close when you save.
- Studio panels can share a spot as tabs: drag one onto the middle of another. While dragging,
  arrows show where it will land, and the picture stays visible.
- Narrow panels keep their names readable: the extras step back first. The mixing desk has slim
  strips with one scale beside them.
- The bar under the picture, the scene collection and profile buttons and their menus are
  cleaner, and buttons have colour instead of looking like grey boxes. Empty fields show no
  example text, so they don't look filled in.
- A captured window keeps its shape when you resize it: no more stretched pictures. A capture
  added before its window was picked fits snugly, without black edges.
- Turning the vertical picture off keeps its scenes for when you turn it on again.
- Frames can be locked to their shape, and they snap to the edges as you resize them.
- Fixed: the picture could be drawn over the panels, a sideways scrollbar in the source drawer,
  frame handles that wouldn't drag after a window changed size, and the Kick multistreaming link
  doing nothing. Hide Ferrocast from capture (in Display Capture) keeps Ferrocast's own window out
  of a screen capture.

## 2.1.7

- A vertical picture of its own: press Vertical under the picture and a tall 1080×1920 picture
  sits beside the wide one, with its own scenes. Your game and camera are shared, placed for
  phones. Click a picture to edit it; the other one dims.
- Go live sends the vertical picture to YouTube Shorts and your own vertical servers at the same
  time. Vertical platforms are in Go live, under Vertical.
- Fit makes a source's frame match its picture, also in the tall picture.
- The Studio is the main way now: Start show, BRB, `!scene`, `!clip`, Alt+1…9, overlays, themes,
  onboarding and the music beat all use it. OBS shows only if you stream with OBS.
- Show reads as a run of show: a big countdown, then each step and what it will do.
- Stream info shows what each platform will get, with presets one click away. Leave a box empty
  and the platform keeps what it has.
- Moments shows tonight's stream as a timeline, a dot for each big moment.
- YouTube: set the title, description and thumbnail before going live; Ferrocast puts them on
  your live video when it starts. Thumbnails can be up to 50 MB, and a bigger picture can be made
  smaller in one click.
- Optimize in Go live tests your upload and sets each platform's bitrate. The status bar warns
  while frames are lost and says why.
- Add a source: name it first, see at once if the name is taken, and add a capture card with its
  sound. Any sound can play in every scene or only some.
- Overlay cards show the real overlay. Add to Studio puts one in your scene in one click, sounds
  included.
- Twitch alerts stay connected on a busy upload. Notifications show above dialogs, and drawers
  sit above the status bar.

## 2.1.6

- A status bar along the bottom of the window, like OBS's: live and recording times, CPU,
  frame rate, dropped frames and upload. Click it for Stats.
- Stats has graphs of the last minute and a table of your outputs.
- Drop pictures, videos and sounds onto the Studio to add them as sources.
- Resizing the window or the panels is smooth: no black edges, nothing spilling over the
  panels. The dividers follow your mouse exactly, and the preview can be made as small as
  you like.
- Right-click a source in the preview for its menu; outlines show when you point at a source.
- Scenes as a grid of live pictures.
- Studio settings open in a wide window with the pages down the side.
- Clearer colours: what's picked is solid dark grey, menus highlight the row you point at.
- Menus and dialogs over the preview show cleanly, with rounded corners, and the preview
  dims under a dialog like the rest of the window.
- An open filter folds away when you click elsewhere.

- Group the OBS way: ⌘-click or Shift-click to pick several sources, then right-click › Group
  selected items. Everything stays exactly where it was.
- Inside a group, pick one source and move, resize or nudge it on its own; pick the group to
  move it all. Sources no longer jump when they go into a group.
- Drag several picked sources together in the preview, and hide, lock or transform them all
  at once.
- Hold Alt (Option) while dragging a handle to crop, as in OBS.
- Flipping a source keeps it in place. A source you sized by dragging used to jump half its
  width out of its outline when flipped; if one of yours did, flip it once more.
- The live preview keeps playing when a menu, side panel or window opens over part of it,
  instead of going blank (and staying blank after a side panel closed).
- Updates download in seconds. Ferrocast now fetches updates from a fast mirror, so a
  46 MB update no longer takes minutes in India.
- The update window no longer scrolls the page behind it.
- "What's new" reads properly: sentences no longer break into separate lines, and bold
  text shows as bold.
- The website's Download buttons use the same fast mirror.

## 2.1.1

**The Studio: stream without OBS.** Ferrocast now has OBS's own engine inside it. In Studio ›
Go live, Ferrocast shows your scenes, sources, sound and the live picture in one window, and
goes live to Twitch, YouTube and Kick straight from there.

- Bring your setup: import your OBS scene collections, or Streamlabs Desktop's, in one click.
  Missing files are found for you.
- Everything OBS does: scenes and sources, groups, filters, transitions and stingers, Studio
  Mode with a T-bar, projectors and a multiview, scene collections and profiles, every hotkey,
  undo for everything with a history list.
- Arrange it in the preview: drag sources, resize them by their handles, see every source's
  outline in its own colour, zoom out to see what's off the screen. Drag a source up or down
  in the list to put it on top.
- Recording as OBS has it: MP4 and MOV that survive a crash, splitting, chapters, any
  encoder, replay buffer and Save replay.
- Send straight by SRT, RIST or WebRTC too, next to your platforms.
- A mixer with true-peak meters, monitoring, advanced audio, and low latency sound.
- Works with OBS 32 and OBS 33.
- Set up for me picks good settings for your computer and your upload. The log opens in the
  app with your keys taken out.

**Community** is cleaner: Poll, Giveaway and Goals side by side, your top viewers across the
page, and long lists and settings open in a side panel with search.

**Settings** use the whole window, and the page you're on is plain to see in orange.

## 2.0.0

**Go live everywhere.** Stream once from OBS, and Ferrocast sends it to Twitch, YouTube and Kick
at the same time, plus any server of your own.

- No stream keys to paste: Ferrocast gets each one itself. One click points OBS at Ferrocast,
  one click puts it back. Reconnect Twitch and Kick once so Ferrocast may read the key.
- Test your upload first: Ferrocast says in plain words how many platforms fit.
- While live, each platform has its own health line. One that drops reconnects by itself and
  never stops the others. If your upload can't carry them all, the bottom one pauses for a
  while so the others stay smooth, then comes back.
- Each platform's rules are checked against what OBS really sends, with the number to set.
  Kick takes up to 8,000 kbps: above that it keeps dropping.
- Give Twitch, YouTube or Kick its own title, category or tags.
- Vertical streams: YouTube Shorts live (or your own server) next to your normal stream, from
  OBS's vertical canvas or cut from your stream on your graphics card.
- A note if Aitum Multistream also sends to a platform, so nobody gets your stream twice.

**Themes in OBS.** Put a theme into OBS in one click: a scene per screen with your own game
and camera scene under it, Start show set up, old StreamElements or Streamlabs widgets hidden.
Make it yours changes the colour, font, your name and logo everywhere. Take it out removes only
what Ferrocast added.

**Eleven new themes** with a live world behind every break screen: Hex Pulse, Night Drive,
Wasteland, Circuit, Neon Tunnel, Night Dunes, Lava Forge, Arena Lights, Code Rain City, Orbit
and Deep Sonar. Each has eight screens, with Getting ready, Paused and Offline added.

**Music and sound on your screens.**

- The wave player or a heartbeat line with the song, shown only while music plays, and
  backgrounds that move with the beat. Settings, Music picks where the beat and the song come
  from (Spotify or Music on a Mac, your player on Windows, or a text file).
- A sound element for any screen: a whoosh or riser when it comes on, rain or a soft pad behind
  it, ticks in a timer's last ten seconds and a hit at zero. Real recordings, free to use.
- Timers have six looks: digital, thin, ring, bar, flip cards and words.
- Start show's countdown: choose what happens at zero (switch scene, unmute, start streaming or
  recording, a chat message, a marker), each on or off.

**Also:** Simple and Advanced in Studio, much less text (explanations behind an (i)), and a
log file in Ferrocast's data folder for looking into problems.

## 2.0.0-beta.13

- The sound element uses real recordings: a whoosh, a riser, a cinematic hit, a clock tick, a
  chime and a glitch, plus rain, cold wind, a soft pad and a city at night as loops.

## 2.0.0-beta.12

- Starting soon stays a plain screen when no music plays: the music panel comes and goes with
  the music.
- Long titles on the new themes get smaller instead of wrapping onto the line below.
- Fixes found testing beta.11 in OBS.

## 2.0.0-beta.11

- Eleven new themes with a live world behind every break screen: Hex Pulse, Night Drive,
  Wasteland, Circuit, Neon Tunnel, Night Dunes, Lava Forge, Arena Lights, Code Rain City, Orbit
  and Deep Sonar. Each has eight screens, with Getting ready, Paused and Offline added.
- Music on your screens: the wave player or a heartbeat line with the song, shown only while
  music plays, and backgrounds that move with the beat. Pick where the beat and the song come
  from in Settings, Music (Spotify or Music on a Mac, your player on Windows, or a text file).
- Sound on any screen: a whoosh or riser when it comes on, rain or a synth pad behind it, ticks
  in a timer's last ten seconds and a hit at zero. New overlays in OBS send their sound
  through OBS, so viewers hear it.
- Timers have six looks: digital, thin, ring, bar, flip cards and words.
- Start show's countdown: choose what happens at zero (switch scene, unmute, start streaming or
  recording, a chat message, a marker), each on or off. Timers on screen follow it.

## 2.0.0-beta.10

- A theme in OBS keeps every choice: switching theme or Make it yours keeps where each screen
  goes, what's under it, its Start show job and the mic. The dialog opens on last time's
  choices, and unticking a screen later takes it out of OBS.
- Mic on break screens uses your game scene's mic, never OBS's global Mic/Aux (which viewers
  would hear twice).
- Your theme in OBS updates by itself when something changes it from another tab or a phone.
- Ferrocast keeps a log file (in its data folder, under logs) to look into problems.

## 2.0.0-beta.9

- Mic on break screens: in Advanced, Starting, BRB and Ending can get your mic. Never twice,
  and turning it off takes out only the mics Ferrocast added.
- Make it yours changes the whole colour family, so title gradients follow your colour too.
- Live safety: putting a theme in while you're live never switches what viewers see, and
  Take it out waits while you're live on one of the theme's scenes.
- Quick changes in Make it yours are never lost.

## 2.0.0-beta.8

- Put a theme into OBS in one click. Use on a theme can set it up in OBS too: a scene per
  screen with your own game and camera scene under it, Start show's scenes set, and old
  StreamElements or Streamlabs widgets hidden. Tick the screens you want, or switch to Advanced
  to pick every scene. Undo takes out only what Ferrocast added.
- Make it yours: change a theme's colour, font, your name and logo on every screen at once.
  Screens in OBS follow your theme until you edit one by hand.
- Your theme in OBS, on Studio's OBS tab: make it yours, switch theme in the same scenes, or
  take it out.
- Much less text: explanations are behind an (i) you hover or tap.
- The vertical preview shows exactly the part of the box phones get.
- Stream info's Send to is three switches in one row.

## 2.0.0-beta.7

- Cut the vertical picture from your stream: no vertical canvas needed. Mark your camera and
  game on OBS's picture, pick a layout (camera on top, small camera, half and half, game only)
  and Ferrocast makes the upright stream on your graphics card. The first time, it fetches
  ffmpeg by itself (about 25 MB, checked before it's used).
- Simple and Advanced: Studio has a switch at the top. Advanced shows upload protection's rule
  with its numbers, a server address and retry timing per platform, the local server's port and
  a new stream key, and the vertical layout in exact pixels.
- Pointing OBS at Ferrocast also fixes an old stream key when OBS already points here.

## 2.0.0-beta.6

Everything in beta.5 (its build was stopped), plus two fixes from a real test:

- Aitum Multistream 1.0.8 is noticed too (it doesn't answer OBS's remote control).
- When upload protection pauses a platform, it names the one it keeps smooth correctly.

## 2.0.0-beta.5

- Vertical streams: Studio has a Vertical tab. Point Aitum Vertical (OBS's vertical canvas) at
  Ferrocast in one click, and it goes live on YouTube Shorts or a server of your own, next to
  your normal stream. Ferrocast makes the YouTube stream for you; nothing to paste.
- Stream info per platform: give Twitch, YouTube or Kick its own title, category or tags. The
  Everywhere tab shows what each platform changed.
- If Aitum Multistream also sends to a platform Go live sends to, Ferrocast says so before you
  go live, and while live if a platform gets your stream twice.

## 2.0.0-beta.4

- Upload protection for Go live everywhere: if your upload can't carry every platform, the
  bottom one in your list pauses for a while so the others stay smooth, then comes back by
  itself. Its health line says why, with Resume now. Turn it off under Your platforms.
- A platform that keeps dropping a live stream now starts its retries from the shortest wait
  each time, instead of waiting longer and longer.

## 2.0.0-beta.3

- Go live everywhere (beta): stream once from OBS, and Ferrocast sends it on to Twitch,
  YouTube and Kick at the same time, plus any server of your own. Find it first in Studio.
- Ferrocast gets each platform's stream key by itself, so there's nothing to paste. Reconnect
  Twitch and Kick once so Ferrocast may read the key.
- One click points OBS at Ferrocast, and one click puts OBS back the way it was.
- Test your upload before you go live: Ferrocast says in plain words how many platforms fit.
- While live, each platform has its own health line. One that drops reconnects by itself and
  never stops the others.
- Start streaming in Studio no longer says "OBS stopped streaming" right after starting.

## 1.4.2

- Go live and end your stream from Ferrocast: Studio shows whether OBS is streaming, with
  Start streaming and Stop streaming (it asks first). The go-live checklist can also press
  them for you, and stop a little after your ending scene so viewers see it.
- Stream info can set your YouTube description and thumbnail too. Twitch and Kick don't
  allow either, and Ferrocast says so next to each one.
- Pick Light, Dark or Auto (follows your computer) right in the sidebar.
- The tip page settings show your banner and avatar the way tippers see them.
- The ... menu on your designs no longer gets cut off.
- The alert designer plays sound while you design (it used to start muted).
- Ferrocast's emails (sign-in, weekly report) have a cleaner new look.

## 1.4.1

- Connecting YouTube or Kick opens the sign-in page in your browser by itself. If your
  browser doesn't open, Ferrocast says so, and you can copy the link and paste it in.

## 1.4.0

- Cloud mode, free with an account: run alerts, overlays and the chat bot from Ferrocast's
  servers, set up from the web dashboard on any browser. Your PC can stay off.
- On the PC, Settings › Cloud mode can sync your overlays, alerts and designs with your
  account and use the cloud overlay links in OBS. Both are off until you turn them on.
- Insights (was History): charts for each stream, the best times to stream, top supporters
  and a CSV export. 30 days with a free account, a year with Pro.
- New in Pro: smart moderation that understands Hinglish (every action can be undone),
  smart replies from facts you approve, and a written recap after each stream.
- New in Pro: YouTube chat and the bot from the cloud, without your PC.

## 1.3.1

- Updates arrive on more networks: if one of GitHub's download servers doesn't answer,
  Ferrocast tries another instead of giving up.
- On a Mac, clicking Ferrocast in the Dock opens the window again after you've closed it.
- See which version you run: under the Settings menu, and at the top of the tray menu.

## 1.3.0

- Ferrocast accounts, free and optional. Sign in with Google or an email link from the bottom
  of the sidebar. The app still works without one.
- With an account, the web dashboard works from your phone or any browser, free.
- Pro now belongs to your account: sign in on another PC and it's there (up to 3 PCs).
- Get Pro opens a plans page inside the app; you pay in your browser and Pro turns on here.
- A new Account page: your plan and renewal, billing, signed-in devices (sign out any of
  them) and "Have a code?".

## 1.2.0

- Have a Pro code? Enter it in Settings › Pro. A free-Pro code turns Pro on right away; a
  discount code lowers the price at checkout, and you keep that price when it renews.
- When Pro is on sale, Settings › Pro shows the sale price with the old price crossed out.

## 1.1.0

- Updates you can see: when a new version is out, the sidebar says so. Read what's new,
  press Update now, watch the download, then restart when you're ready. Ferrocast never
  restarts on its own, and never while you're live.
- Settings › Updates has Check for updates, shows when it last looked, and says what went
  wrong (offline, a failed signature check) and what to do.
- The motion designer: 11 entrances, 9 text effects, 9 exits, idle loops, particles,
  punches and recipes for every alert look. Bigger tips can hit harder.
- New built-in sounds (Crystal and Felt sets) in a picker that plays as you browse.
  New alerts start with a suggested sound for their event.
- Buy Pro in three clear steps in Settings › Pro, and Pro now looks and feels like Pro.
- Fixed in 1.0.1: links to the browser, the Mac installer's background, alert previews
  and uploaded pictures in the designer.

## 1.0.1

- Links to the web (Twitch activation, checkout, tip and goal pages) open in your browser
  from the Mac app.
- The Mac installer window shows its background and icon places again.

## 1.0.0

- The first stable release: alerts, overlays, merged chat, the chatbot and moderation for
  Twitch, YouTube and Kick, all on your own computer.
