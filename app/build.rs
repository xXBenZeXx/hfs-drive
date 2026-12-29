//! Puts icon, version details and manifest into the programs. There is no resource compiler
//! in Rust's GNU toolchain, so this writes the object file with the resources itself.

use std::path::Path;

const ICON: &str = "assets/hfsdrive.ico";
/// What Mac drives look like in the Explorer.
const DRIVE_ICON: &str = "assets/drive.ico";
/// Name, description and symbols of each program. The first symbol is its own.
const PROGRAMS: [(&str, &str, &[&str]); 2] =
    [("hfsdrive", "HFS Drive command line", &[ICON]), ("hfsdrive-tray", "HFS Drive", &[ICON, DRIVE_ICON])];

/// Modern controls, sharp text on every monitor, no administrator rights.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly><assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/></dependentAssembly></dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security></trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
    <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
    <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
  </windowsSettings></application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1"><application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application></compatibility>
</assembly>"#;

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;
const RT_MANIFEST: u32 = 24;

struct Resource {
    kind: u32,
    id: u32,
    data: Vec<u8>,
}

fn put16(b: &mut Vec<u8>, v: usize) {
    b.extend_from_slice(&(v as u16).to_le_bytes());
}
fn put32(b: &mut Vec<u8>, v: usize) {
    b.extend_from_slice(&(v as u32).to_le_bytes());
}

/// An .ico file has a list with the place of each picture. In a program the list has their
/// numbers instead. The symbols are numbered from 1.
fn icons(all: &[&str]) -> Vec<Resource> {
    let mut out: Vec<Resource> = Vec::new();
    for (no, file) in (1..).zip(all) {
        let ico = std::fs::read(file).expect("the icon");
        let le = |o: usize, n: usize| ico[o..o + n].iter().rev().fold(0usize, |v, &b| v << 8 | usize::from(b));
        let mut group = ico[..6].to_vec();
        for e in (0..le(4, 2)).map(|i| 6 + i * 16) {
            let (size, at, id) = (le(e + 8, 4), le(e + 12, 4), out.len() + 1);
            group.extend_from_slice(&ico[e..e + 12]);
            put16(&mut group, id);
            out.push(Resource { kind: RT_ICON, id: id as u32, data: ico[at..at + size].to_vec() });
        }
        out.push(Resource { kind: RT_GROUP_ICON, id: no, data: group });
    }
    out
}

/// One element of the version details: length, length of the value, type, name, value, children.
fn block(name: &str, value: &[u8], value_len: usize, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let pad = |b: &mut Vec<u8>| b.resize(b.len().next_multiple_of(4), 0);
    let mut b = Vec::new();
    put16(&mut b, 0);
    put16(&mut b, value_len);
    put16(&mut b, usize::from(text));
    name.encode_utf16().chain([0]).for_each(|c| put16(&mut b, c.into()));
    pad(&mut b);
    b.extend_from_slice(value);
    for c in children {
        pad(&mut b);
        b.extend_from_slice(c);
    }
    let len = (b.len() as u16).to_le_bytes();
    b[..2].copy_from_slice(&len);
    b
}

fn version(program: &str, description: &str) -> Vec<u8> {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let n: Vec<usize> = version.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    let mut fixed = Vec::new();
    for v in [0xFEEF_04BD, 0x10000, n[0] << 16 | n[1], n[2] << 16, n[0] << 16 | n[1], n[2] << 16, 0x3F, 0, 0x40004, 1, 0, 0, 0] {
        put32(&mut fixed, v);
    }
    let file = format!("{program}.exe");
    let strings = [
        ("CompanyName", "HFS Drive"),
        ("FileDescription", description),
        ("FileVersion", &version),
        ("InternalName", program),
        ("LegalCopyright", "MIT License"),
        ("OriginalFilename", &file),
        ("ProductName", "HFS Drive"),
        ("ProductVersion", &version),
    ];
    let strings = strings.map(|(k, v)| {
        let value: Vec<u8> = v.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        block(k, &value, value.len() / 2, true, &[])
    });
    let table = block("040904B0", &[], 0, true, &strings);
    let strings = block("StringFileInfo", &[], 0, true, &[table]);
    let language = block("Translation", &[0x09, 0x04, 0xB0, 0x04], 4, false, &[]);
    let languages = block("VarFileInfo", &[], 0, true, &[language]);
    block("VS_VERSION_INFO", &fixed, fixed.len(), false, &[strings, languages])
}

/// An object file whose only section is the resource directory: type, number, language, data.
fn object(mut resources: Vec<Resource>) -> Vec<u8> {
    const ANY_LANGUAGE: usize = 0x409;
    resources.sort_by_key(|r| (r.kind, r.id));
    let mut kinds: Vec<u32> = resources.iter().map(|r| r.kind).collect();
    kinds.dedup();
    let directory = |b: &mut Vec<u8>, entries: &[(usize, usize)], deeper: bool| {
        [0, 0, 0].iter().for_each(|&v| put32(b, v));
        put16(b, 0);
        put16(b, entries.len());
        for &(id, at) in entries {
            put32(b, id);
            put32(b, if deeper { at | 1 << 31 } else { at });
        }
    };
    let size = |entries: usize| 16 + entries * 8;
    let of_kind = |k: u32| resources.iter().filter(move |r| r.kind == k).count();
    let ids_at = size(kinds.len());
    let languages_at = ids_at + kinds.iter().map(|&k| size(of_kind(k))).sum::<usize>();
    let entries_at = languages_at + resources.len() * size(1);
    let mut data_at = entries_at + resources.len() * 16;

    let mut b = Vec::new();
    let mut at = ids_at;
    let first: Vec<(usize, usize)> = kinds
        .iter()
        .map(|&k| {
            at += size(of_kind(k));
            (k as usize, at - size(of_kind(k)))
        })
        .collect();
    directory(&mut b, &first, true);
    for &k in &kinds {
        let list: Vec<(usize, usize)> = (0..resources.len())
            .filter(|&i| resources[i].kind == k)
            .map(|i| (resources[i].id as usize, languages_at + i * size(1)))
            .collect();
        directory(&mut b, &list, true);
    }
    for i in 0..resources.len() {
        directory(&mut b, &[(ANY_LANGUAGE, entries_at + i * 16)], false);
    }
    let mut relocations = Vec::new();
    for r in &resources {
        data_at = data_at.next_multiple_of(8);
        relocations.push(b.len());
        [data_at, r.data.len(), 0, 0].iter().for_each(|&v| put32(&mut b, v));
        data_at += r.data.len();
    }
    for r in &resources {
        b.resize(b.len().next_multiple_of(8), 0);
        b.extend_from_slice(&r.data);
    }
    b.resize(b.len().next_multiple_of(8), 0);

    // The type of the processor, and what it calls an address relative to the start of the program.
    let (machine, relative) = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => (0xAA64, 2),
        _ => (0x8664, 3),
    };
    const HEADERS: usize = 20 + 40;
    let mut o = Vec::new();
    put16(&mut o, machine);
    put16(&mut o, 1);
    put32(&mut o, 0);
    put32(&mut o, HEADERS + b.len() + relocations.len() * 10);
    put32(&mut o, 1);
    put32(&mut o, 0);
    o.extend_from_slice(b".rsrc\0\0\0");
    for v in [0, 0, b.len(), HEADERS, HEADERS + b.len(), 0, relocations.len(), 0x4030_0040] {
        put32(&mut o, v);
    }
    o.extend_from_slice(&b);
    for at in relocations {
        put32(&mut o, at);
        put32(&mut o, 0);
        put16(&mut o, relative);
    }
    o.extend_from_slice(b".rsrc\0\0\0\0\0\0\0\x01\0\0\0\x03\0");
    put32(&mut o, 4);
    o
}

fn main() {
    for file in [ICON, DRIVE_ICON, "build.rs"] {
        println!("cargo::rerun-if-changed={file}");
    }
    for (program, description, symbols) in PROGRAMS {
        let mut resources = icons(symbols);
        resources.push(Resource { kind: RT_VERSION, id: 1, data: version(program, description) });
        resources.push(Resource { kind: RT_MANIFEST, id: 1, data: MANIFEST.into() });
        let file = Path::new(&std::env::var_os("OUT_DIR").unwrap()).join(format!("{program}.res.o"));
        std::fs::write(&file, object(resources)).unwrap();
        println!("cargo::rustc-link-arg-bin={program}={}", file.display());
    }
    // Without the manifest, Windows loads an old library that has no TaskDialogIndirect.
    let tests = Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("tests.res.o");
    std::fs::write(&tests, object(vec![Resource { kind: RT_MANIFEST, id: 1, data: MANIFEST.into() }])).unwrap();
    println!("cargo::rustc-link-arg-tests={}", tests.display());
}
