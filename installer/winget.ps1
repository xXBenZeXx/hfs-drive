# Makes the files for winget from the setup that build.ps1 has built, and checks them.
# With an address for the setup, they can be tried out before it is on GitHub.
param([string]$Url)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$version = [regex]::Match((Get-Content "$root\Cargo.toml" -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
$setup = "$PSScriptRoot\output\HFS-Drive-Setup-$version.exe"
$hash = (Get-FileHash $setup).Hash
$published = "https://github.com/xXBenZeXx/hfs-drive/releases/download/v$version/HFS-Drive-Setup-$version.exe"
$values = @{ version = $version; hash = $hash; date = Get-Date -Format 'yyyy-MM-dd'; url = if ($Url) { $Url } else { $published } }

# Their place in https://github.com/microsoft/winget-pkgs is manifests/h/HFSDrive/HFSDrive, in a folder
# with the version as its name.
$folder = "$PSScriptRoot\output\winget"
New-Item -ItemType Directory -Force $folder | Out-Null
foreach ($file in Get-ChildItem "$PSScriptRoot\winget\*.yaml") {
  $text = [IO.File]::ReadAllText($file.FullName)
  foreach ($name in $values.Keys) { $text = $text.Replace("{$name}", $values[$name]) }
  [IO.File]::WriteAllText("$folder\$($file.Name)", $text)
}
winget validate --manifest $folder
if ($LASTEXITCODE) { exit 1 }
$folder
if ($Url) { exit 0 }

# winget only accepts exactly this file, and two builds of the same version differ.
$copy = [IO.Path]::GetTempFileName()
try {
  $ProgressPreference = 'SilentlyContinue'
  Invoke-WebRequest $published -OutFile $copy -UseBasicParsing
  if ((Get-FileHash $copy).Hash -ne $hash) { throw "The setup on GitHub is not the same file as $setup" }
  'The setup on GitHub is the same file. The files for winget can be submitted.'
} catch [Net.WebException] {
  "Nobody can download the setup from $published yet, so the files cannot be submitted."
} finally {
  Remove-Item $copy
}
