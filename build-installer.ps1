# Builds the release exe and the installer (installer\TorrentQueuePlayer-Setup.exe).
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

if (-not (Test-Path 'dist\mpv\mpv.exe') -or -not (Get-ChildItem 'dist\shaders\*.glsl' -ErrorAction SilentlyContinue)) {
    & "$PSScriptRoot\fetch-deps.ps1"
}

cargo build --release
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$iscc = @(
    "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
    "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($cmd) { $iscc = $cmd.Source }
}
if (-not $iscc) { throw 'Inno Setup 6 not found. Install: winget install -e --id JRSoftware.InnoSetup' }

& $iscc installer.iss
if ($LASTEXITCODE -ne 0) { throw 'ISCC failed' }
Get-Item 'installer\TorrentQueuePlayer-Setup.exe' | Select-Object FullName, @{n='MB';e={[math]::Round($_.Length/1MB,1)}}
