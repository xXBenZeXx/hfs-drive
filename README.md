# HFS Drive

An open source alternative to MacDrive for opening Mac drives on Windows. It reads and writes HFS+ and reads APFS, including encrypted APFS drives. It cannot write to APFS, open encrypted HFS+ drives, or format and repair drives.

The drives appear in the Explorer with their own drive letter, like any other drive.

Not affiliated with OWC or Apple. MacDrive is a product of OWC. Mac and macOS are trademarks of Apple Inc.

## Installing

Start `HFS-Drive-Setup`. It needs a 64-bit PC with Windows 10 (version 1809) or Windows 11. The setup also installs WinFsp, which HFS Drive builds on.

The setup has no digital signature. Windows may show "Windows protected your PC". Click "More info" and then "Run anyway".

## Using

1. Connect the drive. After a few seconds it has a drive letter, and files can be copied from it. If the drive is encrypted, click the HFS Drive symbol next to the clock first and choose "Enter password".
2. At first, nothing on the drive can be changed. To change that, click the symbol and choose "Allow writing". This is remembered for the drive. APFS drives do not have this choice.
3. Eject the drive before you unplug it. Click the symbol and choose "Eject".

If the symbol is not visible, click the small arrow next to the clock, or open HFS Drive in the start menu.

## What it opens

Mac OS Extended (HFS+) for reading and writing, with and without journal, with and without case-sensitive names.

APFS for reading, with and without case-sensitive names, with and without encryption. If an APFS drive has several volumes, each one gets its own drive letter. Volumes that only macOS itself needs are not shown.

It does not open encrypted HFS+ drives, Fusion Drives, RAID sets, or the old HFS format from before Mac OS Extended. HFS Drive says so when you connect such a drive.

## Good to know

- Deleted files do not go to the recycle bin.
- Only administrators can allow writing on built-in disks and change the name of a drive.
- If a drive has errors or was not ejected properly, HFS Drive may open it for reading only. The symbol next to the clock shows the reason.
- The password of an encrypted drive is not stored. It is needed again after the drive was ejected or unplugged. Until then, everyone who uses this PC can open the drive.
- Time Machine backups can be read, but not changed.
- An APFS disk that a Mac starts from has separate volumes for macOS and for your files. Your files are in the volume with "Data" in its name.
- Snapshots on APFS drives are not shown, only the current state.
- Files that are only in iCloud appear in the folders, but cannot be opened. Their contents are not on the drive.
- Characters that Windows does not allow in names appear as similar wide characters, such as ？ for ?. The names on the drive stay the same.
- Windows only sees the normal contents of a file. Some old Mac files, such as fonts and clippings, keep their contents in a second part called the resource fork. This part is not copied.
- Owners and permissions from the Mac have no effect.
- Links to folders appear as small text files with the target in them.
- Files that macOS has compressed can be read normally. The only exception is the LZBITMAP method.

## Command line

`hfsdrive.exe` is in `C:\Program Files\HFS Drive`.

```
hfsdrive list                shows all Mac drives
hfsdrive eject E:            ejects a drive
hfsdrive write E: on         allows writing (or: off)
hfsdrive unlock NAME         asks for the password of an encrypted drive
hfsdrive mount IMAGE E:      opens a disk image for reading until it is ejected
```

## If something goes wrong

The log file is `C:\Program Files\HFS Drive\log.txt`. The page "About HFS Drive" has a link to it.

HFS Drive can be removed in the Windows settings under "Apps". WinFsp stays, because other programs may use it. It can be removed in the same place.

## Building

Needed: Rust with the target `x86_64-pc-windows-gnu`, and Inno Setup 6.

```
powershell -File installer\build.ps1
```

`core` contains the file systems and does not depend on Windows. `app` contains the service, the symbol next to the clock and the command line.

`cargo test` runs all tests. The tests in `app` need WinFsp. If `fsck.hfsplus` is installed in WSL (package `hfsprogs`), Apple's own checker examines the volumes after the tests have changed them. Set `HFS_REQUIRE_FSCK=1` to make sure that this happens.

## Licence

HFS Drive is available under the MIT licence, see `LICENSE.txt`. The licences of the libraries are in `THIRD-PARTY.txt`.

HFS Drive uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp
