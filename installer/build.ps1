# Builds the programs and the setup. Needs Rust and Inno Setup 6.
# The programs for ARM are built by .github/workflows/arm.yml, and -Arm is the folder with them. Without it, the setup
# is only for Intel and AMD.
param(
  [string]$Iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
  [string]$Arm,
  [switch]$OnlyPrograms
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
# Rust stores source paths in the programs. They must not tell the user name of whoever built them.
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$flags = @("--remap-path-prefix=$cargo=cargo", "--remap-path-prefix=$root=hfs-drive")
# With Microsoft's tools, the programs would need a library that is not part of Windows.
if ((rustc -vV) -match '^host: .*-msvc$') { $flags += '-Ctarget-feature=+crt-static' }
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
cargo build --release --manifest-path "$root\Cargo.toml"
if ($LASTEXITCODE) { exit 1 }
if ($OnlyPrograms) { exit 0 }
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "$root\target" }
$version = [regex]::Match((Get-Content "$root\Cargo.toml" -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
& "$PSScriptRoot\readme.ps1"
$options = @("/DVersion=$version", "/DBin=$target\release")
if ($Arm) { $options += "/DArm=$((Resolve-Path $Arm).Path)" }
& $Iscc /Qp $options "$PSScriptRoot\hfsdrive.iss"
exit $LASTEXITCODE
