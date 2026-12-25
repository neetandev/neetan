//! In-memory floppy and hard disk synthesis and formatting.
//!
//! `media-create!` builds a zeroed image in memory and mounts it RAM-backed,
//! and `media-format!` lays down the FAT layout of the machine family in
//! place. The committed script drives the full Scheme wrapper, native, and
//! session path, and confirms the formatted disks survive a hard reset. The
//! session tests compare every formatted hard disk type with the layout
//! builders and with the FORMAT command of the HLE DOS, check the volume with
//! the FAT code of the HLE DOS, and compare every formatted floppy with the
//! floppy formatter.

#[path = "common/harness.rs"]
mod harness;

use std::path::Path;

use automation::{AutomationSession, MediaKind, OpError};
use common::{BootDevice, MachineModel, RunTarget};
use device::{
    disk::{
        HddGeometry, HddImage, HddSizeType, blank_hdd_image,
        format::{
            PartitionTableType, at_master_boot_record, fat_region, format_hdd_image,
            hdd_boot_sector, hdd_bpb_params, pc98_ipl_sector, pc98_nec_layout,
        },
        load_hdd_image, pc98_ide,
    },
    floppy::{
        FddType, FloppyContainer, blank_floppy_image_bytes,
        format::{FloppyLayout, format_floppy_image},
        load_floppy_image,
    },
};
use dos::{
    DiskIo,
    drive_map::{PartitionScheme, pc98},
    filesystem::fat_api::FatFs,
};
use harness::{assert_completed_ok, make_session, run_committed_script};
use machine_factory::config::{
    EmulatorConfig, MachineSelection, settings::blank_images::BlankFormat,
};

/// Tick budget of every frame run.
const MAX_TICKS: u64 = u64::MAX / 4;

/// Tick interval between two input drains.
const DRAIN_INTERVAL_TICKS: u64 = 1_000_000;

/// Frames between two checks of the screen while the HLE DOS works.
const POLL_FRAMES: u64 = 10;

/// Screen checks before a wait for the HLE DOS gives up.
const POLL_LIMIT: usize = 300;

/// Prompt of the HLE DOS on the hard disk drive.
const DRIVE_A_PROMPT: &str = "A:\u{a5}>";

/// Question of the FORMAT command before it writes the disk.
const FORMAT_QUESTION: &str = "Proceed with Format (Y/N)?";

/// Frames between two typed characters.
const TYPING_SPACING_FRAMES: u64 = 2;

/// Device id of the first hard disk in the HLE DOS.
const FIRST_HARD_DISK: u8 = 0x80;

/// Disk status of a failed sector access.
const SECTOR_ACCESS_ERROR: u8 = 0x40;

/// File the tests write into a formatted volume.
const TEST_FILE: &[u8] = b"TEST.TXT";

/// Contents of the file the tests write into a formatted volume.
const TEST_CONTENTS: &[u8] = b"NEETAN\r\n";

/// Directory the HLE DOS creates in a formatted volume.
const TEST_DIRECTORY: &[u8] = b"NEETAN";

/// PC-98 SASI disk types with the model that mounts them.
const PC98_SASI_DISKS: [(MachineModel, HddSizeType); 7] = [
    (MachineModel::PC9801VM, HddSizeType::Mb5),
    (MachineModel::PC9801VM, HddSizeType::Mb10),
    (MachineModel::PC9801VM, HddSizeType::Mb15),
    (MachineModel::PC9801VM, HddSizeType::Mb20),
    (MachineModel::PC9801VM, HddSizeType::Mb30),
    (MachineModel::PC9801VM, HddSizeType::Mb40),
    (MachineModel::PC9821AP, HddSizeType::Mb20),
];

/// PC-98 IDE disk types, mounted on the PC-9821AP.
const PC98_IDE_DISKS: [HddSizeType; 5] = [
    HddSizeType::IdeMb40,
    HddSizeType::IdeMb80,
    HddSizeType::IdeMb120,
    HddSizeType::IdeMb200,
    HddSizeType::IdeMb500,
];

/// PC/AT disk types.
const AT_DISKS: [HddSizeType; 4] = [
    HddSizeType::AtMb40,
    HddSizeType::AtMb100,
    HddSizeType::AtMb250,
    HddSizeType::AtMb504,
];

/// Runs the committed script that creates, formats and hard-resets disks.
#[test]
fn create_format_and_reset_in_memory_disks() {
    let run = run_committed_script("media-create.scm", 60);
    assert_completed_ok(&run.termination);
}

/// A formatted disk image read through the `DiskIo` of the HLE DOS, addressed
/// in the CHS geometry its BIOS reports.
struct ImageDisk {
    image: HddImage,
    bios_geometry: HddGeometry,
}

impl DiskIo for ImageDisk {
    fn read_sectors(&mut self, device_id: u8, lba: u32, count: u32) -> Result<Vec<u8>, u8> {
        if device_id != FIRST_HARD_DISK {
            return Err(SECTOR_ACCESS_ERROR);
        }
        let mut data = Vec::new();
        for offset in 0..count {
            data.extend_from_slice(
                self.image
                    .read_sector(lba + offset)
                    .ok_or(SECTOR_ACCESS_ERROR)?,
            );
        }
        Ok(data)
    }

    fn write_sectors(&mut self, device_id: u8, lba: u32, data: &[u8]) -> Result<(), u8> {
        if device_id != FIRST_HARD_DISK {
            return Err(SECTOR_ACCESS_ERROR);
        }
        let sector_size = usize::from(self.image.geometry.sector_size);
        for (offset, sector) in data.chunks(sector_size).enumerate() {
            if !self.image.write_sector(lba + offset as u32, sector) {
                return Err(SECTOR_ACCESS_ERROR);
            }
        }
        Ok(())
    }

    fn sector_size(&self, device_id: u8) -> Option<u16> {
        (device_id == FIRST_HARD_DISK).then_some(self.image.geometry.sector_size)
    }

    fn total_sectors(&self, device_id: u8) -> Option<u32> {
        (device_id == FIRST_HARD_DISK).then_some(self.image.geometry.total_sectors())
    }

    fn drive_geometry(&self, device_id: u8) -> Option<(u16, u8, u8)> {
        (device_id == FIRST_HARD_DISK).then_some((
            self.bios_geometry.cylinders,
            self.bios_geometry.heads,
            self.bios_geometry.sectors_per_track,
        ))
    }
}

/// Creates a blank hard disk of `size` in slot 0 of `session`.
fn create_hdd(
    session: &mut AutomationSession,
    size: HddSizeType,
) -> Result<automation::MediaMount, OpError> {
    session.media_create(MediaKind::Hdd, 0, BlankFormat::HardDisk(size))
}

/// Formats the hard disk in slot 0 of `session` with `table`.
fn format_hdd(
    session: &mut AutomationSession,
    table: Option<PartitionTableType>,
) -> Result<(), OpError> {
    session.media_format(MediaKind::Hdd, 0, table)
}

/// Opens a session with a machine of `selection` that boots `boot_device`.
fn open_session(selection: MachineSelection, boot_device: BootDevice) -> AutomationSession {
    let (mut session, _receiver) = make_session(Path::new("."), Path::new("."));
    let mut config = EmulatorConfig::for_model(selection);
    config.boot_device = boot_device;
    session
        .open_machine(config, Vec::new())
        .expect("open machine");
    session
}

/// Returns the PC/AT model selection.
fn at_selection() -> MachineSelection {
    "AT486DX66".parse().expect("PC/AT model")
}

/// Runs the machine of `session` for `frames` frames.
fn run_frames(session: &mut AutomationSession, frames: u64) {
    session
        .run(RunTarget::Frames(frames), MAX_TICKS, DRAIN_INTERVAL_TICKS)
        .expect("frame run");
}

/// Runs the machine of `session` until the last line on the screen of the
/// HLE DOS is `line`.
fn wait_for_last_line(session: &mut AutomationSession, line: &str) {
    for _ in 0..POLL_LIMIT {
        run_frames(session, POLL_FRAMES);
        let lines = session.text_screen_lines("display.main").expect("screen");
        let last = lines
            .iter()
            .map(|text| text.trim())
            .rfind(|text| !text.is_empty());
        if last == Some(line) {
            return;
        }
    }
    panic!("the HLE DOS never showed {line:?}");
}

/// Types `text` into the HLE DOS and waits until the last line on the screen
/// is `line`.
fn type_command(session: &mut AutomationSession, text: &str, line: &str) {
    session
        .type_text(text, TYPING_SPACING_FRAMES, MAX_TICKS)
        .expect("type text");
    wait_for_last_line(session, line);
}

/// Parses the bytes of a mounted disk of `size`.
fn parse_image(size: HddSizeType, bytes: &[u8]) -> HddImage {
    let name = format!("disk.{}", size.geometry().1.file_extension());
    load_hdd_image(Path::new(&name), bytes).expect("parse disk image")
}

/// Reads `length` bytes from the physical sectors of `image` from `lba` on.
fn read_bytes(image: &HddImage, lba: u32, length: usize) -> Vec<u8> {
    let sector_size = usize::from(image.geometry.sector_size);
    (0..length.div_ceil(sector_size) as u32)
        .flat_map(|offset| {
            image
                .read_sector(lba + offset)
                .expect("sector in range")
                .to_vec()
        })
        .take(length)
        .collect()
}

/// Asserts that `image` holds the NEC layout of a PC-98 disk with the BIOS
/// geometry `geometry`: the partition table, the reserved area with its BPB,
/// both FAT copies and the empty root directory.
fn assert_pc98_layout(image: &HddImage, geometry: HddGeometry, tag: &str) {
    let layout = pc98_nec_layout(geometry).expect("NEC layout");
    let sector = |lba: u32| image.read_sector(lba).expect("sector in range").to_vec();
    assert_eq!(
        sector(0),
        pc98_ipl_sector(image.geometry.sector_size),
        "{tag}: IPL"
    );
    assert_eq!(
        sector(1),
        layout.partition_table_sector(),
        "{tag}: partition table"
    );
    assert_eq!(
        &sector(1)[8..12],
        &[0, 0, 1, 0],
        "{tag}: start on cylinder 1"
    );

    let partition_start = u32::from(geometry.heads) * u32::from(geometry.sectors_per_track);
    assert_eq!(layout.partition_start(), partition_start, "{tag}");
    let reserved_area = layout.reserved_area();
    assert_eq!(
        read_bytes(image, partition_start, reserved_area.len()),
        reserved_area,
        "{tag}: reserved area"
    );
    assert_eq!(
        u16::from_le_bytes([reserved_area[11], reserved_area[12]]),
        layout.bpb.bytes_per_sector,
        "{tag}: BPB bytes per sector"
    );
    assert_eq!(
        u16::from_le_bytes([reserved_area[24], reserved_area[25]]),
        u16::from(geometry.sectors_per_track),
        "{tag}: BPB sectors per track"
    );
    assert_eq!(
        u16::from_le_bytes([reserved_area[26], reserved_area[27]]),
        u16::from(geometry.heads),
        "{tag}: BPB heads"
    );
    assert_eq!(
        u32::from_le_bytes(reserved_area[28..32].try_into().unwrap()),
        partition_start,
        "{tag}: BPB hidden sectors"
    );

    let fat = layout.fat();
    assert_eq!(fat[0], 0xFE, "{tag}: FAT ID");
    for copy in 0..layout.bpb.num_fats {
        assert_eq!(
            read_bytes(image, layout.fat_lba(copy), fat.len()),
            fat,
            "{tag}: FAT copy {copy}"
        );
    }
    let root_directory = layout.root_directory();
    assert_eq!(
        read_bytes(image, layout.root_directory_lba(), root_directory.len()),
        root_directory,
        "{tag}: root directory"
    );
}

/// Asserts that `image` holds the layout the disk image tooling builds for a
/// PC/AT disk of `geometry`: the master boot record, the boot record with its
/// BPB, both FAT copies and the empty root directory.
fn assert_at_layout(image: &HddImage, geometry: HddGeometry, tag: &str) {
    let sector_size = geometry.sector_size;
    let sectors_per_track = geometry.sectors_per_track;
    let partition_start = u32::from(sectors_per_track);
    let partition_sectors = geometry.total_sectors() - partition_start;
    let sector = |lba: u32| image.read_sector(lba).expect("sector in range").to_vec();

    assert_eq!(
        sector(0),
        at_master_boot_record(
            sector_size,
            partition_start,
            partition_sectors,
            geometry.heads,
            sectors_per_track
        ),
        "{tag}: master boot record"
    );

    let bpb = hdd_bpb_params(sector_size, partition_sectors);
    let boot_record = sector(partition_start);
    assert_eq!(
        boot_record,
        hdd_boot_sector(
            &bpb,
            sector_size,
            partition_sectors,
            sectors_per_track,
            geometry.heads,
            partition_start
        ),
        "{tag}: boot record"
    );

    let fat = fat_region(&bpb, sector_size);
    let fat_start = partition_start + u32::from(bpb.reserved_sectors);
    for copy in 0..u32::from(bpb.num_fats) {
        let copy_start = fat_start + copy * u32::from(bpb.sectors_per_fat);
        assert_eq!(
            read_bytes(image, copy_start, fat.len()),
            fat,
            "{tag}: FAT copy {copy}"
        );
    }

    let root_start = fat_start + u32::from(bpb.num_fats) * u32::from(bpb.sectors_per_fat);
    let root_sectors = (u32::from(bpb.root_entry_count) * 32).div_ceil(u32::from(sector_size));
    for index in 0..root_sectors {
        assert!(
            sector(root_start + index).iter().all(|&byte| byte == 0),
            "{tag}: root directory sector {index}"
        );
    }
}

/// Mounts the volume of `disk` with the FAT code of the HLE DOS and returns
/// the volume start the partition scheme finds.
fn mount_volume(disk: &mut ImageDisk, scheme: PartitionScheme) -> (u32, FatFs<'_>) {
    let mut entry = pc98::drive_entry(FIRST_HARD_DISK).expect("hard disk entry");
    entry.partition_scheme = scheme;
    let volume_start = scheme
        .volume_start(FIRST_HARD_DISK, disk)
        .expect("volume start");
    let volume = FatFs::mount(disk, &entry).expect("mount FAT volume");
    (volume_start, volume)
}

/// Formats a blank disk of `size` with `media-format!` on a PC-98 `model`,
/// checks the layout, creates a directory through the HLE DOS, and compares the
/// formatted disk with the disk the FORMAT command of the HLE DOS writes.
fn check_pc98_disk(model: MachineModel, size: HddSizeType, bios_geometry: HddGeometry) {
    let tag = format!("{model} {}", size.as_token());

    let mut session = open_session(MachineSelection::Pc98(model), BootDevice::Dos);
    create_hdd(&mut session, size).expect("create disk");
    format_hdd(&mut session, None).expect("format disk");
    let formatted = session
        .media_image_bytes(MediaKind::Hdd, 0)
        .expect("formatted disk");
    assert_pc98_layout(&parse_image(size, &formatted), bios_geometry, &tag);

    wait_for_last_line(&mut session, DRIVE_A_PROMPT);
    write_and_list_through_the_hle_dos(&mut session, &tag);
    let written = session
        .media_image_bytes(MediaKind::Hdd, 0)
        .expect("written disk");
    drop(session);
    check_written_volume(size, &written, bios_geometry, &tag);

    let mut session = open_session(MachineSelection::Pc98(model), BootDevice::Dos);
    create_hdd(&mut session, size).expect("create disk");
    wait_for_last_line(&mut session, DRIVE_A_PROMPT);
    type_command(&mut session, "FORMAT A: /Q\n", FORMAT_QUESTION);
    type_command(&mut session, "Y\n", DRIVE_A_PROMPT);
    let dos_formatted = session
        .media_image_bytes(MediaKind::Hdd, 0)
        .expect("disk formatted by DOS");
    assert!(
        formatted == dos_formatted,
        "{tag}: media-format! and the FORMAT command write different disks"
    );

    let tag = format!("{tag} FORMAT");
    write_and_list_through_the_hle_dos(&mut session, &tag);
    let written = session
        .media_image_bytes(MediaKind::Hdd, 0)
        .expect("written disk");
    drop(session);
    check_written_volume(size, &written, bios_geometry, &tag);
}

/// Creates a directory and a file on drive A: through the shell of the HLE
/// DOS, reads the file back with TYPE and lists it with DIR.
fn write_and_list_through_the_hle_dos(session: &mut AutomationSession, tag: &str) {
    type_command(session, "MD NEETAN\n", DRIVE_A_PROMPT);
    type_command(session, "ECHO NEETAN>TEST.TXT\n", DRIVE_A_PROMPT);
    type_command(session, "CLS\n", DRIVE_A_PROMPT);
    type_command(session, "TYPE TEST.TXT\n", DRIVE_A_PROMPT);
    let lines = session.text_screen_lines("display.main").expect("screen");
    assert!(
        lines.iter().any(|line| line.trim() == "NEETAN"),
        "{tag}: TYPE shows the file written by ECHO: {lines:?}"
    );
    type_command(session, "CLS\n", DRIVE_A_PROMPT);
    type_command(session, "DIR\n", DRIVE_A_PROMPT);
    let lines = session.text_screen_lines("display.main").expect("screen");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("TEST") && line.contains("TXT")),
        "{tag}: DIR lists the file written by ECHO: {lines:?}"
    );
}

/// Mounts the volume of a disk the HLE DOS wrote with the FAT code of the HLE
/// DOS and checks the directory and the file of
/// `write_and_list_through_the_hle_dos`.
fn check_written_volume(size: HddSizeType, written: &[u8], bios_geometry: HddGeometry, tag: &str) {
    let mut disk = ImageDisk {
        image: parse_image(size, written),
        bios_geometry,
    };
    let (volume_start, mut volume) = mount_volume(&mut disk, PartitionScheme::Pc98);
    assert_eq!(
        volume_start,
        u32::from(bios_geometry.heads) * u32::from(bios_geometry.sectors_per_track),
        "{tag}: volume on cylinder 1"
    );
    let directory = volume
        .stat(TEST_DIRECTORY)
        .expect("stat directory")
        .expect("directory created by the HLE DOS");
    assert!(
        directory.is_dir(),
        "{tag}: directory created by the HLE DOS"
    );
    assert_eq!(
        volume.read_file(TEST_FILE).expect("read file"),
        TEST_CONTENTS,
        "{tag}: file written by the HLE DOS"
    );
    let mut names: Vec<Vec<u8>> = volume
        .list_dir(b"")
        .expect("list root")
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        [TEST_DIRECTORY.to_vec(), TEST_FILE.to_vec()],
        "{tag}"
    );
}

/// Checks every PC-98 SASI disk type on the SASI and the IDE machines.
#[test]
fn media_format_writes_the_nec_layout_of_every_pc98_sasi_disk() {
    for (model, size) in PC98_SASI_DISKS {
        check_pc98_disk(model, size, size.geometry().0);
    }
}

/// Checks every PC-98 IDE disk type in the PC-98 IDE BIOS geometry.
#[test]
fn media_format_writes_the_nec_layout_of_every_pc98_ide_disk() {
    for size in PC98_IDE_DISKS {
        let bios_geometry = pc98_ide::bios_geometry(size.geometry().0);
        assert_eq!(bios_geometry.heads, 8, "{}", size.as_token());
        assert_eq!(bios_geometry.sectors_per_track, 17, "{}", size.as_token());
        check_pc98_disk(MachineModel::PC9821AP, size, bios_geometry);
    }
}

/// Checks every PC/AT disk type against the image tooling and the FAT code.
#[test]
fn media_format_writes_a_master_boot_record_on_every_at_disk() {
    for size in AT_DISKS {
        let tag = size.as_token();
        let geometry = size.geometry().0;
        let mut session = open_session(at_selection(), BootDevice::Auto);
        create_hdd(&mut session, size).expect("create disk");
        format_hdd(&mut session, None).expect("format disk");
        let formatted = session
            .media_image_bytes(MediaKind::Hdd, 0)
            .expect("formatted disk");
        drop(session);

        let mut tooling = blank_hdd_image(size);
        format_hdd_image(&mut tooling, PartitionTableType::At).expect("tooling format");
        assert!(
            formatted == tooling.to_bytes(),
            "{tag}: media-format! and the image tooling write different disks"
        );
        drop(tooling);

        let image = parse_image(size, &formatted);
        assert_at_layout(&image, geometry, tag);
        let mut disk = ImageDisk {
            image,
            bios_geometry: geometry,
        };
        let (volume_start, mut volume) = mount_volume(&mut disk, PartitionScheme::MasterBootRecord);
        assert_eq!(volume_start, u32::from(geometry.sectors_per_track), "{tag}");
        volume
            .write_file(TEST_FILE, TEST_CONTENTS, 0, 0, 0)
            .expect("write file");
        assert_eq!(
            volume.read_file(TEST_FILE).expect("read file"),
            TEST_CONTENTS,
            "{tag}"
        );
        let names: Vec<Vec<u8>> = volume
            .list_dir(b"")
            .expect("list root")
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, [TEST_FILE.to_vec()], "{tag}");
    }
}

/// Checks that an explicit table must match the machine family.
#[test]
fn media_format_rejects_the_partition_table_of_another_machine_family() {
    let mut session = open_session(
        MachineSelection::Pc98(MachineModel::PC9801VM),
        BootDevice::Auto,
    );
    create_hdd(&mut session, HddSizeType::Mb40).expect("create disk");
    let blank = session
        .media_image_bytes(MediaKind::Hdd, 0)
        .expect("blank disk");
    assert!(matches!(
        format_hdd(&mut session, Some(PartitionTableType::At)),
        Err(OpError::Argument(_))
    ));
    assert!(
        session
            .media_image_bytes(MediaKind::Hdd, 0)
            .expect("unchanged disk")
            == blank
    );
    format_hdd(&mut session, Some(PartitionTableType::Pc98)).expect("format with the PC-98 table");
    drop(session);

    let mut session = open_session(at_selection(), BootDevice::Auto);
    create_hdd(&mut session, HddSizeType::AtMb40).expect("create disk");
    assert!(matches!(
        format_hdd(&mut session, Some(PartitionTableType::Pc98)),
        Err(OpError::Argument(_))
    ));
    format_hdd(&mut session, Some(PartitionTableType::At)).expect("format with the PC/AT table");
}

/// Checks that the FM Towns reports formatting as unsupported.
#[test]
fn media_format_is_unsupported_on_a_machine_family_of_another_partition_table() {
    let mut session = open_session("fmtowns".parse().expect("FM Towns model"), BootDevice::Auto);
    create_hdd(&mut session, HddSizeType::ScsiMb20).expect("create disk");
    assert!(matches!(
        format_hdd(&mut session, None),
        Err(OpError::Unsupported(_))
    ));
}

/// Checks that a blank X68000 hard disk mounts as an `.hdf` image and that a
/// saved copy of it mounts again.
#[cfg(feature = "x68k")]
#[test]
fn x68k_blank_hdd_mounts_and_saves_as_hdf() {
    let folder = common::temporary::TemporaryFolder::new("auto_hdd_x68k_hdf");
    let (mut session, _receiver) = make_session(folder.path(), folder.path());
    session.install_machine(harness::build_x68k());
    let mount = session
        .media_create(
            MediaKind::Hdd,
            0,
            BlankFormat::HardDisk(HddSizeType::X68kSasiMb20),
        )
        .expect("create disk");
    assert_eq!(mount.format, "HDF");

    session
        .media_save(MediaKind::Hdd, 0, "saved.hdf")
        .expect("save disk");
    let saved = std::fs::read(folder.path().join("saved.hdf")).expect("read saved disk");
    assert_eq!(
        saved,
        session
            .media_image_bytes(MediaKind::Hdd, 0)
            .expect("blank disk")
    );

    session
        .media_insert(MediaKind::Hdd, 1, "saved.hdf".to_owned())
        .expect("mount saved disk");
    assert_eq!(
        session
            .media_image_bytes(MediaKind::Hdd, 1)
            .expect("mounted copy"),
        saved
    );
}

/// Floppy cases: the model, the floppy type, the container the model takes,
/// the format of the mount, and the FAT12 layout of the family.
fn floppy_cases() -> Vec<(
    MachineSelection,
    FddType,
    FloppyContainer,
    &'static str,
    FloppyLayout,
)> {
    vec![
        (
            MachineSelection::Pc98(MachineModel::PC9801VM),
            FddType::Hd2,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Pc98,
        ),
        (
            MachineSelection::Pc98(MachineModel::PC9801VM),
            FddType::Dd2Fmt512,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Pc98,
        ),
        (
            MachineSelection::Pc98(MachineModel::PC9801VM),
            FddType::Dd2Fmt720,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Pc98,
        ),
        (
            MachineSelection::Pc98(MachineModel::PC9801VM),
            FddType::Hc2,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Pc98,
        ),
        (
            MachineSelection::Pc98(MachineModel::PC9821AP),
            FddType::Hd2Fmt144,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Pc98,
        ),
        (
            at_selection(),
            FddType::Hd2Fmt144,
            FloppyContainer::Raw,
            "IMG",
            FloppyLayout::At,
        ),
        (
            at_selection(),
            FddType::Hc2,
            FloppyContainer::Raw,
            "IMG",
            FloppyLayout::At,
        ),
        (
            at_selection(),
            FddType::Hd2,
            FloppyContainer::Raw,
            "IMG",
            FloppyLayout::At,
        ),
        (
            at_selection(),
            FddType::Dd2Fmt720,
            FloppyContainer::Raw,
            "IMG",
            FloppyLayout::At,
        ),
        (
            at_selection(),
            FddType::D2Fmt360,
            FloppyContainer::Raw,
            "IMG",
            FloppyLayout::At,
        ),
        (
            "fmtowns".parse().expect("FM Towns model"),
            FddType::Hd2,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Towns,
        ),
        (
            "fmtowns".parse().expect("FM Towns model"),
            FddType::Dd2Fmt512,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Towns,
        ),
        (
            "fmtowns".parse().expect("FM Towns model"),
            FddType::Dd2Fmt720,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Towns,
        ),
        (
            "fmtowns".parse().expect("FM Towns model"),
            FddType::Hc2,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Towns,
        ),
        (
            "fmtownsiimx".parse().expect("FM Towns model"),
            FddType::Hd2Fmt144,
            FloppyContainer::D88,
            "D88",
            FloppyLayout::Towns,
        ),
    ]
}

/// Checks that every created floppy mounts in the container of the model and
/// that `media-format!` writes the disk of the floppy formatter.
#[test]
fn media_format_writes_the_fat12_layout_of_every_floppy() {
    for (selection, fdd_type, container, format, layout) in floppy_cases() {
        let tag = format!("{layout:?} {}", fdd_type.as_token());
        let mut session = open_session(selection, BootDevice::Auto);
        let mount = session
            .media_create(MediaKind::Floppy, 0, BlankFormat::Floppy(fdd_type))
            .unwrap_or_else(|error| panic!("{tag}: create floppy: {error:?}"));
        assert_eq!(mount.format, format, "{tag}");
        assert_eq!(
            session
                .media_image_bytes(MediaKind::Floppy, 0)
                .expect("blank floppy"),
            blank_floppy_image_bytes(fdd_type, container).expect("blank image"),
            "{tag}: blank floppy"
        );
        session
            .media_format(MediaKind::Floppy, 0, None)
            .unwrap_or_else(|error| panic!("{tag}: format floppy: {error:?}"));
        let formatted = session
            .media_image_bytes(MediaKind::Floppy, 0)
            .expect("formatted floppy");

        let name = format!("disk.{}", format.to_ascii_lowercase());
        let mut expected = load_floppy_image(
            Path::new(&name),
            &blank_floppy_image_bytes(fdd_type, container).expect("blank image"),
        )
        .expect("parse blank floppy");
        format_floppy_image(&mut expected, layout).expect("format blank floppy");
        assert!(
            formatted == expected.to_bytes(),
            "{tag}: media-format! and the floppy formatter write different disks"
        );
    }
}

/// Checks that `media-create!` mounts the first image of a floppy type of the
/// PC-98 list, a D88 for each type.
#[test]
fn media_create_mounts_the_pc98_floppy_types_as_d88() {
    for (model, fdd_type) in [
        (MachineModel::PC9801VM, FddType::Dd2),
        (MachineModel::PC9801VM, FddType::Hc2),
        (MachineModel::PC9821AP, FddType::Hd2Fmt144),
    ] {
        let tag = format!("{model:?} {}", fdd_type.as_token());
        let mut session = open_session(MachineSelection::Pc98(model), BootDevice::Auto);
        let mount = session
            .media_create(MediaKind::Floppy, 0, BlankFormat::Floppy(fdd_type))
            .unwrap_or_else(|error| panic!("{tag}: create floppy: {error:?}"));
        assert_eq!(mount.format, "D88", "{tag}");
        assert_eq!(
            session
                .media_image_bytes(MediaKind::Floppy, 0)
                .expect("blank floppy"),
            blank_floppy_image_bytes(fdd_type, FloppyContainer::D88).expect("blank image"),
            "{tag}"
        );
    }
}

/// Checks that a floppy type the model does not list is an argument error,
/// and that a partition table on a floppy is an argument error.
#[test]
fn media_create_and_media_format_reject_wrong_floppy_arguments() {
    let mut session = open_session(
        MachineSelection::Pc98(MachineModel::PC9801VM),
        BootDevice::Auto,
    );
    assert!(matches!(
        session.media_create(
            MediaKind::Floppy,
            0,
            BlankFormat::Floppy(FddType::Hd2Fmt144)
        ),
        Err(OpError::Argument(_))
    ));
    assert!(matches!(
        session.media_create(
            MediaKind::Floppy,
            0,
            BlankFormat::HardDisk(HddSizeType::Mb20)
        ),
        Err(OpError::Argument(_))
    ));
    assert!(matches!(
        session.media_create(
            MediaKind::Hdd,
            0,
            BlankFormat::HardDisk(HddSizeType::AtMb40)
        ),
        Err(OpError::Argument(_))
    ));
    session
        .media_create(MediaKind::Floppy, 0, BlankFormat::Floppy(FddType::Hd2))
        .expect("create floppy");
    assert!(matches!(
        session.media_format(MediaKind::Floppy, 0, Some(PartitionTableType::Pc98)),
        Err(OpError::Argument(_))
    ));
    assert!(matches!(
        session.media_format(MediaKind::Floppy, 1, None),
        Err(OpError::Argument(_))
    ));
}

/// Checks that a created and formatted floppy survives a hard reset and that
/// a saved copy of it parses as a D88 image.
#[test]
fn created_floppy_survives_a_hard_reset_and_saves() {
    let folder = common::temporary::TemporaryFolder::new("auto_floppy_create");
    let (mut session, _receiver) = make_session(folder.path(), folder.path());
    let mut config = EmulatorConfig::for_model(MachineSelection::Pc98(MachineModel::PC9801VM));
    config.boot_device = BootDevice::Auto;
    session
        .open_machine(config, Vec::new())
        .expect("open machine");
    session
        .media_create(MediaKind::Floppy, 0, BlankFormat::Floppy(FddType::Hd2))
        .expect("create floppy");
    session
        .media_format(MediaKind::Floppy, 0, None)
        .expect("format floppy");
    let formatted = session
        .media_image_bytes(MediaKind::Floppy, 0)
        .expect("formatted floppy");

    session.reset(true).expect("hard reset");
    assert_eq!(
        session
            .media_image_bytes(MediaKind::Floppy, 0)
            .expect("floppy after the reset"),
        formatted
    );

    session
        .media_save(MediaKind::Floppy, 0, "saved.d88")
        .expect("save floppy");
    let saved = std::fs::read(folder.path().join("saved.d88")).expect("read saved floppy");
    assert_eq!(saved, formatted);
    load_floppy_image(Path::new("saved.d88"), &saved).expect("parse saved floppy");
}

/// Checks that the X68000 creates its floppy as an `.xdf` image and reports
/// floppy formatting as unsupported.
#[cfg(feature = "x68k")]
#[test]
fn x68k_blank_floppy_mounts_as_xdf_and_cannot_be_formatted() {
    let (mut session, _receiver) = make_session(Path::new("."), Path::new("."));
    session.install_machine(harness::build_x68k());
    let mount = session
        .media_create(MediaKind::Floppy, 0, BlankFormat::Floppy(FddType::Hd2))
        .expect("create floppy");
    assert_eq!(mount.format, "XDF");
    assert!(matches!(
        session.media_format(MediaKind::Floppy, 0, None),
        Err(OpError::Unsupported(_))
    ));
}
