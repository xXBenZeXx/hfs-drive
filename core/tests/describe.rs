//! Facts about disks, for a report about an error. Such a report goes to somebody else.
mod support;

use hfsplus::any::Container;
use hfsplus::describe::{self, Known};
use hfsplus::device::BlockDevice;
use hfsplus::partition::scan;
use std::sync::Arc;
use support::corestorage::{FAMILY, FAMILY_ID, Plan, VOLUME_ID, boot};
use support::crypt::Encryption;
use support::*;

const PASSWORD: &str = "Minka2014";
const HINT: &str = "Name der Katze";

/// Everything the report says about a disk. With `unlocked`, encrypted volumes are open.
fn facts(disk: &[u8], unlocked: bool) -> String {
    let dev: Arc<dyn BlockDevice> = MemDevice::new(disk.to_vec());
    let mut out = Vec::new();
    for p in scan(&*dev).unwrap() {
        let key = |n: Option<usize>| Container::open(dev.clone(), &p).ok()?.unlock(n?, PASSWORD).ok();
        out.push(describe::entry(&p));
        out.extend(describe::volumes(&dev, &p, &|n| Known { is_open: false, key: if unlocked { key(n) } else { None } }));
    }
    assert!(out.iter().all(|l| !l.is_empty() && !l.contains('\n')));
    out.join("\n")
}

/// `ids` are numbers of volumes and partitions. They can be written in different ways.
#[track_caller]
fn check_private(facts: &str, words: &[&str], ids: &[&[u8]]) {
    let facts = facts.to_lowercase();
    let hex: Vec<String> = ids.iter().map(|id| id.iter().map(|b| format!("{b:02x}")).collect()).collect();
    let digits: String = facts.chars().filter(|c| *c != '-').collect();
    for word in words.iter().copied().chain([PASSWORD, HINT]) {
        assert!(!facts.contains(&word.to_lowercase()), "{word}: {facts}");
    }
    for id in &hex {
        assert!(!digits.contains(&id[..8]) && !digits.contains(&id[id.len() - 8..]), "{id}: {facts}");
    }
}

#[track_caller]
fn check_facts(facts: &str, expected: &[&str]) {
    for e in expected {
        assert!(facts.contains(e), "{e} is missing: {facts}");
    }
}

fn encryption() -> Option<Encryption> {
    let mut e = Encryption::with(&[PASSWORD]);
    e.hint = HINT.into();
    Some(e)
}

/// An HFS+ volume with names that are nobody's business.
fn private_volume() -> (Vec<u8>, Vec<u8>) {
    let (dev, fs) = mount(image("journaled"), true);
    fs.set_label(&w("Familie Muster")).unwrap();
    fs.mkdir("\\Steuer 2025");
    fs.put("\\Steuer 2025\\Bescheid.pdf", b"streng geheim");
    fs.unmount().unwrap();
    let id = fs.mac_id().to_be_bytes().to_vec();
    (dev.snapshot(), id)
}

const NAMES: [&str; 4] = ["Muster", "Steuer", "Bescheid", "streng"];

#[test]
fn hfs_volumes() {
    let (volume, id) = private_volume();
    let disk = gpt(512, &[(EFI, &[0; 65536]), (HFS, &volume)]);
    let text = facts(&disk, false);
    // The number of each partition is behind its type.
    check_private(&text, &NAMES, &[&id, &disk[1024 + 16..1024 + 32], &disk[1152 + 16..1152 + 32]]);
    check_facts(&text, &[
        "partition 1: Gpt C12A7328-F81F-11D2-BA4B-00A0C93EC93B, Other",
        "partition 2: Gpt 48465300-0000-11AA-AA11-00306543ECAC, HfsPlus, 67108864 bytes",
        "header: signature 482B, version 4", "last used by HFSJ, 16384 blocks of 4096", "1 folders\ncopy: signature 482B", "\nopens\n",
        "journal: fine, empty",
    ]);
    // In use, only the headers are looked at.
    let dev: Arc<dyn BlockDevice> = MemDevice::new(disk.clone());
    let lines = describe::volumes(&dev, &scan(&*dev).unwrap()[1], &|_| Known { is_open: true, key: None });
    assert_eq!(lines.len(), 2);

    let mut broken = disk;
    let start = scan(&*dev).unwrap()[1].offset as usize;
    broken[start + 8192..start + (8 << 20)].fill(0xA5);
    check_facts(&facts(&broken, false), &["does not open: the volume is damaged: "]);
    check_facts(&facts(&mbr(&[(0xAF, &volume)]), false), &["partition 1: Mbr AF, HfsPlus"]);
    check_facts(&facts(&apm(&[("Apple_HFS", &volume)]), false), &["partition 2: Apm Apple_HFS, HfsPlus"]);
    check_facts(&facts(&volume, false), &["partition 0: None, HfsPlus"]);
}

#[test]
fn encrypted_hfs_volumes() {
    let (volume, id) = private_volume();
    let plan = Plan { name: "Familie Muster", with_base: true, ..Plan::new(&volume, encryption()) };
    let disk = gpt(512, &[(CORE_STORAGE, &plan.build().bytes())]);
    let ids: [&[u8]; 3] = [&id, &VOLUME_ID, &FAMILY_ID];
    let locked = facts(&disk, false);
    check_private(&locked, &NAMES, &ids);
    check_facts(&locked, &["header: is the copy: false, blocks of 4096, units of 512", "encrypted, for 1 users", "needs a password", "volume 0: base 0x"]);
    assert!(!locked.contains("482B"));
    let open = facts(&disk, true);
    check_private(&open, &NAMES, &ids);
    check_facts(&open, &["writing is refused: None", "volume 0: header: signature 482B", "volume 0: journal: fine, empty"]);

    // A startup disk with its keys in a file, and the same without it.
    let mut start = Plan { keys_in_file: true, ..plan }.build();
    start.log.wipe(FAMILY);
    let boot = boot(&start.key_file.clone().unwrap(), "R");
    let text = facts(&gpt(512, &[(CORE_STORAGE, &start.bytes()), (APPLE_BOOT, &boot)]), true);
    check_private(&text, &NAMES, &ids);
    check_facts(&text, &["opens, 1 helper partitions", "encrypted, for 1 users", "volume 0: header: signature 482B", ", Boot, "]);
    let text = facts(&gpt(512, &[(CORE_STORAGE, &start.bytes())]), true);
    check_facts(&text, &["the drive does not contain its keys"]);
    check_facts(&facts(&gpt(512, &[(CORE_STORAGE, &[0; 65536])]), true), &["does not open: the volume is damaged: CoreStorage: "]);
}

#[test]
fn apfs_volumes() {
    let mut secret = apfs::Volume::new("Familie Muster");
    secret.encryption = encryption();
    secret.folder("/Steuer 2025");
    secret.file("/Steuer 2025/Bescheid.pdf", b"streng geheim");
    let mut open = apfs::Volume::new("Muster & Sohn");
    open.role = apfs::DATA;
    let mut c = apfs::Container::with(3000, vec![secret, open]);
    c.snapshot(1, "vor dem Bescheid", 5);
    let disk = gpt(512, &[(APFS, &c.disk)]);
    let ids: [&[u8]; 3] = [&apfs::volume_id(0), &apfs::volume_id(1), &[0xC0; 16]];
    for unlocked in [false, true] {
        let text = facts(&disk, unlocked);
        check_private(&text, &NAMES, &ids);
        let first = if unlocked { "0 snapshots, opens" } else { "0 snapshots, needs a password" };
        check_facts(&text, &["start: signature NXSB, 3000 blocks of 4096", "volume 0: role 0x0", "volume 0: keys [", "volume 1: role 0x40", "1 snapshots, opens", first]);
    }
    check_private(&facts(&gpt(512, &[(APFS, &apfs::time_machine(encryption()).disk)]), true), &["Brief", "Macintosh"], &ids);
    let mut broken = vec![0u8; 65536];
    broken[32..36].copy_from_slice(b"NXSB");
    check_facts(&facts(&gpt(512, &[(APFS, &broken)]), false), &["does not open: the volume is damaged: "]);
}
