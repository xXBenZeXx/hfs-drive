<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.png">
  <img src="docs/banner-light.png" width="720" alt="HFS Drive. Open your Mac drives in Windows.">
</picture>

[![Latest release](https://img.shields.io/github/v/release/xXBenZeXx/hfs-drive?label=release&color=1f66dc)](https://github.com/xXBenZeXx/hfs-drive/releases/latest) ![Windows 10 and 11](https://img.shields.io/badge/Windows-10%20%7C%2011-1f66dc) [![MIT licence](https://img.shields.io/badge/licence-MIT-1f66dc)](LICENSE.txt)

Plug a Mac drive into your PC and it appears in the Explorer like any other drive.<br>
Free, open source, and no Mac needed.

<a href="https://github.com/xXBenZeXx/hfs-drive/releases/latest"><img src="docs/button.png" width="250" alt="Download for Windows"></a>

[What it opens](#what-it-opens) · [Install](#install) · [How to use it](#how-to-use-it) · [Questions](#questions) · [Details](DETAILS.md)

<img src="docs/hero.png" alt="A Mac drive in the Explorer, and the window of HFS Drive with the commands Open, Copy everything, Check drive, Allow writing and Eject">

</div>

## What you can do with it

- **Open Mac drives.** They get a drive letter, and you use your files as usual. Encrypted drives open with their password.
- **Save an old drive.** "Copy everything" copies all files to your PC and compares every copy with the original.
- **Open disk images and backups.** Double-click a `.dmg`, or open a Time Machine backup on a NAS.
- **Check a drive.** Find out whether its list of files is damaged and what the drive says about its hardware. Nothing is changed.
- **Set up a drive for a Mac.** Format a USB drive or an SD card in Windows. If you like, one part is for the Mac and one for Windows.

## What it opens

| | Read | Write |
|---|:---:|:---:|
| **HFS+** (Mac OS Extended), also encrypted | ✅ | ✅ |
| **APFS**, also encrypted | ✅ | 🧪 |
| **Disk images** (`.dmg`, `.sparseimage`, DiskCopy 4.2), also encrypted | ✅ | ❌ |
| **Time Machine** backups, on a drive or a NAS, also encrypted | ✅ | ❌ |
| **Old HFS**, from Macs before 1998 | ✅ | ❌ |
| **Fusion Drive** and RAID | ❌ | ❌ |

🧪 Writing to APFS is [experimental](DETAILS.md#writing-to-apfs). A mistake could destroy everything on the drive, so only allow it if you have a copy of all files somewhere else. Startup disks with APFS can only be read.

## Install

1. Download `HFS-Drive-Setup` from the [latest release](https://github.com/xXBenZeXx/hfs-drive/releases/latest).
2. Start it. The setup also installs [WinFsp](https://github.com/winfsp/winfsp), which HFS Drive needs.
3. Plug in your Mac drive.

You need a 64-bit PC with Windows 11, or Windows 10 version 1809 or later.

The same setup is also for PCs with Windows 11 and an ARM processor, such as Snapdragon. This is new and was only tested [on a virtual machine without a real USB drive](DETAILS.md#what-was-tested) so far.

<details>
<summary><b>Windows or Edge shows a warning</b></summary>
<br>

The setup has no digital signature, and not many people have downloaded it yet. That is why there may be two warnings:

- **Edge, after the download:** "isn't commonly downloaded". Point at the message, click the three dots and then "Keep". In the next window, click the small arrow next to "Delete" and then "Keep anyway".
- **Windows, when you start it:** "Windows protected your PC". Click "More info" and then "Run anyway".

</details>

<details>
<summary><b>Smart App Control blocks the setup</b></summary>
<br>

If Smart App Control is on in Windows 11, Windows blocks the setup completely. You see a message about it, or the setup stops with "Error 4551: An Application Control policy has blocked this file". Windows allows no exception for a single program, so HFS Drive can only be installed, updated or uninstalled while Smart App Control is off.

The switch is in Windows Security under "App & browser control". Think twice before you turn it off: Smart App Control checks every program you start, not only HFS Drive. Some versions of Windows cannot turn it on again without being reinstalled.

</details>

## How to use it

Click the HFS Drive symbol next to the clock. If you do not see it, click the small arrow there, or open HFS Drive in the start menu.

| Command | What it does |
|---|---|
| **Open** | Shows the files in the Explorer. For an encrypted drive, choose "Enter password" first. |
| **Copy everything** | Saves all files in a folder on the PC and lists what could not be read. |
| **Check drive** | Looks for damage in the list of files, and asks the drive [about its hardware](DETAILS.md#checking-a-drive). Nothing is changed. |
| **Allow writing** | Lets you change files on the drive. Until then, it can only be read. |
| **Eject** | Always do this before you unplug the drive. You also find it with a right-click on the drive in the Explorer. |
| **Format a drive for Mac** | Deletes everything on a USB drive or an SD card and [sets it up for a Mac](DETAILS.md#formatting-a-drive). It can also have several parts. |

**Backup on a NAS:** Choose "Open a disk image or a backup" and pick the folder that ends in `.sparsebundle` or `.backupbundle`. Do not open it while the Mac is backing up.

## Careful with your files

<img src="docs/copy.png" alt="HFS Drive copies an old iMac drive and then says: Everything is copied. Every copy was read again and compared.">

- **Nothing changes by accident.** A drive can only be read until you allow writing.
- **Copies are checked.** "Copy everything" reads every copy again. If something cannot be read, a report says what is missing.
- **Damaged drives are not a dead end.** HFS Drive [shows everything that is left](DETAILS.md#damaged-drives) and tells you that something may be missing.
- **It is tested.** More than 500 automated tests run before a release. The [details](DETAILS.md#what-was-tested) say what was tested, and also what was not.

## Why I made this

I wanted to read a hard disk from a Mac on my Windows PC. The only open source program I found was [HFSExplorer](https://www.catacombae.org/hfsexplorer/). It is good for copying files out, but it needs Java and has its own window. I wanted to see the drive in the Explorer, like in MacDrive, which I really liked. So I started HFS Drive.

## Questions

<details>
<summary><b>Where are my files on the startup disk of a Mac?</b></summary>
<br>

In the volume with "Data" in its name.

</details>

<details>
<summary><b>Why can I not change anything on a drive?</b></summary>
<br>

Choose "Allow writing" first. If the drive has errors or was not ejected properly, it may still open for reading only. The window of HFS Drive says why. HFS Drive cannot repair drives, but First Aid on a Mac can try. Choose "Copy everything" before that.

</details>

<details>
<summary><b>Why do some old files look empty?</b></summary>
<br>

Old fonts and programs often keep their contents in a second part of the file, which Windows does not show. "Copy everything" [saves that part as well](DETAILS.md#files). Files that are only in iCloud cannot be opened, because they are not on the drive.

</details>

<details>
<summary><b>Do Mac apps run in Windows with this?</b></summary>
<br>

No. But you can start Windows programs that are on a Mac drive.

</details>

<details>
<summary><b>What about passwords and privacy?</b></summary>
<br>

The password of a drive is never stored. While an encrypted drive is open, everyone who uses the PC can see its files. When a Mac drive is connected, HFS Drive looks for a new version at github.com, at most once a day. You can switch this off in "About HFS Drive".

</details>

<details>
<summary><b>Can I get deleted files back?</b></summary>
<br>

No. Files that you delete on a Mac drive do not go to the recycle bin.

</details>

## Something does not work?

Choose "About HFS Drive" and then "Save a report about an error". This makes a text file on the desktop, without passwords and without the names of your files or drives. Add it to a [new issue](https://github.com/xXBenZeXx/hfs-drive/issues/new) with a few words about what happened.

## Licence

HFS Drive has the [MIT licence](LICENSE.txt). The licences of the libraries are in [THIRD-PARTY.txt](THIRD-PARTY.txt). It uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp

You use HFS Drive at your own risk. It comes without any warranty. As far as the law allows, the authors are not liable for lost or damaged files or any other damage. Keep a backup of everything that is important to you.

<sub>An open source alternative to MacDrive, and to HFS+ for Windows and APFS for Windows by Paragon Software. Not affiliated with OWC, Paragon Software or Apple. MacDrive is a product of OWC. HFS+ for Windows and APFS for Windows are products of Paragon Software. Mac and macOS are trademarks of Apple Inc.</sub>
