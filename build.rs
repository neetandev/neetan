//! Embeds the icon and the version information into the Windows executables.

use std::{env, fs, path::PathBuf};

/// The compiled resource file with the icon, relative to the folder of the crate.
const ICON_RESOURCE_FILE: &str = "assets/neetan.res";

/// The name and the file description of each executable.
const EXECUTABLES: [(&str, &str); 2] = [("neetan", "Neetan"), ("neetan-auto", "Neetan automation")];

/// The product name in the version information.
const PRODUCT_NAME: &str = "Neetan";

/// The company name in the version information.
const COMPANY_NAME: &str = "Neetan Developers";

/// The copyright line of the `LICENSE` file.
const LEGAL_COPYRIGHT: &str = "Copyright (c) 2026 neetan developer team.";

/// The resource type `RT_VERSION`.
const RESOURCE_TYPE_VERSION: u16 = 16;

/// The resource name `VS_VERSION_INFO`.
const VERSION_RESOURCE_NAME: u16 = 1;

/// Marks a resource type or a resource name as a number.
const ORDINAL_MARKER: u16 = 0xFFFF;

/// The size of a resource header with a numeric type and a numeric name.
const RESOURCE_HEADER_SIZE: u32 = 32;

/// The memory flags `MOVEABLE` and `PURE`, the default of a version resource.
const VERSION_MEMORY_FLAGS: u16 = 0x0030;

/// The language identifier of US English.
const LANGUAGE_US_ENGLISH: u16 = 0x0409;

/// The code page identifier of UTF-16.
const CODE_PAGE_UNICODE: u16 = 0x04B0;

/// The signature of `VS_FIXEDFILEINFO`.
const FIXED_FILE_INFO_SIGNATURE: u32 = 0xFEEF_04BD;

/// The structure version 1.0 of `VS_FIXEDFILEINFO`.
const FIXED_FILE_INFO_VERSION: u32 = 0x0001_0000;

/// The mask of all defined file flags, `VS_FFI_FILEFLAGSMASK`.
const FILE_FLAGS_MASK: u32 = 0x3F;

/// The operating system `VOS_NT_WINDOWS32`.
const FILE_OPERATING_SYSTEM: u32 = 0x0004_0004;

/// The file type `VFT_APP`.
const FILE_TYPE_APPLICATION: u32 = 1;

/// The `wType` of a version block with a binary value.
const BLOCK_TYPE_BINARY: u16 = 0;

/// The `wType` of a version block with text.
const BLOCK_TYPE_TEXT: u16 = 1;

/// Writes one resource file for each executable and links it.
fn main() {
    println!("cargo:rerun-if-changed={ICON_RESOURCE_FILE}");
    if variable("CARGO_CFG_TARGET_OS") != "windows" || variable("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }

    let icon_resources = fs::read(ICON_RESOURCE_FILE).expect("the icon resource file is readable");
    let output_folder = PathBuf::from(variable("OUT_DIR"));
    for (name, description) in EXECUTABLES {
        let mut resources = icon_resources.clone();
        resources.extend(version_resource(&version_information(name, description)));
        let path = output_folder.join(format!("{name}.res"));
        fs::write(&path, resources).expect("the output folder is writable");
        println!("cargo:rustc-link-arg-bin={name}={}", path.display());
    }
}

/// Returns the value of an environment variable that cargo sets.
fn variable(name: &str) -> String {
    env::var(name).unwrap_or_else(|error| panic!("{name} is missing: {error}"))
}

/// Returns one part of the package version.
fn version_part(name: &str) -> u16 {
    variable(name)
        .parse()
        .unwrap_or_else(|error| panic!("{name} must fit into 16 bits: {error}"))
}

/// Returns a compiled version resource with its header.
fn version_resource(data: &[u8]) -> Vec<u8> {
    let mut resource = Vec::new();
    resource.extend((data.len() as u32).to_le_bytes());
    resource.extend(RESOURCE_HEADER_SIZE.to_le_bytes());
    resource.extend(little_endian_words(&[
        ORDINAL_MARKER,
        RESOURCE_TYPE_VERSION,
        ORDINAL_MARKER,
        VERSION_RESOURCE_NAME,
    ]));
    let data_version = 0u32;
    resource.extend(data_version.to_le_bytes());
    resource.extend(little_endian_words(&[
        VERSION_MEMORY_FLAGS,
        LANGUAGE_US_ENGLISH,
    ]));
    let (version, characteristics) = (0u32, 0u32);
    resource.extend(version.to_le_bytes());
    resource.extend(characteristics.to_le_bytes());
    resource.extend(data);
    align(&mut resource);
    resource
}

/// Returns the `VS_VERSIONINFO` structure of an executable.
fn version_information(name: &str, description: &str) -> Vec<u8> {
    let version = variable("CARGO_PKG_VERSION");
    let original_filename = format!("{name}.exe");
    let strings = [
        ("CompanyName", COMPANY_NAME),
        ("FileDescription", description),
        ("FileVersion", &version),
        ("InternalName", name),
        ("LegalCopyright", LEGAL_COPYRIGHT),
        ("OriginalFilename", &original_filename),
        ("ProductName", PRODUCT_NAME),
        ("ProductVersion", &version),
    ]
    .map(|(key, value)| string_block(key, value));

    let string_table_key = format!("{LANGUAGE_US_ENGLISH:04X}{CODE_PAGE_UNICODE:04X}");
    let string_table = parent_block(&string_table_key, &strings);
    let translation = binary_block(
        "Translation",
        &little_endian_words(&[LANGUAGE_US_ENGLISH, CODE_PAGE_UNICODE]),
        &[],
    );
    binary_block(
        "VS_VERSION_INFO",
        &fixed_file_information(),
        &[
            parent_block("StringFileInfo", &[string_table]),
            parent_block("VarFileInfo", &[translation]),
        ],
    )
}

/// Returns the `VS_FIXEDFILEINFO` structure with the package version.
fn fixed_file_information() -> Vec<u8> {
    let major = version_part("CARGO_PKG_VERSION_MAJOR");
    let minor = version_part("CARGO_PKG_VERSION_MINOR");
    let patch = version_part("CARGO_PKG_VERSION_PATCH");
    let version_high = u32::from(major) << 16 | u32::from(minor);
    let version_low = u32::from(patch) << 16;
    let file_flags = 0;
    let file_subtype = 0;
    let (file_date_high, file_date_low) = (0, 0);
    [
        FIXED_FILE_INFO_SIGNATURE,
        FIXED_FILE_INFO_VERSION,
        version_high,
        version_low,
        version_high,
        version_low,
        FILE_FLAGS_MASK,
        file_flags,
        FILE_OPERATING_SYSTEM,
        FILE_TYPE_APPLICATION,
        file_subtype,
        file_date_high,
        file_date_low,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect()
}

/// Returns a `String` structure. Its value length counts UTF-16 units with the terminator.
fn string_block(key: &str, value: &str) -> Vec<u8> {
    let value = terminated_utf16(value);
    block(key, BLOCK_TYPE_TEXT, value.len() / 2, &value, &[])
}

/// Returns a version block with a binary value. Its value length counts bytes.
fn binary_block(key: &str, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    block(key, BLOCK_TYPE_BINARY, value.len(), value, children)
}

/// Returns a version block that holds only other blocks.
fn parent_block(key: &str, children: &[Vec<u8>]) -> Vec<u8> {
    block(key, BLOCK_TYPE_TEXT, 0, &[], children)
}

/// Returns a version block. The value and each child start at a multiple of four bytes.
fn block(
    key: &str,
    block_type: u16,
    value_length: usize,
    value: &[u8],
    children: &[Vec<u8>],
) -> Vec<u8> {
    let length_placeholder = 0;
    let mut bytes = little_endian_words(&[length_placeholder, value_length as u16, block_type]);
    bytes.extend(terminated_utf16(key));
    align(&mut bytes);
    bytes.extend(value);
    for child in children {
        align(&mut bytes);
        bytes.extend(child);
    }
    let length = bytes.len() as u16;
    bytes[..2].copy_from_slice(&length.to_le_bytes());
    bytes
}

/// Appends zero bytes up to a multiple of four bytes.
fn align(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

/// Returns a text as little endian UTF-16 with a null terminator.
fn terminated_utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Returns 16-bit words as little endian bytes.
fn little_endian_words(words: &[u16]) -> Vec<u8> {
    words.iter().copied().flat_map(u16::to_le_bytes).collect()
}
