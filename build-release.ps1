# Builds the release exe without local folder names inside it.
# A plain `cargo build --release` stores source paths such as C:\Users\<name>\.cargo\... in the exe.
# This script maps those prefixes to short neutral names. Use it for any exe you hand to other people.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }

$flags = @(
    "--remap-path-prefix=$cargoHome=cargo",
    "--remap-path-prefix=$rustupHome=rustup",
    "--remap-path-prefix=$root=src-root",
    "--remap-path-prefix=$env:USERPROFILE=home"
)
# CARGO_ENCODED_RUSTFLAGS separates flags with 0x1f, so paths with spaces work
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
# C code inside dependencies (aws-lc, the TLS library) stores its own source paths through __FILE__.
# rustc's remap does not reach it; the MSVC compiler has its own switch for the same job.
$oldCflags = $env:CFLAGS
$env:CFLAGS = "/experimental:deterministic /pathmap:$($env:USERPROFILE)=home"

Push-Location $root
try { cargo build --release; if ($LASTEXITCODE -ne 0) { throw "cargo build failed" } }
finally { Pop-Location; Remove-Item Env:\CARGO_ENCODED_RUSTFLAGS; $env:CFLAGS = $oldCflags }
