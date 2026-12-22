# Fails when an exe does not carry the version in Cargo.toml.
# Run it on any exe before it is installed or packaged:
#   .\scripts\check-exe-version.ps1 -Exe <path to TorrentQueuePlayer.exe>
# Guards against installing or shipping a stale build (see CLAUDE.md, Known pitfalls).
param([Parameter(Mandatory)][string]$Exe)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"(.+)"').Matches[0].Groups[1].Value
if (-not (Test-Path $Exe)) { throw "Not found: $Exe" }
$text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($Exe))
# the update check's user agent is built into the exe at compile time: an exact mark of its version
if (-not $text.Contains("TorrentQueuePlayer/$version")) {
    throw "Stale exe: $Exe does not carry version $version from Cargo.toml"
}
Write-Host "Exe version ${version}: OK ($Exe)"
