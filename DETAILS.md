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
- Old HFS, the format of Macs from before 1998, can only be read. Names with characters from Western countries are shown correctly, others are not, for example Japanese ones. CDs in a CD drive do not appear, but images of them can be opened.
- If an APFS drive has several volumes, each one gets its own drive letter. Volumes that only macOS itself needs are not shown.
- "Allow writing" is remembered for the drive. Only administrators can choose it for built-in disks, and only they can change the name of a drive.
- An encrypted drive also opens with its recovery key. Startup disks from before APFS that were encrypted with FileVault work as well.
- In the Explorer, Mac drives and images have a symbol of their own. If you have chosen another symbol for a drive letter, HFS Drive does not change it.
- You can also eject a Mac drive or an image with a right-click on it in the Explorer. In Windows 11, "Eject" is under "Show more options".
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
- It was tested with macOS 15 and 26, with and without encryption. Apple's own checker found nothing wrong with the drives, macOS read all files correctly, and Windows and macOS could take turns. Older versions of macOS were not tested.

## Disk images and backups on a NAS

- These open: `.dmg` with every kind of compression that macOS uses, `.sparseimage`, `.sparsebundle`, `.backupbundle`, and plain images such as `.cdr`, `.iso`, `.img` or `.dsk`. If they are encrypted, HFS Drive asks for the password.
- Images of old floppy disks that were made with Apple's DiskCopy 4.2 open as well. They often end with `.image`, `.img` or `.dc42`. Most floppy disks with 400 KB have an even older format, MFS, which HFS Drive cannot read.
- These do not open: images that are split into several files (`.dmgpart`), the format ASIF of macOS 26, images that need a certificate instead of a password, and images that were encrypted before Mac OS X 10.5.
- You can also right-click the folder of a backup and choose "Open with HFS Drive". In Windows 11, this is under "Show more options".
- If another program already opens `.dmg` files, the setup does not change that. Right-click such a file and choose "Open with".
- The drive of an image belongs to you. Other users do not see it, and neither do programs that run as administrator. It is closed when you eject it or sign out of Windows.
- On a NAS, backups often belong to an account of their own. If Windows may not read one, sign in to the NAS with the account that the Mac uses for its backups.
- If the connection to the NAS is lost, the drive works again as soon as Windows finds the NAS.
- If a Mac writes to a backup while it is open, HFS Drive tells you. Eject the backup, wait until the Mac is done and open it again.

## Copying a whole drive

"Copy everything" is in the menu of every open drive. It puts all files into a new folder on the PC. It only reads from the Mac drive.

- HFS Drive reads every copy again from the disk and compares it with what came from the Mac drive. A copy only gets its name after that.
- If something cannot be read, HFS Drive notes it and goes on with the next file. At the end, a report next to the folder lists everything that is missing or not complete.
- Files that are hard to read come last. If a drive is failing, everything else is safe by then.
- If only a part of a file cannot be read, the rest is saved with "(incomplete)" in its name. The missing part is filled with zeros.
- If the drive loses its connection for a moment, HFS Drive waits up to a minute for it. If another drive gets the same letter meanwhile, its files do not end up in the copy.
- You can stop at any time. Until everything is done, the folder has "unfinished" in its name. Choose "Copy everything" and the same place again, and it goes on from there. This also works after the PC was switched off or the drive was unplugged. Of incomplete files, it only reads what is still missing.
- If you change a copy before everything is done, your version stays, and the file from the Mac drive gets a number.
- On a drive of Time Machine, you choose one of the backups. Each of them shows all files of that time, so a copy of all backups would need very much space. If there are other files next to the backups, you can also copy only those.
- Mac drives can have two names in a folder that only differ in upper and lower case, such as "a.txt" and "A.txt". On the PC, one of them gets a number.
- The copy is not encrypted, even if the Mac drive is.
- The second part that some old Mac files have, the resource fork, becomes a hidden file next to the copy. These parts come after all the files, so nothing about them can harm the files if a drive is failing. See [Files](#files).
- The index that macOS makes for its search is left out. What the section "Files" says applies to the copies as well.
- If the list of files on the drive itself is damaged, everything that is left of it is copied. The report names the folders in which something may be missing.

## Checking a drive

"Check drive" is in the menu of every open drive, also for images and backups on a NAS. It reads the whole list of files, compares its parts with each other and with the space that counts as used, and tells you whether something is wrong. It only reads, and it cannot repair anything.

- The more files a drive has, the longer it takes. You can stop it at any time and use the drive meanwhile. If something is written to it, the result is about the moment when the check began.
- If no errors were found, the list of files is in order, every file has all of its parts, and no two files are in the same place by mistake.
- What is inside of the files is not checked. Mac drives do not keep anything that would show whether it is still right.
- "Only small errors" means that all files are there, but some numbers are wrong, or space counts as used although nothing is there. First Aid in Disk Utility on a Mac can correct this.
- In rare cases, HFS Drive then also names files that are empty and may have lost their contents. Look at them before you repair the drive.
- If the drive is damaged, you can see the names of the files that are affected. Choose "Copy everything" first. HFS Drive writes nothing new to the drive until it was repaired.
- If a place cannot be read, the drive may be failing. If the next check finds nothing any more, HFS Drive can write to the drive again.
- If an APFS drive has several volumes, you check one of them at a time. Of the others, HFS Drive only looks at which space they need. If one of them is damaged, nothing new is written to the others either, because they share their space.
- Of older Time Machine backups on APFS, HFS Drive only checks whether their lists can still be read, and it does not count their files. On drives with old HFS, it does not look at the used space.
- If a Mac writes to a backup on a NAS during the check, there is no result. Wait until it is done.

**The hardware:** Hard disks and SSDs count what goes wrong inside of them. HFS Drive asks the drive for these numbers first and shows them with the result.

- If a drive says that it is going to fail soon, or that it cannot read some places any more, HFS Drive tells you before it checks the files. A check is one more strain for such a drive, so choose "Copy everything" first.
- As far as the drive knows them, you also see its temperature, how many hours it has been in use, how many bad places it has replaced, and how much of its life span is used.
- USB sticks and memory cards do not count anything, so HFS Drive does not ask them. Some cases for USB do not pass on the question either. This includes most cases for SSDs with NVMe.
- If HFS Drive cannot open a drive, "Check drive" can still ask it about its hardware.
- HFS Drive only asks for the numbers. It changes no settings of the drive and does not start a self-test.
- A drive can also fail without any warning. Good numbers do not replace a backup.

## Formatting a drive

"Format a drive for Mac" is at the end of the menu. It deletes everything on a USB drive or an SD card and sets it up again, with one empty volume or with several. If you do not see the symbol next to the clock, because no Mac drive is connected, open HFS Drive in the start menu.

- **Mac OS Extended (HFS+)** is the best choice for most people. Every Mac can use it, and HFS Drive can read and write it.
- **APFS** needs macOS 10.13 or later. Writing to it in Windows is still experimental.
- **Several parts:** With "Divide", the drive gets as many parts as you like, up to 23. Each of them needs a free drive letter in Windows, so it can also be fewer. Every part has its own name and format. Type a size for those that matter to you, and all others share what is left. For files that go back and forth, choose **exFAT** for one of them. Every PC with Windows and every Mac can use it without another program.
- After that, HFS Drive may write to the new volumes at once. For HFS+ and APFS, other PCs with Windows also need HFS Drive.
- You cannot change the size of a part later without formatting the whole drive again. If you eject one part, all of them are ejected, also when you eject the exFAT part in the Explorer.
- HFS Drive only offers drives that are connected with USB or FireWire, and memory cards. It never offers disks inside of the computer, or a drive that Windows itself is on.
- Look at the name, the size and the contents in the window before you go on. An administrator has to allow it, so Windows usually asks once more.
- If a program still uses something on the drive, nothing is deleted. The same goes if there is another card in the reader than the one you have seen.
- It only takes a moment, because the old files are not overwritten one by one. Until new files take their place, special programs could still find some of them. Do not give a drive with private files away like that.
- If you stop it or unplug the drive in the middle, the drive is empty and has to be formatted again.
- HFS Drive notices many sticks and cards that have less space than they say.
- The drive gets the same small hidden partition that a Mac makes on every larger drive. On HFS+ drives, 128 MB at the end stay free, also like on a Mac.
- HFS Drive cannot encrypt a new drive. A Mac can do that later.

## Damaged drives

Every drive has a list of all its files. If a part of it is damaged or cannot be read, HFS Drive goes through all the other parts and shows everything that is still in them.

- HFS Drive notices the damage when somebody opens a folder or file that it concerns, or when you choose "Check drive". A message tells you about it. From then on, the drive can only be read. Files that programs are just writing to can still be finished.
- Choose "Copy everything" first. The report lists what is missing. After that, First Aid in Disk Utility on a Mac can try to repair the drive. As soon as it has changed the drive, HFS Drive can write to it again.
- A folder that has lost its entry in the list still has its contents. Mostly it gets its name and its place back. If nobody knows them any more, it is in the folder "lost+found" on the top level, with a number instead of its name.
- Of some files, only the name is left. They appear in their folder, but they cannot be opened. In rare cases, a damaged file looks like an empty one, or like one without a resource fork, and nothing on the drive tells the difference.
- Of a large file, sometimes only a part is lost. "Copy everything" saves the rest with "(incomplete)" in its name. Other programs get an error when they reach the part that is lost.
- If the part of a drive with the newest changes cannot be read, HFS Drive shows the state before them and tells you. Files that were changed last may be missing or old then. This can happen with HFS+ if the drive was not ejected and its journal is damaged, and with APFS if its newest state is.
- The Explorer does not say that something is missing in a folder. Other programs get an error after the last file, so that a copy does not look complete by mistake.
- If the drive is failing, it can take some minutes to find everything that is left. Other folders can be used meanwhile, and you can eject the drive at any time.
- HFS Drive only uses what is still in the list. It does not search the rest of the drive for lost or deleted files.

## Files

- Characters that Windows does not allow in names appear as similar wide characters, such as ？ for ?. The names on the drive stay the same.
- Some old Mac files, such as fonts and clippings, keep their contents in a second part called the resource fork. It also holds most of the programs from the time before Mac OS X. Windows cannot show this part, so such files often appear with 0 bytes, and the Explorer does not copy it.
- "Copy everything" saves the resource fork in a hidden file next to the copy. For "Font", it is called "._Font". macOS uses the same names and the same format, AppleDouble, on drives that have no place for resource forks. The type of the original and the program it belongs to are in there as well. For files without a resource fork, they are not kept. Always keep both files together.
- If you bring both files to a Mac on a stick with exFAT or FAT32, it shows them as one, and copies them as one. If they already are two files on a Mac drive, `dot_clean -m` in the Terminal, followed by the folder, puts them together again.
- Many NAS do not accept names that begin with "._". There, the hidden file is called "Font (resource fork)". macOS only finds it under the name "._Font".
- Owners and permissions from the Mac have no effect.
- Links to folders appear as small text files with the target in them.
- Files that macOS has compressed can be read normally. The only exception is the LZBITMAP method.

## Command line

`hfsdrive.exe` is in `C:\Program Files\HFS Drive`.

```
hfsdrive list                shows all Mac drives
hfsdrive eject E:            ejects a drive
hfsdrive write E: on         allows writing (or: off)
hfsdrive check E:            looks for errors on a drive
hfsdrive unlock NAME         asks for the password of an encrypted drive
hfsdrive disks               shows all drives that can be formatted for a Mac
hfsdrive format 3 hfs NAME   deletes everything on drive 3 and formats it (or: apfs)
hfsdrive format 3 hfs NAME 60 exfat NAME
                             the same with two parts, the first one has 60 GB
hfsdrive mount IMAGE E:      opens a disk image or a backup on a NAS until it is ejected
hfsdrive report              shows the report about an error
```

## What was tested

HFS Drive has only run on one real PC so far, with Windows 11. The other Windows tests were in virtual machines.

**Windows**

- **Reading and writing, with 0.11.0:** On the real PC, 0.11.0 read all files on a USB stick with HFS+ and APFS exactly like 0.10.0, and 0.11.1 and a test build of 0.12.0 read them exactly like 0.11.0. 0.13.0 read another stick with APFS exactly like 0.12.0, and 153 new files on it were right. With 0.11.0, about 200 new files on each volume were still right after writing, changing and opening it again.
- **Copy everything, with 0.10.0:** A USB stick with HFS+ and APFS was copied on the real PC, 3,654 and 7,378 files. Every copy was the same as the original. This also worked when it was stopped and continued, and when the stick was pulled out in the middle of a large file and plugged in again.
- **Swapped drives, with a test build shortly before 0.11.1:** Two copies of 427 files from a USB stick were paused, and another stick with the same file names got its letter. HFS Drive waited for the right one and then went on, and every file was right. With the finished 0.11.1, the letter led to other files twice during a copy of 3,654 files, and none of them was taken.
- **Formatting, with a test build of 0.12.0:** A USB stick with 128 GB was formatted on the real PC, first with HFS+ and then with APFS. Both times, 150 new files were still right after the drive was closed and opened again, and "Check drive" found no errors.
- **Divided drives, with a test build of 0.14.0:** A virtual PC with Windows divided five virtual disks, from 2 GB to 4 TB, into two to four parts. `chkdsk` found nothing wrong with the parts that have exFAT, neither while they were empty nor after files were written. When the disks were connected again, all files on all parts were right. While a program was using a file on the part for Windows, HFS Drive deleted nothing. Another virtual disk got 22 parts, as many as there were free drive letters. `chkdsk` and "Check drive" found nothing wrong with any of them, and all 880 files were right.
- **A divided USB stick, with a test build of 0.14.0:** A stick with 128 GB was divided on the real PC, into HFS+ and exFAT. All 462 test files were right, also after it was unplugged and plugged in again several times, and "Check drive" found no errors.
- **A USB stick with 8 parts, with a test build of 0.14.0:** The same stick got 8 parts with all three formats. All 728 test files were right, also after it was plugged in again several times. The Explorer ejected it while small files were being written to all parts for the Mac, once from a part for the Mac and once from one with exFAT. Every file that was finished before was there and right.
- **Ejecting a divided stick, with a test build of 0.14.0:** The Explorer ejected each of the two parts once while small files were being written to the part for the Mac. Both times, the whole stick was ejected, and every file that was finished before was there and right. While a file on the part for the Mac was open, Windows said that the drive was in use.
- **State of the hardware, with a test build of 0.14.0:** Only with the SSD inside of the real PC, and with made-up numbers.
- **Messages, with 0.10.0:** Clicks on them worked in Windows 10 and Windows 11, also later in the notification center.
- **Windows 11 (26H2), freshly installed, in a virtual machine, with 0.9.0:** Installing, reading and writing on HFS+ and APFS, ejecting and a restart worked without a problem. An encrypted drive was not opened there. With Smart App Control on, Windows blocked installing, updating and uninstalling. HFS Drive kept running if it was already installed.
- **Windows 11 (25H2) on ARM, with a test build of 0.13.0:** This was a virtual machine of GitHub with an ARM processor, and the Mac drive was a virtual disk. All 829 files that a Mac had written to HFS+ and APFS were read correctly. After writing, 638 new files were still right when the disk was connected again, and Apple's own checker found nothing wrong with the HFS+ volume. "Copy everything", "Check drive", disk images, an update and uninstalling worked as well. All automatic tests passed there. An encrypted drive was only opened in those.
- **Windows 10 (22H2) in a virtual machine, with 0.9.0:** HFS+, APFS and encrypted APFS could be read and changed, and everything was still right after a restart.
- **Power cuts, with 0.9.0:** The virtual machine with Windows 10 was switched off five times in the middle of writing to HFS+ and APFS. At most the last 3.5 seconds were lost, and no drive was damaged.
- **Update from 0.8.0 to 0.9.0 in Windows 10:** All settings stayed the same.
- **Hibernation and unplugging in the middle of a copy, with 0.8.0:** This was done with a USB stick on the real PC. Only the files that were being copied at that moment were cut off.

**Macs**

- **A USB stick and a MacBook with macOS 26:** HFS Drive read every file from the Mac correctly on HFS+, APFS and encrypted APFS. After writing with 0.7.0 (HFS+), 0.8.0 (APFS) and 0.9.0 (encrypted APFS), the Mac found nothing wrong with the drives.
- **A USB stick formatted in Windows, with 0.12.0:** The MacBook opened it, first with HFS+ and then with APFS. All 75 test files from Windows were right. First Aid found nothing wrong, neither before nor after the Mac had written to the stick. Back in Windows, all 248 files were right, and "Check drive" found no errors.
- **A divided USB stick, with a test build of 0.14.0:** The MacBook opened the part with HFS+ and the one with exFAT by itself, and all 462 test files from Windows were right. The Mac wrote to both parts and copied files from one to the other. First Aid found nothing wrong before and after that. Back in Windows, all 946 files were right, and "Check drive" found no errors.
- **Virtual Macs with macOS 15 and 26, with 0.9.0:** Apple's own checker found nothing wrong after writing to APFS, with and without encryption. macOS read all files correctly, and Windows and macOS could take turns. This includes drives that a Mac has encrypted later or decrypted again.
- **Sticks formatted in Windows, with a test build of 0.12.0:** A virtual Mac with macOS 26 got images of eight whole sticks, from 200 MB to 4 TB, with HFS+ and APFS and files on them. It opened them by itself, read every file correctly and wrote to them. Apple's own checkers found nothing wrong before and after that, only First Aid does not look at whole disks as small as 200 MB. HFS Drive read everything back correctly, also from a stick that the Mac had encrypted.
- **Divided drives, with a test build of 0.14.0:** A virtual Mac with macOS 26 opened five divided disks by itself, up to 4 TB. Three of them had files from Windows, and all 1,600 were right. The Mac could write to every part, and Apple's own checkers found nothing wrong before and after that. Back in Windows, HFS Drive read everything on the parts with HFS+ and APFS correctly. The same worked with the disk that has 22 parts.
- **Disk images that were made on Macs, with 0.7.0:** They were read correctly.
- **Old HFS, with 0.10.0:** Only with disk images. 765 files on disks from a Mac, an Apple IIGS and Linux were the same as what another program reads from them.
- **DiskCopy 4.2, with a test build of 0.13.0:** On the image of an Apple installer disk from 1991, all 31 files and their resource forks were the same as what hfsutils reads from it. HFS Drive also calculated the same checksum as Apple's program.
- **Resource forks, with a test build of 0.12.0:** On 17 disk images, most of them made by Macs, 7-Zip and hfsutils found the same resource forks. In thousands of images that were broken on purpose, missing ones were noted, except in the rare case described in [Damaged drives](#damaged-drives). Copying to a Samba server worked, also if it does not accept names that begin with "._". On virtual Macs with macOS 15 and 26, copies from exFAT and FAT32 kept everything, in the Finder and in the Terminal, and `dot_clean` worked as well. On the MacBook, four old files from a copy were complete again after `dot_clean`.
- **Damaged drives, with 0.11.0:** Only with thousands of disk images that were broken on purpose. Files either had the right contents or led to an error. On a badly damaged HFS+ drive, files that were deleted earlier can appear again. 21 intact volumes, most of them made by Macs, were never called damaged.
- **Check drive, with a test build of 0.12.0:** Mostly with disk images. On two USB sticks, it found no errors, and First Aid on the MacBook found none on one of them either. About 250 volumes, nearly all of them made or changed by Macs, were never called damaged by mistake. More than 40,000 volumes were changed at random, and whenever files were missing or different after that, HFS Drive noticed it. There is one exception: if only the size of a file is lost, it looks like an empty file. Of 1,800 broken HFS+ volumes, HFS Drive called 232 healthy, and Apple's own checker agreed. For APFS, the checker `apfsck` was used. It also notices wrong values in some internal fields that do not change any file.
- **Formatted disk images, with a test build of 0.12.0:** They had 64 MB to 36 TB. Up to 8 TB, Apple's own checker (HFS+), `apfsck` (APFS) and `sgdisk` (partition table) found nothing wrong, neither before nor after files were written. This includes disks with old contents and disks that were pulled out in the middle.

**Not tested yet**

- a second real PC, and a real PC with Windows 10
- a real PC with ARM, a real USB drive on it, and Windows 10 on ARM
- Windows 10 before version 22H2
- macOS 14 and older
- Time Machine backups made by a real Mac
- older Mac drives encrypted with FileVault
- a real disk from before 1998
- a drive that is really damaged or failing
- the state of the hardware of a real hard disk, inside of the PC or in a case for USB
- formatting a real SD card
- "Copy everything" to a drive with FAT32 or exFAT, or to a real NAS

## Building

Needed: Rust with the target `x86_64-pc-windows-gnu`, and Inno Setup 6.

```
powershell -File installer\build.ps1
```

This setup is only for Intel and AMD. The programs for ARM are built by the workflow "Windows on ARM" on a computer of GitHub, which also runs all tests there. Unpack them into a folder, and both kinds go into one setup:

```
powershell -File installer\build.ps1 -Arm FOLDER
```

`installer\winget.ps1` then makes the files for the Windows Package Manager in `installer\output\winget` and checks them. They can be submitted to https://github.com/microsoft/winget-pkgs as soon as the setup is on the releases page and everybody can download it.

`core` contains the file systems and does not depend on Windows. `app` contains the service, the symbol next to the clock and the command line.

`cargo test` runs all tests. The tests in `app` need WinFsp. If `fsck.hfsplus` (package `hfsprogs`) and `apfsck` (package `apfsprogs`) are installed in WSL, they examine the volumes after the tests have changed them. The first one is Apple's own checker for HFS+. Set `HFS_REQUIRE_FSCK=1` to make sure that this happens.

The workflow "Mac" lets macOS itself judge. It runs `mac/run.sh` on the virtual Macs of GitHub: HFS Drive writes, macOS checks everything and changes some of it, and then HFS Drive goes on.
