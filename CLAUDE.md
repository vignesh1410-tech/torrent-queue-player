# Torrent Queue Player: notes for Claude

## Known pitfalls

- Installing a stale exe: `build-release.ps1` leaves the new exe in `$CARGO_TARGET_DIR\release\torrent-queue-player.exe` and does not update `TorrentQueuePlayer\TorrentQueuePlayer.exe`; twice an old build was installed from there. Guard: `scripts\check-exe-version.ps1 -Exe <exe>` fails unless the exe carries the version in Cargo.toml. `package.ps1` (and so CI) runs it; run it on any exe before installing it by hand.
