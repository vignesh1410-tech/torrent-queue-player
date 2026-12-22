# Assembles the portable folder out\TorrentQueuePlayer from the release exe and dist\.
# Run after `cargo build --release` and `.\fetch-deps.ps1`.
param([switch]$Zip)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
$exe = Join-Path $targetDir 'release\torrent-queue-player.exe'
if (-not (Test-Path $exe)) { throw "Not found: $exe. Run 'cargo build --release' first." }
& (Join-Path $root 'scripts\check-exe-version.ps1') -Exe $exe
if (-not (Test-Path (Join-Path $root 'dist\mpv\mpv.exe'))) { throw "dist\mpv\mpv.exe is missing. Run '.\fetch-deps.ps1' first." }

$out = Join-Path $root 'out\TorrentQueuePlayer'
if (Test-Path $out) { Remove-Item $out -Recurse -Force }
New-Item -ItemType Directory -Force $out | Out-Null

Copy-Item $exe (Join-Path $out 'TorrentQueuePlayer.exe')
Copy-Item (Join-Path $root 'dist\mpv') (Join-Path $out 'mpv') -Recurse
Copy-Item (Join-Path $root 'dist\shaders') (Join-Path $out 'shaders') -Recurse
foreach ($f in 'LICENSES.txt', 'CHANGELOG.txt') {
    Copy-Item (Join-Path $root $f) $out
}
Copy-Item (Join-Path $root 'assets\icon.ico') $out

# mpv writes a cache folder while it runs; it does not belong in a package
$cache = Join-Path $out 'mpv\portable_config\cache'
if (Test-Path $cache) { Remove-Item $cache -Recurse -Force }

$size = (Get-ChildItem $out -Recurse -File | Measure-Object Length -Sum).Sum / 1MB
Write-Host ("Portable folder: {0} ({1:N0} MB)" -f $out, $size)

if ($Zip) {
    $version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"(.+)"').Matches[0].Groups[1].Value
    $zipPath = Join-Path $root "out\TorrentQueuePlayer-$version-win64.zip"
    if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
    Compress-Archive -Path $out -DestinationPath $zipPath
    Write-Host "Zip: $zipPath"
}
