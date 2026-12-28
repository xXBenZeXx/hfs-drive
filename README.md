# HFS Drive

An open source alternative to MacDrive, and to HFS+ for Windows and APFS for Windows by Paragon Software. Plug a Mac drive into your Windows PC and it appears in the Explorer like any other drive. Mac disk images and Time Machine backups on a NAS open as well.

**[Download the setup](https://github.com/xXBenZeXx/hfs-drive/releases/latest)**

![A Mac drive in the Explorer, and the menu of HFS Drive with the commands Open, Copy everything, Check drive, Allow writing and Eject](docs/screenshot.png)

## What it can do

| Drive or image | Read | Write | Start Windows programs |
|---|---|---|---|
| Mac OS Extended (HFS+) | ✅ | ✅ | ✅ |
| Mac OS Extended, encrypted | ✅ | ✅ | ✅ |
| APFS | ✅ | ✅ [experimental](DETAILS.md#writing-to-apfs) | ✅ |
| APFS, encrypted | ✅ | ✅ [experimental](DETAILS.md#writing-to-apfs) | ✅ |
| Disk image (`.dmg`, `.sparseimage`), also encrypted | ✅ | ❌ | ✅ |
| Time Machine backup on a NAS, also encrypted | ✅ | ❌ | ✅ |
| Old HFS (Macs from before 1998) | ✅ | ❌ | ✅ |
| Fusion Drive, RAID | ❌ | ❌ | ❌ |

**Writing to APFS is experimental.** A mistake could destroy everything on the drive. Only allow it if there is a copy of all files somewhere else.

Time Machine backups and startup disks with APFS can be read, but not changed. Mac apps do not run on Windows. HFS Drive cannot repair drives.

## Install

You need a 64-bit PC with Windows 11 or Windows 10 (version 1809 or later).

Download `HFS-Drive-Setup` from the [releases page](https://github.com/xXBenZeXx/hfs-drive/releases/latest) and start it. There may be two warnings, because the setup has no digital signature and not many people have downloaded it yet:

- **Edge, after the download:** "isn't commonly downloaded". Point at the message, click the three dots and then "Keep". In the next window, click the small arrow next to "Delete" and then "Keep anyway".
- **Windows, when you start it:** "Windows protected your PC". Click "More info" and then "Run anyway".

> [!WARNING]
> If **Smart App Control** is on in Windows 11, Windows blocks the setup completely. You see a message about Smart App Control, or the setup stops with "Error 4551: An Application Control policy has blocked this file". Windows allows no exception for a single program, so HFS Drive can only be installed, updated or uninstalled while Smart App Control is off.
>
> The switch is in Windows Security under "App & browser control". Think twice before you turn it off: Smart App Control checks every program you start, not only HFS Drive. Some versions of Windows cannot turn it on again without being reinstalled.

## Use

All commands are in the menu of the HFS Drive symbol next to the clock. If you do not see it, click the small arrow there.

1. **Open:** Plug in the drive. It gets a drive letter after a few seconds. For an encrypted drive, choose "Enter password" first.
2. **Copy everything:** Choose "Copy everything" to save all files of a drive in a folder on the PC. HFS Drive checks every copy and lists what it could not read.
3. **Check drive:** Choose "Check drive" to find out whether the list of files is damaged. This changes nothing on the drive.
4. **Change files:** Choose "Allow writing". Until then, nothing on the drive can be changed. Have a backup of important files first.
5. **Unplug:** Always choose "Eject" first.
6. **Format for Mac:** Choose "Format a drive for Mac" to set up a USB drive or an SD card for a Mac. This deletes everything on it. More in the [details](DETAILS.md#formatting-a-drive).

**Disk images:** Double-click a `.dmg` file. If Windows asks which program to use, choose HFS Drive.

**Backups on a NAS:** Open HFS Drive in the start menu, choose "Open a disk image or a backup" and pick the folder of the backup. Its name ends in `.sparsebundle` or `.backupbundle`. Do not open it while the Mac is backing up.

## Good to know

- Deleted files do not go to the recycle bin.
- Old fonts and programs often look empty in Windows, because their contents are in a second part of the file. "Copy everything" saves that part as well. More in the [details](DETAILS.md#files).
- If a drive has errors or was not ejected properly, it may open for reading only.
- If the list of files on a drive is damaged, HFS Drive shows everything that is left and tells you that something may be missing. Choose "Copy everything" before you repair the drive on a Mac. More in the [details](DETAILS.md#damaged-drives).
- While an encrypted drive is open, everyone who uses the PC can see its files. The password is never stored.
- Files that are only in iCloud cannot be opened, because they are not on the drive.
- When a Mac drive is connected, HFS Drive looks for a new version at github.com, at most once a day. You can switch this off in "About HFS Drive".
- On a Mac's startup disk, your files are in the volume with "Data" in its name.

Anything else is in the [details](DETAILS.md).

## If something does not work

Click the symbol, choose "About HFS Drive" and then "Save a report about an error". This makes a text file on the desktop that helps to find the cause. It contains no passwords and no names of your files or drives. Add it to a new [issue](https://github.com/xXBenZeXx/hfs-drive/issues/new) with a few words about what happened.

## No liability

You use HFS Drive at your own risk. It comes without any warranty. As far as the law allows, the authors are not liable for lost or damaged files or any other damage. Keep a backup of everything that is important to you.

## Licence

MIT, see [LICENSE.txt](LICENSE.txt). Licences of the libraries are in [THIRD-PARTY.txt](THIRD-PARTY.txt).

HFS Drive uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp

Not affiliated with OWC, Paragon Software or Apple. MacDrive is a product of OWC. HFS+ for Windows and APFS for Windows are products of Paragon Software. Mac and macOS are trademarks of Apple Inc.
