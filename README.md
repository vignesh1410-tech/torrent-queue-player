# Torrent Queue Player

A Windows video player for watching a long series from torrents on a drive with little free space. Paste a magnet link, pick the episodes, and watch. The app streams the episode you are watching, downloads the next few in the background, and deletes episodes after you have watched them.

It is written in Rust. Playback runs in [mpv](https://mpv.io), embedded in the app window. Torrents run on [librqbit](https://github.com/ikatson/rqbit).

![Playing an episode](docs/screenshot.png)

![Presets, enhancement stages and playlist](docs/screenshot-panels.png)

## What it does

**Playlist and downloads**

- Add magnet links, `.torrent` files, or local video files and folders. A file chooser lets you tick the episodes you want.
- Plays an episode while it downloads. Playback starts when enough is buffered, and the header shows an estimate of when it can play without pauses.
- Downloads the next 4 episodes ahead (adjustable) and nothing more.
- A torrent behind another one waits for its turn and downloads nothing until playback reaches it, so a torrent larger than the free space can be queued.
- Season-aware: reads S02E05 and Season folders, labels episodes S2 E1, per-season selection in the Add dialog, specials kept apart, filler as `S2:5-7`.
- Deletes an episode once you have watched 90 % of it (adjustable, can be turned off). One watched episode is kept for uploading to other peers.
- Filler episodes: type the numbers to leave out, or fetch the list for a show from a filler list site with one click. A filler episode still plays when you start it by hand, and the playlist goes on in order after it.
- Stops downloading when free space drops under a limit (default 5 GB).
- Emptied files of watched episodes are hidden in the download folder, so it shows only episodes that hold data.
- Playlist headings per show with watched count, time left and a progress line.
- Continues where you left off after a restart.
- Any episode can be started at any time, also while another one plays. Starting an earlier episode puts the watched ones after it back in the playlist, so playback continues in order from there.
- A card with the next episode shows 10 s before the end, with Play now and Cancel.
- Disk use per torrent and in total.
- Download everything per torrent, with optional hours (for example 01:00 to 07:00). Day and night speed limits.
- Incoming port status. Search box for sites you enter yourself; none are bundled (Options, More settings, Search).
- Optional: spread peer connections over several network adapters (Wi-Fi, Ethernet, phone hotspot), with a daily allowance for metered ones.

**Picture**

- Upscaling presets that switch while the video plays: Anime4K (Fast, Balanced, Quality, Ultra, Soft, Denoise), FSRCNNX (Detail), AMD FSR 1, NVIDIA Image Scaling, and NVIDIA RTX Video Super Resolution on RTX cards.
- Auto picks a preset from the source resolution.
- Custom enhancement: combine one clean-up stage, one upscaler and a sharpener, and save up to 3 stacks as your own presets.
- Sharpen, anti-ringing, deband and colour controls. Each show keeps its own picture and sound settings.
- Renders on the graphics adapter you choose, which matters on laptops with two.

**Playback**

- Skip intro and outro per show, from chapter names or from times you set once.
- English audio and subtitles by default. A track you pick by hand stays picked for the following episodes.
- Online subtitle search, subtitle style, second subtitle line.
- Sound enhancers (loudness normaliser, night mode, voice boost), 10-band equaliser.
- Keyboard layout follows PotPlayer. Options, More settings, Keyboard shortcuts lists every action with its keys; Add key waits for the next key press. Changes are saved in `data\input.conf`; the PotPlayer layout puts everything back. An mpv default layout is included.
- Light mode in Options; accent colour in Options, More settings, Appearance. Text keeps a contrast of 4.5:1 or more.
- Media keys (play/pause, next, previous, stop) and an XInput controller work while the window is in front.
- The episode that plays shows in the Windows media panel (beside the volume flyout) with its position and a picture from it; play, pause, next, previous and the seek bar there control the app. Phone docks that read this panel, such as Orbit, show and control the episode with no extra setup. It can be switched off in Options.
- Playback pauses when the laptop lid closes, the screen turns off or Windows goes to sleep. The app only listens to these Windows notices.
- Bookmarks, go to time, A-B repeat, screenshots, copy frame to clipboard.
- Sleep timer: pause after a number of episodes or minutes. It pauses the video and does nothing else.
- Picture-in-picture (Ctrl+M, or the button in the header and on the video): a small frameless video window above other windows, in the bottom right corner at first, with only play/pause, next episode and a button back to the full window. Drag the strip above the picture to move it; drag an end of the strip or turn the mouse wheel over it to size it.
- Clip export (Ctrl+K): saves the part between the A and B marks as an .mkv file.
- Watch history: play time and finished episodes per day.

**Watch on phone**

- Turn on Watch on phone in Options. The app serves a page with a player and the playlist for phones in the same network on port 42421. Scan the QR code once and bookmark the page (or add it to the home screen).
- The link stays the same: `http://tqp.local:42421/<secret>/`. The app answers multicast DNS for the name `tqp.local`, so the link does not depend on the PC's address. The page opened from the QR code switches to it by itself when the phone can use the name (Android 12 and later, as a rule); otherwise the link with the PC's address works too.
- The phone plays in its browser, from where you stopped. The bundled mpv converts the episode on the fly to H.264 and AAC, up to 720p, with the subtitles drawn into the picture, because phone browsers do not play AC3 sound or Matroska subtitles. Seeking starts a new conversion from that point.
- The PC stops when the phone plays. The page sends its position every 5 seconds and when it closes: back on the PC, the episode goes on where the phone stopped. An episode played past the watched mark on the phone counts as watched, and the next one starts on the phone by itself.
- The page also has "Watched, next one" and "Open in VLC" (the file as it is, without position sync).
- Only devices in the home network (private addresses) with the link get in; the link holds a random part made once. Nothing in Windows is changed: no firewall rule and no port forward.

**Simple by default**

- The options panel shows five settings: Picture (Auto, Off or your own preset), Subtitles, Play the next episode, Delete watched episodes and Light mode. Everything else is under More settings, folded at each start, and keeps working with the values it has.
- The right-click menu on the video holds the common actions (play/pause, next and previous episode, skip 85 s, subtitles, audio, picture, picture-in-picture, fullscreen, open). The rest is under More. Every key works as before.
- The right-click menu of a playlist row shows only what can be done to that episode now.

The app never shuts down the computer or puts it to sleep.

## Download

Get the zip from the [Releases](../../releases) page, unpack it anywhere, and run `TorrentQueuePlayer.exe`. There is no installer. Settings, the playlist and downloads stay inside the app folder (`data\` and `downloads\`), so the folder can be moved or copied as a whole.

The app checks this repository for a newer release and installs it on a click; the zip is verified against its SHA-256 first. Settings and downloads are not touched. The check at start can be switched off in Options, More settings, About.

Requirements: Windows 10 or 11, 64-bit. A dedicated GPU is needed for the heavier presets; Off and Fast run on integrated graphics.

Windows may show a SmartScreen warning because the exe is not signed. Windows Firewall may ask once about incoming connections; these are other peers connecting for uploads (TCP port 42420). Denying it does not stop downloads.

## Build from source

You need:

- Windows 10 or 11, 64-bit
- [Rust](https://rustup.rs) stable with the MSVC toolchain (edition 2024, tested with 1.100)
- Visual Studio Build Tools with the "Desktop development with C++" workload
- PowerShell 5.1 or later

Steps:

```powershell
git clone https://github.com/vignesh1410-tech/torrent-queue-player.git
cd torrent-queue-player

# 1. Build the app (plain `cargo build --release` also works; this script keeps your
#    local folder names, such as C:\Users\<name>, out of the exe)
.\build-release.ps1

# 2. Download mpv, the shaders, uosc and thumbfast into dist\ (each file is checked against a pinned SHA-256)
.\fetch-deps.ps1

# 3. Put the exe and the downloaded parts into one portable folder
.\package.ps1
```

The result is `out\TorrentQueuePlayer\`. Run `TorrentQueuePlayer.exe` from there. `package.ps1 -Zip` also writes `out\TorrentQueuePlayer-<version>-win64.zip`.

If the linker fails with `LNK1104` because the path is too long, build into a short folder:

```powershell
$env:CARGO_TARGET_DIR = "C:\tqp-target"
cargo build --release
```

Run the tests with `cargo test`.

### Layout

| Path | Content |
|---|---|
| `src\main.rs` | Window, panels, playlist (egui) |
| `src\backend.rs` | Torrent session, download window, mpv control over JSON IPC, state |
| `src\stream.rs` | Local HTTP range server that feeds mpv from a torrent while it downloads |
| `src\phone.rs` | Phone page in the home network: playlist, streams, hand-off to VLC |
| `src\net.rs` | SOCKS5 proxy inside the app for the several-networks option |
| `src\types.rs` | Settings, commands, view types |
| `src\keys.rs` | Keyboard shortcuts: the bundled layout and the user's changes |
| `src\pad.rs` | Media keys and game controller |
| `src\smtc.rs` | Windows media panel (System Media Transport Controls): now playing, and its buttons |
| `src\power.rs` | Pause on lid close, screen off or sleep (listens to Windows power notices) |
| `src\update.rs` | Updater: latest release from this repository, SHA-256 check, file swap |
| `src\upnp.rs` | Reports whether the router took the port forward |
| `src\theme.rs` | Dark and light colours, accent colour |
| `assets\portable_config\` | mpv configuration: key bindings, uosc options |
| `fetch-deps.ps1` | Downloads the pinned third-party parts |
| `package.ps1` | Assembles the portable folder |
| `scripts\check-exe-version.ps1` | Fails unless an exe carries the version in Cargo.toml; run by `package.ps1` |

## How it works

- mpv runs as a child process and draws into a child window of the app (`--wid`). The app controls it through mpv's JSON IPC pipe.
- Fullscreen is a borderless app window one pixel taller than the screen. A window exactly the size of the screen lets Windows and the graphics driver present the app's own surface directly and leave out the mpv child window, which shows as a black picture.
- Because of that extra pixel, Windows does not treat the window as fullscreen by itself, so the taskbar would stay on top. The app marks the window as fullscreen (`ITaskbarList2::MarkFullscreenWindow`) and keeps it above the taskbar while the app is in front. The taskbar re-checks only when a window is activated, so shortly after entering fullscreen the app activates a hidden 1x1 off-screen window and then its own window again. When another app comes forward, the window drops back under it.
- For an episode that is still downloading, mpv reads from a local HTTP server inside the app. The server reads from librqbit's file stream, which fetches the pieces mpv asks for first.
- A watched file is not removed from disk while the torrent is active. Its middle is turned into a sparse hole, and the first and last pieces stay, because neighbouring episodes share those pieces.

## Limits

- Windows only.
- Web-seed-only torrents do not download (librqbit has no web seed support).
- BitTorrent is not anonymous. Peers see your IP address while you download and upload. librqbit 9.1 does not encrypt peer traffic.
- RTX Video needs an NVIDIA RTX card and "RTX Video Enhancement: Super Resolution" switched on in the NVIDIA app.
- DLSS cannot be used for video; it needs motion data from a game engine.

## Use it for content you may download

This is a player and a BitTorrent client. What you download with it is your responsibility. Use it for content you have the right to download and share.

## Third-party parts

The release zip contains these unmodified parts. Their licence texts are in `LICENSES.txt` and `mpv\portable_config\licenses\`.

| Part | Licence | Source |
|---|---|---|
| mpv (shinchiro Windows build) | GPL-2.0-or-later | https://github.com/mpv-player/mpv, build: https://github.com/shinchiro/mpv-winbuild-cmake |
| uosc | LGPL-2.1 | https://github.com/tomasklaen/uosc |
| thumbfast | MPL-2.0 | https://github.com/po5/thumbfast |
| Anime4K shaders | MIT | https://github.com/bloc97/Anime4K |
| FSRCNNX shaders | LGPL-3.0 | https://github.com/igv/FSRCNN-TensorFlow |
| adaptive-sharpen shader | BSD-2-Clause | https://gist.github.com/igv |
| FSR and NIS shader ports | MIT | https://gist.github.com/agyild |

The app's own Rust dependencies (librqbit, eframe/egui, tokio and others) are listed in `Cargo.toml`.

## Licence

The source code in this repository is under the MIT licence, see [LICENSE](LICENSE). The bundled third-party parts keep their own licences.
