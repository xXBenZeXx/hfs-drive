# Builds the programs and the setup. Needs Rust and Inno Setup 6.
param([string]$Iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe")
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
# Rust stores source paths in the programs. They must not tell the user name of whoever built them.
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$cargo=cargo", "--remap-path-prefix=$root=hfs-drive") -join [char]0x1f
cargo build --release --manifest-path "$root\Cargo.toml"
if ($LASTEXITCODE) { exit 1 }
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "$root\target" }
$version = [regex]::Match((Get-Content "$root\Cargo.toml" -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
& "$PSScriptRoot\readme.ps1"
& $Iscc /Qp "/DVersion=$version" "/DBin=$target\release" "$PSScriptRoot\hfsdrive.iss"
exit $LASTEXITCODE
