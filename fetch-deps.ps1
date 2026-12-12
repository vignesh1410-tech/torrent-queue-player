# Populates dist\mpv and dist\shaders (bundled with the installer).
# mpv: shinchiro/mpv-winbuild-cmake (the Windows build linked from mpv.io), pinned + SHA-256 checked.
# Shaders: bloc97/Anime4K (MIT).
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$mpvUrl  = 'https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20261210/mpv-x86_64-20261210-git-afd386480c.7z'
$mpvSha  = 'f91b579ecbbf620c7dcd4de100e5a79589fb5ea224e9d2e95c78c792d5eea63a'
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("tqp-deps-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $tmp, "$tmp\x", "$root\dist\mpv", "$root\dist\shaders" | Out-Null

try {
    if (-not (Test-Path "$root\dist\mpv\mpv.exe")) {
        Write-Host 'Downloading mpv...'
        curl.exe -sSL -o "$tmp\mpv.7z" $mpvUrl
        $h = (Get-FileHash "$tmp\mpv.7z" -Algorithm SHA256).Hash.ToLower()
        if ($h -ne $mpvSha) { throw "mpv archive hash mismatch: $h" }
        & "$env:SystemRoot\System32\tar.exe" -xf "$tmp\mpv.7z" -C "$tmp\x"
        Copy-Item "$tmp\x\mpv.exe", "$tmp\x\d3dcompiler_43.dll" "$root\dist\mpv\"
        if (Test-Path "$tmp\x\mpv") { Copy-Item "$tmp\x\mpv" "$root\dist\mpv\mpv" -Recurse -Force }
    }

    # uosc: on-video controls, menus, subtitle search (LGPL-2.1). Pinned release, hash checked.
    $pc = "$root\dist\mpv\portable_config"
    if (-not (Test-Path "$pc\scripts\uosc\main.lua")) {
        Write-Host 'Downloading uosc 5.13.0...'
        $zip = "$tmp\uosc.zip"
        Invoke-WebRequest 'https://github.com/tomasklaen/uosc/releases/download/5.13.0/uosc.zip' -OutFile $zip -UseBasicParsing
        $hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
        if ($hash -ne '4be9da3289285300fa374496c3f1bfd7bb20ac08e890d25bd5a06b28eebe4882') { throw "uosc.zip hash mismatch: $hash" }
        New-Item -ItemType Directory -Force $pc | Out-Null
        Expand-Archive $zip -DestinationPath $pc -Force
        Remove-Item "$pc\scripts\uosc\bin\ziggy-linux", "$pc\scripts\uosc\bin\ziggy-darwin" -ErrorAction SilentlyContinue
    }
    # thumbfast: seek-bar thumbnails (MPL-2.0). Pinned commit, hash checked.
    if (-not (Test-Path "$pc\scripts\thumbfast.lua")) {
        Write-Host 'Downloading thumbfast...'
        $tf = "$tmp\thumbfast.lua"
        Invoke-WebRequest 'https://raw.githubusercontent.com/po5/thumbfast/3b02f84d6f1fd2fd94110357e06b989883420a8c/thumbfast.lua' -OutFile $tf -UseBasicParsing
        $hash = (Get-FileHash $tf -Algorithm SHA256).Hash.ToLower()
        if ($hash -ne '6f695a6ca40e0e34be11f67d64f184be34aebd104747420b84bd6e0af7464212') { throw "thumbfast.lua hash mismatch: $hash" }
        New-Item -ItemType Directory -Force "$pc\scripts" | Out-Null
        Copy-Item $tf "$pc\scripts\thumbfast.lua"
    }
    # the app's own mpv.conf, input.conf (right-click menu), uosc.conf, thumbfast.conf
    # and the uosc / thumbfast licence texts
    Copy-Item "$root\assets\portable_config\*" $pc -Recurse -Force

    Write-Host 'Downloading Anime4K shaders...'
    $tree = Invoke-RestMethod 'https://api.github.com/repos/bloc97/Anime4K/git/trees/master?recursive=1' -Headers @{ 'User-Agent' = 'tqp-build' }
    $files = $tree.tree | Where-Object { $_.type -eq 'blob' -and $_.path -like 'glsl/*.glsl' }
    foreach ($f in $files) {
        $dest = Join-Path "$root\dist\shaders" (Split-Path $f.path -Leaf)
        if (Test-Path $dest) { continue }
        $enc = ($f.path -split '/' | ForEach-Object { [Uri]::EscapeDataString($_) }) -join '/'
        Invoke-WebRequest "https://raw.githubusercontent.com/bloc97/Anime4K/master/$enc" -OutFile $dest -UseBasicParsing
    }
    # "Detail" preset: FSRCNNX (igv, LGPL-3.0) and adaptive-sharpen (bacondither, BSD 2-clause).
    # Pinned: release tag 1.1 and gist revision 572f590, each checked by SHA-256.
    $extra = @(
        @{ name = 'FSRCNNX_x2_8-0-4-1.glsl';  url = 'https://github.com/igv/FSRCNN-TensorFlow/releases/download/1.1/FSRCNNX_x2_8-0-4-1.glsl';  sha = 'e800dbc5c1c95185cc82216c597724533ff5f2880179f256eef600f03e8dc2ae' },
        @{ name = 'FSRCNNX_x2_16-0-4-1.glsl'; url = 'https://github.com/igv/FSRCNN-TensorFlow/releases/download/1.1/FSRCNNX_x2_16-0-4-1.glsl'; sha = 'd5a24a271e5d9a3f7f7a053b150c460a44c25b3cf7f770857d57cc3a2e1c9965' },
        @{ name = 'adaptive-sharpen.glsl';    url = 'https://gist.githubusercontent.com/igv/8a77e4eb8276753b54bb94c1c50c317e/raw/572f59099cd0e3eb5e321a6da0a3d90a7382e2dc/adaptive-sharpen.glsl'; sha = '827fb3d662ac9a91b4075e9117fe6e1dbc1c06d85959ba719cdb954dfb7fb8e4' },
        # "FSR" and "NIS" presets: AMD FSR 1.0.2 and NVIDIA Image Scaling 1.0.2 as mpv shaders (ports by agyild, MIT).
        # Pinned to the 2022 gist revisions: the later revisions need --vo=gpu-next.
        @{ name = 'FSR.glsl';      url = 'https://gist.githubusercontent.com/agyild/82219c545228d70c5604f865ce0b0ce5/raw/2623d743b9c23f500ba086f05b385dcb1557e15d/FSR.glsl';      sha = '56d8597fc6b7bf6d13f8c3b2bdf1cdc43b06175d51746aab44cf1dca16929b9e' },
        @{ name = 'NVScaler.glsl'; url = 'https://gist.githubusercontent.com/agyild/7e8951915b2bf24526a9343d951db214/raw/05f00864228871ffd157daa9beb2db8fa7412cfa/NVScaler.glsl'; sha = 'bac778ec0108d272e4dad97794a3c257e65bbebd52aa762f95bce930cbd6b73c' }
    )
    foreach ($e in $extra) {
        $dest = Join-Path "$root\dist\shaders" $e.name
        if (Test-Path $dest) { continue }
        $part = "$tmp\$($e.name)"
        Invoke-WebRequest $e.url -OutFile $part -UseBasicParsing
        $hash = (Get-FileHash $part -Algorithm SHA256).Hash.ToLower()
        if ($hash -ne $e.sha) { throw "$($e.name) hash mismatch: $hash" }
        if ($e.name -eq 'adaptive-sharpen.glsl') {
            # the only change to this file: strength 1.0 -> 0.5 (mild)
            $text = [IO.File]::ReadAllText($part)
            $mild = $text.Replace('#define curve_height    1.0', '#define curve_height    0.5')
            if ($mild -eq $text) { throw 'adaptive-sharpen.glsl: strength line not found' }
            [IO.File]::WriteAllText($dest, $mild)
        } else { Copy-Item $part $dest }
    }
    $need = 'Clamp_Highlights','Restore_CNN_S','Restore_CNN_M','Restore_CNN_L','Restore_CNN_Soft_M',
            'Upscale_CNN_x2_S','Upscale_CNN_x2_M','Upscale_CNN_x2_L','Upscale_Denoise_CNN_x2_M',
            'AutoDownscalePre_x2','AutoDownscalePre_x4'
    foreach ($n in $need) { if (-not (Test-Path "$root\dist\shaders\Anime4K_$n.glsl")) { throw "missing shader Anime4K_$n.glsl" } }
    Write-Host ("Done: {0} shaders, mpv at dist\mpv\mpv.exe" -f (Get-ChildItem "$root\dist\shaders\*.glsl").Count)
}
finally { Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue }
