# More details

The basics are in the [README](README.md).

## If something goes wrong

The page "About HFS Drive" can save a report about an error. It is a text file with the version of Windows, the model, size and layout of the connected disks and opened images, and the end of the log. You can read it before you pass it on. Connect the drive that causes trouble first.

The whole log is in `C:\Program Files\HFS Drive\log.txt`. The same page has a link to it.

You can also open HFS Drive in the start menu. The symbol next to the clock shows why a drive can only be read.

HFS Drive can be removed in the Windows settings under "Apps". WinFsp, which it builds on, stays because other programs may use it. It can be removed in the same place.

## New versions

- HFS Drive tells you once about each new version. A click on the message opens the download page. After that, the menu of the symbol has a command for it.
- It never downloads or installs anything by itself.
- To find out, it asks for the address of the newest version at github.com, some time after a Mac drive was connected or an image was opened, and at most once a day. GitHub sees your IP address and the name "HFS Drive". It learns nothing about you, your PC or your drives.
- The switch is in "About HFS Drive". Every user of the PC has their own.

## Drives

- HFS+ and APFS work with and without case-sensitive names, HFS+ also with and without journal.
- If an APFS drive has several volumes, each one gets its own drive letter. Volumes that only macOS itself needs are not shown.
- "Allow writing" is remembered for the drive. Only administrators can choose it for built-in disks, and only they can change the name of a drive.
- An encrypted drive also opens with its recovery key. Startup disks from before APFS that were encrypted with FileVault work as well.
- The password of an encrypted drive is needed again after the drive was ejected or unplugged.
- Before the PC goes to standby, everything is saved. When it wakes up, HFS Drive first checks whether the drive was used somewhere else, and only then goes on writing.
- If a Mac has not finished encrypting or decrypting a drive, only the Mac can open it until that is done.
- On APFS, every Time Machine backup is a folder with the date and time of the backup as its name. Other snapshots are not shown, for example the hourly ones that a Mac keeps on its own disk.

## Writing to APFS

This is new since version 0.8.0, for encrypted drives since version 0.9.0, and still experimental. A mistake could destroy everything on the drive. Only allow it if there is a copy of all files somewhere else.

- It is off until you choose "Allow writing (experimental)" for a drive.
- These APFS drives can only be read: the startup disk of a Mac, drives that Time Machine uses, drives with snapshots, and encrypted drives that have never had a file on them.
- On an encrypted drive, everything new is encrypted as well, including the names of files and folders. It uses the key the drive already has, so the password stays the same.
- If the drive is pulled out or the power fails while something is being written, the last few seconds are lost. Everything from before that is still there.
- New names can only have characters that the newest Mac that has used the drive knows. If the drive was only used with older Macs, HFS Drive refuses names with a new emoji, for example.
- It was tested with macOS 15 and 26, with and without encryption. Apple's own checker found nothing wrong with the drives, macOS read all files correctly, and Windows and macOS could take turns. Older versions of macOS were not tested, and encrypted drives were only tested as disk images so far.

## Disk images and backups on a NAS

- These open: `.dmg` with every kind of compression that macOS uses, `.sparseimage`, `.sparsebundle`, `.backupbundle`, and plain images such as `.cdr`. If they are encrypted, HFS Drive asks for the password.
- These do not open: images that are split into several files (`.dmgpart`), the format ASIF of macOS 26, images that need a certificate instead of a password, and images that were encrypted before Mac OS X 10.5.
- You can also right-click the folder of a backup and choose "Open with HFS Drive". In Windows 11, this is under "Show more options".
- If another program already opens `.dmg` files, the setup does not change that. Right-click such a file and choose "Open with".
- The drive of an image belongs to you. Other users do not see it, and neither do programs that run as administrator. It is closed when you eject it or sign out of Windows.
- On a NAS, backups often belong to an account of their own. If Windows may not read one, sign in to the NAS with the account that the Mac uses for its backups.
- If the connection to the NAS is lost, the drive works again as soon as Windows finds the NAS.
- If a Mac writes to a backup while it is open, HFS Drive tells you. Eject the backup, wait until the Mac is done and open it again.

## Files

- Characters that Windows does not allow in names appear as similar wide characters, such as ？ for ?. The names on the drive stay the same.
- Some old Mac files, such as fonts and clippings, keep their contents in a second part called the resource fork. This part is not copied.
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
hfsdrive mount IMAGE E:      opens a disk image or a backup on a NAS until it is ejected
hfsdrive report              shows the report about an error
```

## Building

Needed: Rust with the target `x86_64-pc-windows-gnu`, and Inno Setup 6.

```
powershell -File installer\build.ps1
```

`installer\winget.ps1` then makes the files for the Windows Package Manager in `installer\output\winget` and checks them. They can be submitted to https://github.com/microsoft/winget-pkgs as soon as the setup is on the releases page and everybody can download it.

`core` contains the file systems and does not depend on Windows. `app` contains the service, the symbol next to the clock and the command line.

`cargo test` runs all tests. The tests in `app` need WinFsp. If `fsck.hfsplus` (package `hfsprogs`) and `apfsck` (package `apfsprogs`) are installed in WSL, they examine the volumes after the tests have changed them. The first one is Apple's own checker for HFS+. Set `HFS_REQUIRE_FSCK=1` to make sure that this happens.

The workflow "Mac" lets macOS itself judge. It runs `mac/run.sh` on the virtual Macs of GitHub: HFS Drive writes, macOS checks everything and changes some of it, and then HFS Drive goes on.
