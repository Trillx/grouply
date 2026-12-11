//! Embeds the executable's resources: the icon Explorer shows and the tray loads, the application
//! manifest, and the version information shown in a file's *Properties*. They are packed
//! straight into a compiled resource (`.res`) file that the linker takes as an input, so no
//! resource compiler is needed.
//!
//! `assets/icon.ico` is rendered from `assets/icon.svg`: 32-bit BMP images from 16 to 48 px, PNG
//! images from 60 to 256 px. Re-render it after editing the SVG.
//!
//! `assets/grouply.manifest` is embedded byte for byte. Windows refuses to start an exe whose
//! manifest it cannot parse, so keep the file well-formed ASCII with nothing before `<?xml`.

use std::env;
use std::fs;
use std::path::PathBuf;

/// The icon group's resource ID. The tray loads the icon by this ID.
const ICON_ID: u16 = 1;
/// The ID Windows looks for when it reads an exe's manifest.
const MANIFEST_ID: u16 = 1;
/// The ID the version APIs look for.
const VERSION_ID: u16 = 1;
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
/// Memory flags `rc.exe` gives icons. Windows ignores them, but they keep the file conventional.
const MOVEABLE_DISCARDABLE: u16 = 0x1010;

/// The holder and year in `LICENSE`.
const COPYRIGHT: &str = "Copyright (c) 2026 Michael Rodriguez";
/// US English in Unicode (code page 1200): the one language the version strings are stored
/// under. The string table is named after the pair, in hexadecimal.
const LANGUAGE: u16 = 0x0409;
const CODE_PAGE: u16 = 0x04B0;

/// `wType` of a version node whose value is bytes.
const BINARY: u16 = 0;
/// `wType` of a version node whose value is text, or that only holds other nodes.
const TEXT: u16 = 1;

fn main() {
    println!("cargo::rerun-if-changed=assets/icon.ico");
    println!("cargo::rerun-if-changed=assets/grouply.manifest");
    println!("cargo::rerun-if-env-changed=GROUPLY_BUILD");
    // link.exe and lld-link accept a .res file as an input; GNU ld does not.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    let ico = fs::read("assets/icon.ico").expect("read assets/icon.ico");
    let manifest = fs::read("assets/grouply.manifest").expect("read assets/grouply.manifest");
    assert!(
        manifest.starts_with(b"<?xml") && manifest.is_ascii(),
        "assets/grouply.manifest must be ASCII and start with <?xml"
    );

    // A resource file starts with an empty entry.
    let mut res = Vec::new();
    resource(&mut res, 0, 0, &[]);
    icon_resources(&mut res, &ico);
    resource(&mut res, RT_MANIFEST, MANIFEST_ID, &manifest);
    resource(&mut res, RT_VERSION, VERSION_ID, &version_info(version()));

    let path = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set")).join("icon.res");
    fs::write(&path, res).expect("write icon.res");
    println!("cargo::rustc-link-arg-bins={}", path.display());
}

/// Converts an `.ico` file into resources: one `RT_ICON` per image, plus the `RT_GROUP_ICON`
/// directory that lists them by ID.
fn icon_resources(res: &mut Vec<u8>, ico: &[u8]) {
    let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([ico[i], ico[i + 1], ico[i + 2], ico[i + 3]]);
    assert!(
        u16_at(0) == 0 && u16_at(2) == 1,
        "assets/icon.ico is not an icon file"
    );
    let count = u16_at(4);

    let mut group = vec![0, 0, 1, 0];
    group.extend_from_slice(&count.to_le_bytes());
    for id in 1..=count {
        let entry = 6 + 16 * usize::from(id - 1);
        let size = u32_at(entry + 8) as usize;
        let offset = u32_at(entry + 12) as usize;
        resource(res, RT_ICON, id, &ico[offset..offset + size]);
        // A group entry is the file's directory entry with the file offset replaced by the ID.
        group.extend_from_slice(&ico[entry..entry + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    resource(res, RT_GROUP_ICON, ICON_ID, &group);
}

/// Appends one language-neutral resource with a numeric type and name, padded to 4 bytes.
fn resource(res: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    let data_size = u32::try_from(data.len()).expect("resource fits in 4 GiB");
    let header_size: u32 = 32;
    let flags = if kind == 0 { 0 } else { MOVEABLE_DISCARDABLE };
    res.extend_from_slice(&data_size.to_le_bytes());
    res.extend_from_slice(&header_size.to_le_bytes());
    for ordinal in [kind, name] {
        res.extend_from_slice(&0xFFFFu16.to_le_bytes());
        res.extend_from_slice(&ordinal.to_le_bytes());
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // data version
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes()); // language
    res.extend_from_slice(&0u32.to_le_bytes()); // version
    res.extend_from_slice(&0u32.to_le_bytes()); // characteristics
    res.extend_from_slice(data);
    res.resize(res.len().next_multiple_of(4), 0);
}

/// The four-part file version: the package version, then the CI build number. Builds that CI
/// did not number end in 0.
fn version() -> [u16; 4] {
    let package = |part: &str| {
        let var = format!("CARGO_PKG_VERSION_{part}");
        let value = env::var(&var).unwrap_or_else(|_| panic!("{var} is set"));
        value
            .parse::<u16>()
            .unwrap_or_else(|_| panic!("{var} fits in 16 bits"))
    };
    // A version field holds 16 bits, so a larger build number is capped at 65535.
    let build = env::var("GROUPLY_BUILD")
        .ok()
        .and_then(|build| build.trim().parse::<u64>().ok())
        .map_or(0, |build| u16::try_from(build).unwrap_or(u16::MAX));
    [package("MAJOR"), package("MINOR"), package("PATCH"), build]
}

/// Builds the `VS_VERSIONINFO` tree: the binary version, the strings Explorer shows, and the
/// language those strings are in.
fn version_info(version: [u16; 4]) -> Vec<u8> {
    let [major, minor, patch, build] = version;
    let text = format!("{major}.{minor}.{patch}.{build}");
    let strings = [
        string("CompanyName", "Trillx"),
        string("FileDescription", "Grouply"),
        string("FileVersion", &text),
        string("InternalName", "grouply"),
        string("LegalCopyright", COPYRIGHT),
        string("OriginalFilename", "grouply.exe"),
        string("ProductName", "Grouply"),
        string("ProductVersion", &text),
    ];
    let table = format!("{LANGUAGE:04X}{CODE_PAGE:04X}");
    let translation = [LANGUAGE.to_le_bytes(), CODE_PAGE.to_le_bytes()].concat();
    let children = [
        group("StringFileInfo", &[group(&table, &strings)]),
        group("VarFileInfo", &[binary("Translation", &translation, &[])]),
    ];
    binary("VS_VERSION_INFO", &fixed_file_info(version), &children)
}

/// Builds `VS_FIXEDFILEINFO`, the language-independent part: thirteen 32-bit fields.
fn fixed_file_info(version: [u16; 4]) -> Vec<u8> {
    let [major, minor, patch, build] = version.map(u32::from);
    let high = major << 16 | minor;
    let low = patch << 16 | build;
    let fields: [u32; 13] = [
        0xFEEF_04BD, // signature
        0x0001_0000, // structure version 1.0
        high,        // file version, upper half
        low,         // file version, lower half
        high,        // product version, upper half
        low,         // product version, lower half
        0x3F,        // file flags mask: every defined flag
        0,           // file flags
        0x0004_0004, // file OS: VOS_NT_WINDOWS32
        1,           // file type: VFT_APP
        0,           // file subtype
        0,           // file date, upper half
        0,           // file date, lower half
    ];
    fields
        .iter()
        .flat_map(|field| field.to_le_bytes())
        .collect()
}

/// Builds a version string, whose value length counts UTF-16 units including the terminator.
fn string(key: &str, value: &str) -> Vec<u8> {
    let value = utf16z(value);
    node(key, TEXT, value.len() / 2, &value, &[])
}

/// Builds a node that only holds other nodes.
fn group(key: &str, children: &[Vec<u8>]) -> Vec<u8> {
    node(key, TEXT, 0, &[], children)
}

/// Builds a node whose value is bytes, counted in bytes.
fn binary(key: &str, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    node(key, BINARY, value.len(), value, children)
}

/// Builds one node of the version tree: its length, value length and type, its key, its value,
/// then its children. The value and each child start on a 4-byte boundary. Boundaries are
/// counted from the start of the resource, but every node starts on one, so counting from the
/// start of the node gives the same result. The length covers the children but not the padding
/// that follows the node.
fn node(key: &str, kind: u16, value_len: usize, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let value_len = u16::try_from(value_len).expect("version value fits in 64 KiB");
    let mut node = vec![0, 0]; // the length, filled in below
    node.extend_from_slice(&value_len.to_le_bytes());
    node.extend_from_slice(&kind.to_le_bytes());
    node.extend_from_slice(&utf16z(key));
    node.resize(node.len().next_multiple_of(4), 0);
    node.extend_from_slice(value);
    for child in children {
        node.resize(node.len().next_multiple_of(4), 0);
        node.extend_from_slice(child);
    }
    let len = u16::try_from(node.len()).expect("version node fits in 64 KiB");
    node[..2].copy_from_slice(&len.to_le_bytes());
    node
}

/// Encodes text as NUL-terminated UTF-16LE.
fn utf16z(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
