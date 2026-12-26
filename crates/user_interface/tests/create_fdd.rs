//! Tests for the `neetan create-fdd` subcommand geometries.

use common::temporary::TemporaryFolder;
use device::floppy::{
    FLOPPY_EXTENSIONS, FddType, d88::D88MediaType, file::read_floppy_file, load_floppy_image,
};
use user_interface::create::create_fdd_image;

#[test]
fn creates_144mb_2hd_floppy() {
    let folder = TemporaryFolder::new("create_2hd144");
    let path = folder.path().join("image.d88");
    create_fdd_image(&path, FddType::Hd2Fmt144).expect("create 1.44MB image");

    let data = std::fs::read(&path).expect("read created image");
    // 80 cyl x 2 heads x 18 spt x 512 B = 1,474,560 bytes of sector data.
    let disk = load_floppy_image(&path, &data).expect("parse created image");
    assert_eq!(disk.media_type, D88MediaType::Disk2HD);

    for track in 0..(80 * 2) {
        assert_eq!(
            disk.sector_count(track),
            18,
            "track {track} should have 18 sectors"
        );
    }
    let sector = disk.sector_at_index(0, 0).expect("first sector");
    assert_eq!(sector.size_code, 2, "512-byte sectors -> size code 2");
    assert_eq!(sector.data.len(), 512);
}

#[test]
fn creates_raw_xdf_floppy_for_both_extensions() {
    for extension in ["xdf", "2hd"] {
        let folder = TemporaryFolder::new("create_xdf");
        let path = folder.path().join(format!("image.{extension}"));
        create_fdd_image(&path, FddType::Hd2).expect("create raw XDF image");

        let data = std::fs::read(&path).expect("read created image");
        assert_eq!(data.len(), 1_261_568);
        assert!(data.iter().all(|&byte| byte == 0));

        let disk = load_floppy_image(&path, &data).expect("parse created image");
        assert_eq!(disk.format_name(), "XDF");
        for track in 0..(77 * 2) {
            assert_eq!(disk.sector_count(track), 8);
        }
    }
}

/// Verifies that the raw 1.44 MB and 720 KB images load back by their size with their media type
/// and sector count.
#[test]
fn creates_raw_floppies_that_load_by_size() {
    let cases = [
        (
            "img",
            FddType::Hd2Fmt144,
            D88MediaType::Disk2HD,
            1_474_560,
            18,
            "IMG",
        ),
        (
            "ima",
            FddType::Hd2Fmt144,
            D88MediaType::Disk2HD,
            1_474_560,
            18,
            "IMG",
        ),
        (
            "img",
            FddType::Dd2Fmt720,
            D88MediaType::Disk2DD,
            737_280,
            9,
            "IMG",
        ),
        (
            "dsk",
            FddType::Dd2Fmt720,
            D88MediaType::Disk2DD,
            737_280,
            9,
            "MSX DSK",
        ),
    ];
    for (extension, fdd_type, media_type, size, sectors, format) in cases {
        let folder = TemporaryFolder::new("create_raw_floppy");
        let path = folder.path().join(format!("image.{extension}"));
        create_fdd_image(&path, fdd_type).expect("create raw image");

        let data = std::fs::read(&path).expect("read created image");
        assert_eq!(data.len(), size, "{extension}");
        let disk = load_floppy_image(&path, &data).expect("parse created image");
        assert_eq!(disk.format_name(), format, "{extension}");
        assert_eq!(disk.media_type, media_type, "{extension}");
        for track in 0..(80 * 2) {
            assert_eq!(disk.sector_count(track), sectors, "{extension} {track}");
        }
    }
}

/// Verifies that a 720 KB D88 image loads back with 9 sectors of 512 bytes on every track.
#[test]
fn creates_720kb_d88_floppy() {
    let folder = TemporaryFolder::new("create_2dd720");
    let path = folder.path().join("image.d88");
    create_fdd_image(&path, FddType::Dd2Fmt720).expect("create 720 KB image");

    let data = std::fs::read(&path).expect("read created image");
    let disk = load_floppy_image(&path, &data).expect("parse created image");
    assert_eq!(disk.media_type, D88MediaType::Disk2DD);
    for track in 0..(80 * 2) {
        assert_eq!(disk.sector_count(track), 9);
    }
    let sector = disk.sector_at_index(0, 0).expect("first sector");
    assert_eq!(sector.data.len(), 512);
}

/// Verifies that a second create on the path of an existing image fails and keeps the image.
#[test]
fn a_second_create_on_the_same_path_fails_and_keeps_the_first_file() {
    let folder = TemporaryFolder::new("create_fdd_twice");
    let path = folder.path().join("image.d88");
    create_fdd_image(&path, FddType::D2).expect("create first image");
    let first = std::fs::read(&path).expect("read first image");

    let error = create_fdd_image(&path, FddType::Hd2).expect_err("the file exists");
    assert!(error.to_string().contains("failed to create"), "{error}");
    assert_eq!(std::fs::read(&path).expect("read kept image"), first);
}

/// Every floppy type with its extensions and the text that lists them in an error.
const TYPES: [(FddType, &[&str], &str); 11] = [
    (
        FddType::Hd2,
        &["d88", "fdi", "xdf", "2hd", "img", "ima"],
        ".d88, .fdi, .xdf, .2hd, .img or .ima",
    ),
    (
        FddType::Hc2,
        &["d88", "fdi", "img", "ima"],
        ".d88, .fdi, .img or .ima",
    ),
    (FddType::Hd2Fmt256, &["d88", "fdi"], ".d88 or .fdi"),
    (
        FddType::Hd2Fmt144,
        &["d88", "fdi", "img", "ima"],
        ".d88, .fdi, .img or .ima",
    ),
    (FddType::Dd2, &["d88", "fdi"], ".d88 or .fdi"),
    (FddType::Dd2Fmt512, &["d88", "fdi"], ".d88 or .fdi"),
    (
        FddType::Dd2Fmt720,
        &["d88", "fdi", "dsk", "img", "ima"],
        ".d88, .fdi, .dsk, .img or .ima",
    ),
    (FddType::D2, &["d88", "fdi"], ".d88 or .fdi"),
    (
        FddType::D2Fmt360,
        &["d88", "fdi", "img", "ima"],
        ".d88, .fdi, .img or .ima",
    ),
    (FddType::Dd1, &["d88"], "a .d88 extension"),
    (FddType::D1, &["d88"], "a .d88 extension"),
];

/// Verifies that an image of every type in each of its containers loads back with the format of
/// the extension and with the geometry and the media type of the type.
#[test]
fn creates_every_type_in_every_container() {
    assert_eq!(TYPES.map(|(fdd_type, ..)| fdd_type), FddType::ALL);
    for (fdd_type, extensions, _) in TYPES {
        for &extension in extensions {
            let folder = TemporaryFolder::new("create_every_fdd");
            let path = folder.path().join(format!("image.{extension}"));
            create_fdd_image(&path, fdd_type).expect("create image");

            let data = std::fs::read(&path).expect("read created image");
            let disk = load_floppy_image(&path, &data).expect("parse created image");
            let format = match extension {
                "d88" => "D88",
                "fdi" => "FDI",
                "xdf" | "2hd" => "XDF",
                "img" | "ima" => "IMG",
                "dsk" => "MSX DSK",
                other => panic!("unknown extension {other}"),
            };
            assert_eq!(disk.format_name(), format, "{fdd_type:?} {extension}");
            assert_eq!(
                disk.media_type,
                fdd_type.media_type(),
                "{fdd_type:?} {extension}"
            );
            assert_eq!(
                disk.physical_geometry(),
                Some(fdd_type.geometry()),
                "{fdd_type:?} {extension}"
            );
        }
    }
}

/// Verifies that every other floppy extension and a hard disk extension fail for every type, that
/// the error lists the extensions of the type and that no file is written.
#[test]
fn rejects_the_extensions_of_other_types() {
    let folder = TemporaryFolder::new("create_fdd_other_extension");
    for (fdd_type, extensions, listed) in TYPES {
        for extension in FLOPPY_EXTENSIONS.iter().copied().chain(["hdi"]) {
            if extensions.contains(&extension) {
                continue;
            }
            let path = folder.path().join(format!("image.{extension}"));
            let error = create_fdd_image(&path, fdd_type).expect_err("wrong extension");
            assert!(error.to_string().contains(listed), "{fdd_type:?}: {error}");
            assert!(!path.exists(), "{fdd_type:?} {extension}");
        }
    }
}

/// Verifies that a compression ending gives a smaller file with the same image, and that the
/// extension before it still selects the format.
#[test]
fn creates_compressed_floppies() {
    let folder = TemporaryFolder::new("create_fdd_compressed");
    for name in ["image.d88", "image.fdi", "image.img"] {
        let plain = folder.path().join(name);
        create_fdd_image(&plain, FddType::Hd2Fmt144).expect("create plain image");
        let expected = read_floppy_file(&plain).expect("read plain image");
        for compression in ["lz", "gz", "zst"] {
            let path = folder.path().join(format!("{name}.{compression}"));
            create_fdd_image(&path, FddType::Hd2Fmt144).expect("create compressed image");
            assert_eq!(read_floppy_file(&path).as_ref(), Ok(&expected), "{name}");
            let size = std::fs::metadata(&path).expect("file exists").len();
            assert!(size < 65_536, "{name}.{compression} has {size} bytes");
        }
    }
    let wrong = folder.path().join("image.hdi.gz");
    create_fdd_image(&wrong, FddType::Hd2).expect_err("wrong extension");
    assert!(!wrong.exists());
}
