//! The same as `apfs_for_mac.rs` for HFS+. The empty volumes come from the Mac, in the folder HFS_IMAGES.
//! They go to HFS_FOR_MAC, and what the Mac has done to them comes back in HFS_FROM_MAC.
mod support;
use hfsplus::Error;
use hfsplus::any::FileSystem;
use hfsplus::device::FileDevice;
use std::path::Path;
use std::sync::Arc;
use support::work::*;
use support::*;

fn open(path: &Path) -> FileSystem {
    let fs = FileSystem::open_volume(Arc::new(FileDevice::open(path, true).unwrap()), true).unwrap();
    assert_eq!(fs.read_only(), None, "{:?}", fs.warning());
    fs
}

fn name(path: &Path) -> String {
    path.file_stem().unwrap().to_string_lossy().trim_end_matches(".after").into()
}

#[test]
fn hfs_images_for_a_mac() {
    let (Some(out), Some(images)) = (folder("HFS_FOR_MAC"), folder("HFS_IMAGES")) else { return };
    // One volume was not made on the Mac, but formatted by this program.
    if !images_in(&images).iter().any(|p| name(p) == "formatted") {
        let (count, contents) = formatted(200 << 20, hfsplus::create::Kind::HfsPlus);
        let mut data = vec![0; count as usize * blank::SIZE];
        contents.iter().for_each(|(no, b)| data[*no as usize * blank::SIZE..][..blank::SIZE].copy_from_slice(&b[..]));
        std::fs::write(images.join("formatted.dmg"), data).unwrap();
    }
    for path in images_in(&images) {
        let target = out.join(format!("{}.dmg", name(&path)));
        std::fs::copy(&path, &target).unwrap();
        let fs = open(&target);
        let round = (1..).find(|r| fs.lookup(&w(&format!("\\Windows {r}"))).is_err()).unwrap();
        let new = format!("\\Windows {round}");
        fs.mkdir(&new);
        if round > 1 {
            fs.mv("\\Mac was here", &format!("\\Mac {round}"));
        }
        if round == 1 {
            // HFS+ does not mind characters that nobody knows, except for these two. macOS cannot open such files.
            let (every, none, limits) = all_characters();
            let usable = |n: &String| !n.contains(['\u{FFFE}', '\u{FFFF}']);
            for name in [every, none, limits].concat().into_iter().filter(usable) {
                match fs.create(&w(&format!("{new}\\{name}")), false, &Default::default()) {
                    Ok((h, _)) => fs.close(h).unwrap(),
                    Err(Error::InvalidName | Error::NameTooLong | Error::Exists) => {}
                    Err(e) => panic!("{name}: {e}"),
                }
            }
        }
        let mut rng = Rng(seed(round));
        for (i, file) in files(&fs, "").iter().enumerate() {
            match rng.below(9) {
                0 => fs.rm(file),
                1 => _ = done_or_refused(fs.rename(&w(file), &w(&format!("{new}\\umbenannt {i}")), false)),
                2 | 3 => {
                    let (h, info) = fs.open(&w(file)).unwrap();
                    done_or_refused(match rng.below(3) {
                        0 => fs.set_size(&h, rng.below(info.size as usize * 3 / 2 + 1000) as u64).map(|_| ()),
                        1 => fs.write(&h, None, &rng.bytes(5000), false).map(|_| ()),
                        _ => fs.write(&h, Some(10), &rng.bytes(6000), false).map(|_| ()),
                    });
                    fs.close(h).unwrap();
                }
                _ => {}
            }
        }
        fs.unmount().unwrap();
        let fs = open(&target);
        let label = s(&fs.volume_info().unwrap().label);
        std::fs::write(target.with_extension("0.txt"), format!("{label}\n{}", sums(&fs))).unwrap();
    }
}

#[test]
fn hfs_images_from_a_mac() {
    let Some(folder) = folder("HFS_FROM_MAC") else { return };
    let mut wrong = Vec::new();
    let images = images_in(&folder);
    for path in &images {
        let fs = open(path);
        let label = s(&fs.volume_info().unwrap().label);
        let list = std::fs::read_to_string(folder.join(format!("{}.{label}.after.txt", name(path)))).unwrap();
        for (expected, file) in list.lines().map(|l| l.split_once("  .").unwrap()) {
            let found = sum(&fs, &file.replace('/', "\\"));
            if found.as_ref().ok() != Some(&expected.into()) {
                wrong.push(format!("{}{file}: {found:?}", name(path)));
            }
        }
    }
    assert!(wrong.is_empty() && !images.is_empty(), "{} files are wrong: {:#?}", wrong.len(), &wrong[..wrong.len().min(6)]);
    println!("{} images are right", images.len());
}
