# Makes the README.txt of the setup: the README without pictures and HTML, which only GitHub can show.
$ErrorActionPreference = 'Stop'
$text = [IO.File]::ReadAllText("$(Split-Path $PSScriptRoot)\README.md").Replace("`r", '')
# Everything before the first heading is the header with logo, buttons and links.
$text = "# HFS Drive`n`nOpen your Mac drives in Windows.`n`n" + $text.Substring($text.IndexOf("`n## ") + 1)
$text = $text -replace '<summary><b>(.*?)</b></summary>', '### $1' -replace '</?(details|br|sub|img)\b[^>]*>', ''
$text = ($text -replace "`n{3,}", "`n`n").Trim() + "`n"
if ($text -match '<[a-z/]') { throw 'There is still HTML in the text for the setup' }
New-Item -ItemType Directory -Force "$PSScriptRoot\output" | Out-Null
[IO.File]::WriteAllText("$PSScriptRoot\output\README.txt", $text.Replace("`n", "`r`n"), (New-Object Text.UTF8Encoding $true))
