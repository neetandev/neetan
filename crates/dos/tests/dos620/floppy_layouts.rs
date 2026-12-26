//! Floppy layouts of the PC-98 drives: file access, INT 21h answers and
//! FORMAT after disk swaps.

use common::{Machine, temporary::TemporaryFolder};
use device::floppy::{
    D88MediaType, FloppyImage,
    compression::Compression,
    d88::{D88Disk, D88Sector},
    file::{insert_floppy_from_path, read_floppy_file},
};
use dos::drive_map::pc98::{self, FloppyLayout};

use crate::harness::*;

/// Number of sides of a floppy disk.
const HEADS: usize = 2;

/// Number of files of `TestDisk::volume_with_files`.
const FILE_COUNT: usize = 20;

/// Contents of the probe file on every disk.
const PROBE_CONTENT: &[u8] = b"floppy layout probe";

/// Cycles for the arrival of an inserted floppy disk in its drive.
const FLOPPY_INSERT_CYCLES: u64 = 100_000_000;

/// Offset of the results of `PROBE_CODE` in the code segment.
const PROBE_RESULTS: u32 = INJECT_CODE_BASE + 0x0400;

/// Offset of the logical sector 1 that `PROBE_CODE` reads.
const PROBE_SECTOR_1: u32 = INJECT_CODE_BASE + 0x0600;

/// Offset of the logical sectors 7 and 8 that `PROBE_CODE` reads.
const PROBE_SECTORS_7_AND_8: u32 = INJECT_CODE_BASE + 0x0A00;

/// Queries drive B: with INT 21h 1Ch, 36h, 32h and 440Dh and with INT 25h.
#[rustfmt::skip]
const PROBE_CODE: &[u8] = &[
    0xFC,                               // CLD
    0xB4, 0x1C, 0xB2, 0x02, 0xCD, 0x21, // INT 21h AH=1Ch DL=2
    0x0E,                               // PUSH CS
    0x1F,                               // POP DS
    0xA3, 0x00, 0x04,                   // MOV [0400h], AX
    0x89, 0x0E, 0x02, 0x04,             // MOV [0402h], CX
    0x89, 0x16, 0x04, 0x04,             // MOV [0404h], DX
    0xB4, 0x36, 0xB2, 0x02, 0xCD, 0x21, // INT 21h AH=36h DL=2
    0xA3, 0x06, 0x04,                   // MOV [0406h], AX
    0x89, 0x1E, 0x08, 0x04,             // MOV [0408h], BX
    0x89, 0x0E, 0x0A, 0x04,             // MOV [040Ah], CX
    0x89, 0x16, 0x0C, 0x04,             // MOV [040Ch], DX
    0x1E,                               // PUSH DS
    0xB4, 0x32, 0xB2, 0x02, 0xCD, 0x21, // INT 21h AH=32h DL=2
    0x2E, 0xA2, 0x0E, 0x04,             // MOV CS:[040Eh], AL
    0x89, 0xDE,                         // MOV SI, BX
    0xBF, 0x10, 0x04,                   // MOV DI, 0410h
    0xB9, 0x21, 0x00,                   // MOV CX, 21h
    0xF3, 0xA4,                         // REP MOVSB
    0x1F,                               // POP DS
    0xC6, 0x06, 0x40, 0x04, 0x01,       // MOV BYTE [0440h], 1
    0xB8, 0x0D, 0x44,                   // MOV AX, 440Dh
    0xB3, 0x02,                         // MOV BL, 2
    0xB9, 0x60, 0x08,                   // MOV CX, 0860h
    0xBA, 0x40, 0x04,                   // MOV DX, 0440h
    0xCD, 0x21,                         // INT 21h
    0xA2, 0x0F, 0x04,                   // MOV [040Fh], AL
    0x72, 0x05,                         // JC +5
    0xC6, 0x06, 0x0F, 0x04, 0x00,       // MOV BYTE [040Fh], 0
    0xB8, 0x01, 0x00,                   // MOV AX, 1
    0xB9, 0x01, 0x00,                   // MOV CX, 1
    0xBA, 0x01, 0x00,                   // MOV DX, 1
    0xBB, 0x00, 0x06,                   // MOV BX, 0600h
    0xCD, 0x25,                         // INT 25h
    0x5A,                               // POP DX
    0x18, 0xC0,                         // SBB AL, AL
    0xA2, 0x3F, 0x04,                   // MOV [043Fh], AL
    0xB8, 0x01, 0x00,                   // MOV AX, 1
    0xB9, 0x02, 0x00,                   // MOV CX, 2
    0xBA, 0x07, 0x00,                   // MOV DX, 7
    0xBB, 0x00, 0x0A,                   // MOV BX, 0A00h
    0xCD, 0x25,                         // INT 25h
    0x5A,                               // POP DX
    0x18, 0xC0,                         // SBB AL, AL
    0xA2, 0x3E, 0x04,                   // MOV [043Eh], AL
    0xFA,                               // CLI
    0xF4,                               // HLT
];

/// Disk of a test: its physical sectors per track and its volume.
#[derive(Clone, Copy)]
struct TestDisk {
    /// Type name of the disk.
    name: &'static str,
    /// Media type of the image.
    media_type: D88MediaType,
    /// Physical sectors per track.
    disk_sectors: u8,
    /// Layout of the volume.
    layout: FloppyLayout,
}

/// Returns the disk of each layout. The PC-98 FORMAT /6 writes a volume with 8
/// sectors per track on a disk with 9.
fn test_disks() -> [TestDisk; 6] {
    let disk = |name, media_type, disk_sectors, geometry: (u16, u16, u8)| {
        let (sector_size, cylinders, sectors_per_track) = geometry;
        TestDisk {
            name,
            media_type,
            disk_sectors,
            layout: pc98::floppy_format_layout(sector_size, (cylinders, 2, sectors_per_track))
                .unwrap(),
        }
    };
    [
        disk("2hd", D88MediaType::Disk2HD, 8, (1024, 77, 8)),
        disk("2dd720", D88MediaType::Disk2DD, 9, (512, 80, 9)),
        disk("2hc", D88MediaType::Disk2HD, 15, (512, 80, 15)),
        disk(
            "2dd512 on 9 sectors",
            D88MediaType::Disk2DD,
            9,
            (512, 80, 8),
        ),
        disk("2hd144", D88MediaType::Disk2HD, 18, (512, 80, 18)),
        disk("2dd512", D88MediaType::Disk2DD, 8, (512, 80, 8)),
    ]
}

/// Returns the content of a file of `TestDisk::volume_with_files`.
fn file_content(index: usize) -> Vec<u8> {
    format!("content of file {index:02}").into_bytes()
}

impl TestDisk {
    /// Returns the bytes of the volume. Every sector outside the system area
    /// starts with its number.
    fn volume(&self) -> Vec<u8> {
        let bpb = &self.layout.bpb;
        let sector_size = usize::from(bpb.bytes_per_sector);
        let mut volume = vec![0u8; bpb.total_sectors() as usize * sector_size];
        for (number, sector) in volume.chunks_exact_mut(sector_size).enumerate() {
            if number >= bpb.first_data_sector() as usize {
                sector[..2].copy_from_slice(&(number as u16).to_le_bytes());
            }
        }
        volume[..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        volume[11..13].copy_from_slice(&bpb.bytes_per_sector.to_le_bytes());
        volume[13] = bpb.sectors_per_cluster;
        volume[14..16].copy_from_slice(&bpb.reserved_sectors.to_le_bytes());
        volume[16] = bpb.num_fats;
        volume[17..19].copy_from_slice(&bpb.root_entry_count.to_le_bytes());
        volume[19..21].copy_from_slice(&bpb.total_sectors_16.to_le_bytes());
        volume[21] = bpb.media_descriptor;
        volume[22..24].copy_from_slice(&bpb.sectors_per_fat.to_le_bytes());
        volume[24] = self.layout.sectors_per_track;
        volume[26] = HEADS as u8;
        for copy in 0..usize::from(bpb.num_fats) {
            let start = (1 + copy * usize::from(bpb.sectors_per_fat)) * sector_size;
            volume[start..start + 3].copy_from_slice(&[bpb.media_descriptor, 0xFF, 0xFF]);
        }
        volume
    }

    /// Returns the volume with the directory `SUB` and `FILE_COUNT` files of
    /// one cluster in the root directory.
    fn volume_with_files(&self) -> Vec<u8> {
        let bpb = &self.layout.bpb;
        let sector_size = usize::from(bpb.bytes_per_sector);
        let cluster_size = sector_size * usize::from(bpb.sectors_per_cluster);
        let root = (bpb.first_data_sector() - bpb.root_dir_sectors()) as usize * sector_size;
        let data = bpb.first_data_sector() as usize * sector_size;
        let mut volume = self.volume();
        for index in 0..=FILE_COUNT {
            let cluster = index + 2;
            let content = data + index * cluster_size;
            let (name, attribute, size) = if index == FILE_COUNT {
                volume[content..content + cluster_size].fill(0);
                ("SUB        ".to_string(), 0x10, 0)
            } else {
                let text = file_content(index);
                volume[content..content + text.len()].copy_from_slice(&text);
                (format!("FILE{index:02}  TXT"), 0x20, text.len() as u32)
            };
            let entry = &mut volume[root + index * 32..][..32];
            entry[..11].copy_from_slice(name.as_bytes());
            entry[11] = attribute;
            entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
            entry[28..32].copy_from_slice(&size.to_le_bytes());
            for copy in 0..usize::from(bpb.num_fats) {
                let fat = (1 + copy * usize::from(bpb.sectors_per_fat)) * sector_size;
                let entry = fat + cluster * 3 / 2;
                let value = 0x0FFFu16 << (4 * (cluster % 2));
                volume[entry] |= value as u8;
                volume[entry + 1] |= (value >> 8) as u8;
            }
        }
        volume
    }

    /// Returns the image of a disk with `volume` on the first sectors of every
    /// track.
    fn image(&self, volume: &[u8]) -> FloppyImage {
        let sector_size = usize::from(self.layout.bpb.bytes_per_sector);
        let size_code = (sector_size / 128).trailing_zeros() as u8;
        let volume_sectors = usize::from(self.layout.sectors_per_track);
        let tracks = (0..usize::from(self.layout.cylinders) * HEADS)
            .map(|track| {
                let sectors = (0..usize::from(self.disk_sectors))
                    .map(|index| {
                        let start = (track * volume_sectors + index) * sector_size;
                        let data = if index < volume_sectors {
                            volume[start..start + sector_size].to_vec()
                        } else {
                            vec![0xE5; sector_size]
                        };
                        D88Sector {
                            cylinder: (track / HEADS) as u8,
                            head: (track % HEADS) as u8,
                            record: index as u8 + 1,
                            size_code,
                            sector_count: u16::from(self.disk_sectors),
                            mfm_flag: 0,
                            deleted: 0,
                            status: 0,
                            reserved: [0; 5],
                            data,
                            source_offset: None,
                        }
                    })
                    .collect();
                Some(sectors)
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            self.media_type,
            tracks,
        ))
    }

    /// Returns the volume bytes of `image`. The sectors behind the volume on a
    /// track must keep their fill bytes.
    fn volume_of(&self, image: &FloppyImage) -> Vec<u8> {
        let mut volume = Vec::new();
        for track in 0..usize::from(self.layout.cylinders) * HEADS {
            for index in 0..usize::from(self.disk_sectors) {
                let sector = image.sector_at_index(track, index).unwrap();
                if index < usize::from(self.layout.sectors_per_track) {
                    volume.extend_from_slice(&sector.data);
                } else {
                    assert!(
                        sector.data.iter().all(|&byte| byte == 0xE5),
                        "{}: unused sector of track {track}",
                        self.name
                    );
                }
            }
        }
        volume
    }
}

/// Types a command and runs the machine until the prompt returns.
fn run_command<C: machine_98::Pc98RuntimeCpu>(
    machine: &mut machine_98::Pc98Machine<C>,
    command: &[u8],
) {
    type_string_long_generic(machine, command);
    run_until_prompt_generic(machine);
}

/// Returns true when the text screen holds the ASCII text `text`.
fn screen_shows(machine: &machine_98::Pc9821Ap, text: &str) -> bool {
    find_row_containing(&machine.bus, text).is_some()
}

/// Copies a file to each disk in `drive` and back. The disks follow each other
/// in the drive and the other drive holds the source disk.
fn copy_files_over_swaps<C: machine_98::Pc98RuntimeCpu>(
    machine: &mut machine_98::Pc98Machine<C>,
    drive: usize,
    disks: &[TestDisk],
) {
    let source_drive = 1 - drive;
    let letters = *b"AB";
    let (source_letter, letter) = (letters[source_drive], letters[drive]);
    for (number, disk) in (1u32..).zip(disks) {
        let content: Vec<u8> = (0..20_000u32)
            .map(|index| (index * number / 5) as u8)
            .collect();
        let source = create_test_floppy_with_files(&[(*b"BIG     BIN", &content)]);
        insert_arrived_floppy(machine, source_drive, source);
        insert_arrived_floppy(machine, drive, disk.image(&disk.volume()));
        let mut copy = b"COPY A:BIG.BIN B:\r".to_vec();
        (copy[5], copy[15]) = (source_letter, letter);
        run_command(machine, &copy);
        let mut copy_back = b"COPY B:BIG.BIN A:BACK.BIN\r".to_vec();
        (copy_back[5], copy_back[15]) = (letter, source_letter);
        run_command(machine, &copy_back);

        let volume = disk.volume_of(machine.bus.floppy_disk(drive).unwrap());
        let bpb = &disk.layout.bpb;
        let data_start = bpb.first_data_sector() as usize * usize::from(bpb.bytes_per_sector);
        assert_eq!(
            volume[data_start..data_start + content.len()],
            content,
            "{}: file on drive {drive}",
            disk.name
        );
        let back = machine.bus.floppy_disk(source_drive).unwrap();
        let back: Vec<u8> = (0..back.track_slot_count())
            .flat_map(|track| (0..back.sector_count(track)).map(move |slot| (track, slot)))
            .flat_map(|(track, slot)| back.sector_at_index(track, slot).unwrap().data.clone())
            .collect();
        let copies = back
            .windows(content.len())
            .filter(|window| *window == content)
            .count();
        assert_eq!(
            copies, 2,
            "{}: file and its copy on drive {source_drive}",
            disk.name
        );
    }
}

#[test]
fn files_survive_a_copy_on_every_layout_after_a_swap() {
    let mut machine = boot_hle_ap();
    for drive in [1, 0] {
        copy_files_over_swaps(&mut machine, drive, &test_disks());
    }
}

#[test]
fn files_survive_a_copy_after_a_class_change_on_the_pc9801f() {
    let mut machine = boot_hle_f();
    let disks: Vec<TestDisk> = test_disks()
        .into_iter()
        .filter(|disk| disk.name != "2hd144")
        .collect();
    for drive in [1, 0] {
        copy_files_over_swaps(&mut machine, drive, &disks);
    }
}

#[test]
fn volume_with_short_tracks_survives_a_save_state() {
    let mut machine = boot_hle_ap();
    let disk = test_disks()
        .into_iter()
        .find(|disk| disk.disk_sectors != disk.layout.sectors_per_track)
        .unwrap();
    insert_arrived_floppy(&mut machine, 1, disk.image(&disk.volume_with_files()));
    run_command(&mut machine, b"DIR B:\r");
    let saved = machine.capture_state().unwrap();

    let mut answers = Vec::new();
    for _ in 0..2 {
        machine.restore_state(&saved).unwrap();
        run_command(&mut machine, b"CLS\r");
        run_command(&mut machine, b"TYPE B:FILE19.TXT\r");
        assert!(screen_shows(&machine, "content of file 19"));
        answers.push(machine.capture_state().unwrap().payload().to_vec());
    }
    assert_eq!(answers[0], answers[1]);
}

#[test]
fn queries_answer_with_the_layout_of_the_inserted_disk() {
    let mut machine = boot_hle_ap();
    for disk in test_disks() {
        let name = disk.name;
        let bpb = &disk.layout.bpb;
        let volume = disk.volume();
        let sector_size = usize::from(bpb.bytes_per_sector);
        insert_arrived_floppy(&mut machine, 1, disk.image(&volume));
        inject_and_run_generic_with_budget(&mut machine, PROBE_CODE, INJECT_BUDGET);

        let word = |offset| read_word(&machine.bus, PROBE_RESULTS + offset);
        let clusters = bpb.data_cluster_count() as u16;
        assert_eq!(word(0) & 0xFF, u16::from(bpb.sectors_per_cluster), "{name}");
        assert_eq!(word(2), bpb.bytes_per_sector, "{name}");
        assert_eq!(word(4), clusters, "{name}: clusters of AH=1Ch");
        assert_eq!(word(6), u16::from(bpb.sectors_per_cluster), "{name}");
        assert_eq!(word(8), clusters, "{name}: free clusters");
        assert_eq!(word(10), bpb.bytes_per_sector, "{name}");
        assert_eq!(word(12), clusters, "{name}: clusters");

        let results = read_bytes(&machine.bus, PROBE_RESULTS, 0x80);
        assert_eq!(results[0x0E..0x10], [0, 0], "{name}: AL of 32h and 440Dh");
        assert_eq!(results[0x10], 1, "{name}: drive of the DPB");
        assert_eq!(
            results[0x12..0x14],
            bpb.bytes_per_sector.to_le_bytes(),
            "{name}: sector size of the DPB"
        );
        assert_eq!(results[0x27], bpb.media_descriptor, "{name}: DPB");
        assert_eq!(results[0x3E..0x40], [0, 0], "{name}: carry of INT 25h");

        let parameters = &results[0x40..0x60];
        assert_eq!(parameters[1..4], [0x04, 0x02, 0x00], "{name}");
        assert_eq!(
            parameters[4..6],
            disk.layout.cylinders.to_le_bytes(),
            "{name}"
        );
        assert_eq!(parameters[7..20], volume[11..24], "{name}: BPB of 440Dh");
        assert_eq!(parameters[20], disk.layout.sectors_per_track, "{name}");
        assert_eq!(parameters[22], HEADS as u8, "{name}");

        assert_eq!(
            read_bytes(&machine.bus, PROBE_SECTOR_1, sector_size),
            volume[sector_size..2 * sector_size],
            "{name}: sector 1"
        );
        assert_eq!(
            read_bytes(&machine.bus, PROBE_SECTORS_7_AND_8, 2 * sector_size),
            volume[7 * sector_size..9 * sector_size],
            "{name}: sectors 7 and 8"
        );
    }
}

#[test]
fn queries_fail_for_a_disk_without_a_file_system() {
    let mut machine = boot_hle_ap();
    let disk = test_disks()[0];
    let blank = disk.image(&vec![0u8; disk.volume().len()]);
    let unformatted = FloppyImage::from_d88(D88Disk::from_tracks(
        String::new(),
        false,
        D88MediaType::Disk2DD,
        vec![None; 160],
    ));
    insert_arrived_floppy(&mut machine, 1, disk.image(&disk.volume()));
    inject_and_run_generic_with_budget(&mut machine, PROBE_CODE, INJECT_BUDGET);
    for (name, image, sector_error) in [("blank", blank, 0x00), ("unformatted", unformatted, 0xFF)]
    {
        insert_arrived_floppy(&mut machine, 1, image);
        inject_and_run_generic_with_budget(&mut machine, PROBE_CODE, INJECT_BUDGET);
        let results = read_bytes(&machine.bus, PROBE_RESULTS, 0x40);
        assert_eq!(results[0x00], 0xFF, "{name}: AL of 1Ch");
        assert_eq!(results[0x06..0x08], [0xFF, 0xFF], "{name}: AX of 36h");
        assert_eq!(results[0x0E], 0xFF, "{name}: AL of 32h");
        assert_eq!(results[0x0F], 0x05, "{name}: AL of 440Dh");
        assert_eq!(results[0x3F], sector_error, "{name}: carry of INT 25h");
    }
}

#[test]
fn format_writes_the_standard_layout_of_the_inserted_disk() {
    let mut machine = boot_hle_ap();
    insert_arrived_floppy(
        &mut machine,
        0,
        create_test_floppy_with_files(&[(*b"PROBE   TXT", PROBE_CONTENT)]),
    );
    for disk in test_disks() {
        if disk.disk_sectors != disk.layout.sectors_per_track {
            continue;
        }
        let blank = disk.image(&vec![0u8; disk.volume().len()]);
        insert_arrived_floppy(&mut machine, 1, blank);
        run_command(&mut machine, b"CLS\r");
        type_string_long_ap(&mut machine, b"FORMAT B: /Q\r");
        machine.run_for(20_000_000);
        type_string(&mut machine.bus, b"Y");
        run_until_prompt_ap(&mut machine);
        assert!(screen_shows(&machine, "Format complete"), "{}", disk.name);
        run_command(&mut machine, b"COPY A:PROBE.TXT B:\r");

        let volume = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
        let expected = disk.volume();
        assert_eq!(volume[11..25], expected[11..25], "{}: BPB", disk.name);
        let bpb = &disk.layout.bpb;
        let data_start = bpb.first_data_sector() as usize * usize::from(bpb.bytes_per_sector);
        assert_eq!(
            volume[data_start..data_start + PROBE_CONTENT.len()],
            *PROBE_CONTENT,
            "{}: file",
            disk.name
        );
    }
}

#[test]
fn format_rejects_a_disk_without_readable_sectors() {
    let mut machine = boot_hle_ap();
    let unformatted = FloppyImage::from_d88(D88Disk::from_tracks(
        String::new(),
        false,
        D88MediaType::Disk2DD,
        vec![None; 160],
    ));
    insert_arrived_floppy(&mut machine, 1, unformatted);
    run_command(&mut machine, b"FORMAT B:\r");
    assert!(screen_shows(&machine, "Drive not ready or disk unreadable"));
}

/// Offset of the result of a DOS call in the code segment: AX and the carry
/// flag as 00h or FFh.
const CALL_RESULT: u16 = 0x0400;

/// Offset of the first file name of the open file tests in the code segment.
const FIRST_NAME: u16 = 0x0380;

/// Offset of the second file name of the open file tests in the code segment.
const SECOND_NAME: u16 = 0x0390;

/// Offset of the search pattern of the open file tests in the code segment.
const SEARCH_PATTERN: u16 = 0x03A0;

/// Offset of the DTA of the open file tests in the code segment.
const DISK_TRANSFER_AREA: u16 = 0x0480;

/// Offset of the data buffer of the open file tests in the code segment.
const BUFFER: u16 = 0x1000;

/// Registers of a DOS call.
#[derive(Clone, Copy, Default)]
struct Registers {
    ax: u16,
    bx: u16,
    cx: u16,
    dx: u16,
}

/// Runs a software interrupt. Returns AX and true for a clear carry flag.
fn call_interrupt(
    machine: &mut machine_98::Pc9821Ap,
    interrupt: u8,
    registers: Registers,
) -> (u16, bool) {
    let mut code = Vec::new();
    for (opcode, value) in [
        (0xB8, registers.ax),
        (0xBB, registers.bx),
        (0xB9, registers.cx),
        (0xBA, registers.dx),
    ] {
        code.push(opcode); // MOV register, value
        code.extend_from_slice(&value.to_le_bytes());
    }
    let [ax_low, ax_high] = CALL_RESULT.to_le_bytes();
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0xCD, interrupt,                    // INT interrupt
        0x2E, 0xA3, ax_low, ax_high,        // MOV CS:[CALL_RESULT], AX
        0x18, 0xC0,                         // SBB AL, AL
        0x2E, 0xA2, ax_low + 2, ax_high,    // MOV CS:[CALL_RESULT + 2], AL
        0xFA,                               // CLI
        0xF4,                               // HLT
    ]);
    inject_and_run_generic_with_budget(machine, &code, INJECT_BUDGET);
    let result = INJECT_CODE_BASE + u32::from(CALL_RESULT);
    (
        read_word(&machine.bus, result),
        read_byte(&machine.bus, result + 2) == 0,
    )
}

/// Runs INT 21h.
fn dos_call(machine: &mut machine_98::Pc9821Ap, ax: u16, bx: u16, cx: u16, dx: u16) -> (u16, bool) {
    call_interrupt(machine, 0x21, Registers { ax, bx, cx, dx })
}

/// Opens the file with its name at `name` for reads and writes.
fn open_file(machine: &mut machine_98::Pc9821Ap, name: u16) -> u16 {
    let (handle, is_open) = dos_call(machine, 0x3D02, 0, 0, name);
    assert!(is_open, "error {handle:04X}h");
    handle
}

/// Reads `count` bytes from a file to `BUFFER`.
fn read_file(machine: &mut machine_98::Pc9821Ap, handle: u16, count: u16) -> (u16, bool) {
    dos_call(machine, 0x3F00, handle, count, BUFFER)
}

/// Writes `data` to a file.
fn write_file(machine: &mut machine_98::Pc9821Ap, handle: u16, data: &[u8]) -> (u16, bool) {
    write_bytes(&mut machine.bus, INJECT_CODE_BASE + u32::from(BUFFER), data);
    dos_call(machine, 0x4000, handle, data.len() as u16, BUFFER)
}

/// Closes a file.
fn close_file(machine: &mut machine_98::Pc9821Ap, handle: u16) -> (u16, bool) {
    dos_call(machine, 0x3E00, handle, 0, 0)
}

/// Boots a machine with the names of two files on drive B: at `FIRST_NAME`
/// and `SECOND_NAME`.
fn boot_with_file_names(first: usize, second: usize) -> machine_98::Pc9821Ap {
    let mut machine = boot_hle_ap();
    for (offset, text) in [
        (FIRST_NAME, format!("B:\\FILE{first:02}.TXT\0")),
        (SECOND_NAME, format!("B:\\FILE{second:02}.TXT\0")),
        (SEARCH_PATTERN, "B:\\*.*\0".to_string()),
    ] {
        let address = INJECT_CODE_BASE + u32::from(offset);
        write_bytes(&mut machine.bus, address, text.as_bytes());
    }
    machine
}

/// Puts an empty 2HD disk into drive B:, lets DOS use it and puts the first
/// disk back.
fn swap_away_and_back(machine: &mut machine_98::Pc9821Ap) {
    let image = machine.bus.floppy_disk(1).unwrap().clone();
    let other = test_disks()[0];
    insert_arrived_floppy(machine, 1, other.image(&other.volume()));
    dos_call(machine, 0x3600, 0, 0, 2);
    insert_arrived_floppy(machine, 1, image);
}

impl TestDisk {
    /// Returns the content of a file of `volume_with_files` by its directory
    /// entry and its cluster chain. Both FAT copies must agree.
    fn stored_file(&self, volume: &[u8], index: usize) -> Vec<u8> {
        let bpb = &self.layout.bpb;
        let sector_size = usize::from(bpb.bytes_per_sector);
        let cluster_size = sector_size * usize::from(bpb.sectors_per_cluster);
        let fat_size = usize::from(bpb.sectors_per_fat) * sector_size;
        let fat = &volume[sector_size..][..fat_size];
        assert!(
            *fat == volume[sector_size + fat_size..][..fat_size],
            "FAT copies"
        );
        let data = bpb.first_data_sector() as usize * sector_size;
        let root = data - bpb.root_dir_sectors() as usize * sector_size;
        let entry = &volume[root + index * 32..][..32];
        let mut cluster = usize::from(u16::from_le_bytes([entry[26], entry[27]]));
        let size = u32::from_le_bytes(entry[28..32].try_into().unwrap()) as usize;
        let mut content = Vec::new();
        while (2..0xFF7).contains(&cluster) {
            content
                .extend_from_slice(&volume[data + (cluster - 2) * cluster_size..][..cluster_size]);
            let pair = u16::from_le_bytes([fat[cluster * 3 / 2], fat[cluster * 3 / 2 + 1]]);
            cluster = usize::from(pair >> (4 * (cluster % 2)) & 0x0FFF);
        }
        assert_eq!(
            content.len(),
            size.div_ceil(cluster_size) * cluster_size,
            "chain of file {index}"
        );
        content.truncate(size);
        content
    }

    /// Marks the free clusters of a volume except the first `free_clusters`
    /// as used.
    fn fill(&self, volume: &mut [u8], free_clusters: usize) {
        let bpb = &self.layout.bpb;
        let sector_size = usize::from(bpb.bytes_per_sector);
        let fat_size = usize::from(bpb.sectors_per_fat) * sector_size;
        let first_free = FILE_COUNT + 3 + free_clusters;
        for cluster in first_free..bpb.data_cluster_count() as usize + 2 {
            for copy in 0..usize::from(bpb.num_fats) {
                let entry = sector_size + copy * fat_size + cluster * 3 / 2;
                let value = 0x0FFFu16 << (4 * (cluster % 2));
                volume[entry] |= value as u8;
                volume[entry + 1] |= (value >> 8) as u8;
            }
        }
    }
}

#[test]
fn an_open_file_belongs_to_its_disk() {
    let mut machine = boot_with_file_names(19, 19);
    let disks = test_disks();
    let (disk_2hd, disk_720k) = (disks[0], disks[1]);
    let changed_volume = |disk: &TestDisk| {
        let mut volume = disk.volume_with_files();
        let bpb = &disk.layout.bpb;
        let sector_size = usize::from(bpb.bytes_per_sector);
        let root = (bpb.first_data_sector() - bpb.root_dir_sectors()) as usize * sector_size;
        volume[root + 19 * 32..][..4].copy_from_slice(b"ELSE");
        volume
    };
    for (first, second, is_written, returns) in [
        (disk_2hd, disk_2hd, false, false),
        (disk_2hd, disk_2hd, true, false),
        (disk_2hd, disk_720k, false, false),
        (disk_2hd, disk_720k, true, false),
        (disk_720k, disk_2hd, true, false),
        (disk_2hd, disk_2hd, false, true),
        (disk_2hd, disk_2hd, true, true),
        (disk_2hd, disk_720k, true, true),
        (disk_720k, disk_2hd, true, true),
    ] {
        let name = format!(
            "{} to {}, written {is_written}, returns {returns}",
            first.name, second.name
        );
        insert_arrived_floppy(&mut machine, 1, first.image(&first.volume_with_files()));
        let handle = open_file(&mut machine, FIRST_NAME);
        dos_call(&mut machine, 0x1A00, 0, 0, DISK_TRANSFER_AREA);
        assert!(dos_call(&mut machine, 0x4E00, 0, 0, SEARCH_PATTERN).1);
        if is_written {
            assert_eq!(
                write_file(&mut machine, handle, b"new!"),
                (4, true),
                "{name}"
            );
        } else {
            assert_eq!(read_file(&mut machine, handle, 4), (4, true), "{name}");
        }
        let first_image = machine.bus.floppy_disk(1).unwrap().clone();

        let second_volume = changed_volume(&second);
        insert_arrived_floppy(&mut machine, 1, second.image(&second_volume));
        assert!(!read_file(&mut machine, handle, 4).1, "{name}: read");
        let (error, _) = dos_call(&mut machine, 0x5900, 0, 0, 0);
        assert_eq!(error, 0x22, "{name}");
        assert!(!dos_call(&mut machine, 0x4F00, 0, 0, 0).1, "{name}: search");
        assert!(!write_file(&mut machine, handle, b"new!").1, "{name}");

        if returns {
            let second_image = machine.bus.floppy_disk(1).unwrap();
            assert!(second.volume_of(second_image) == second_volume, "{name}");
            insert_arrived_floppy(&mut machine, 1, first_image);
            assert!(dos_call(&mut machine, 0x4F00, 0, 0, 0).1, "{name}: search");
            assert_eq!(read_file(&mut machine, handle, 4), (4, true), "{name}");
            let read_data = read_bytes(&machine.bus, INJECT_CODE_BASE + u32::from(BUFFER), 4);
            assert_eq!(read_data, file_content(19)[4..8], "{name}");
            assert_eq!(
                write_file(&mut machine, handle, b"new!"),
                (4, true),
                "{name}"
            );
            assert!(close_file(&mut machine, handle).1, "{name}: close");
            let mut expected = file_content(19);
            if is_written {
                expected[..4].copy_from_slice(b"new!");
            }
            expected[8..12].copy_from_slice(b"new!");
            let volume = first.volume_of(machine.bus.floppy_disk(1).unwrap());
            assert_eq!(first.stored_file(&volume, 19), expected, "{name}");
        } else {
            let (_, is_closed) = close_file(&mut machine, handle);
            assert_eq!(is_closed, !is_written, "{name}: close");
            let second_image = machine.bus.floppy_disk(1).unwrap();
            assert!(second.volume_of(second_image) == second_volume, "{name}");
        }
        assert_eq!(
            close_file(&mut machine, handle),
            (0x0006, false),
            "{name}: second close"
        );
    }
}

#[test]
fn close_of_an_unchanged_file_writes_nothing() {
    let mut machine = boot_with_file_names(19, 19);
    let disk = test_disks()[0];
    let volume = disk.volume_with_files();
    insert_arrived_floppy(&mut machine, 1, disk.image(&volume));
    let handle = open_file(&mut machine, FIRST_NAME);
    read_file(&mut machine, handle, 4);
    assert!(close_file(&mut machine, handle).1);
    let image = machine.bus.floppy_disk(1).unwrap();
    assert!(disk.volume_of(image) == volume);
}

#[test]
fn a_write_that_does_not_fit_leaves_the_open_file_usable() {
    let mut machine = boot_with_file_names(19, 19);
    for disk in [test_disks()[0], test_disks()[1]] {
        let name = disk.name;
        let bpb = &disk.layout.bpb;
        let cluster_size = usize::from(bpb.bytes_per_sector) * usize::from(bpb.sectors_per_cluster);
        let mut volume = disk.volume_with_files();
        disk.fill(&mut volume, 2);
        insert_arrived_floppy(&mut machine, 1, disk.image(&volume));

        let data: Vec<u8> = (0..4 * cluster_size)
            .map(|index| (index / 7) as u8)
            .collect();
        let handle = open_file(&mut machine, FIRST_NAME);
        let (first, rest) = data.split_at(2 * cluster_size);
        let written = first.len() as u16;
        assert_eq!(
            write_file(&mut machine, handle, first),
            (written, true),
            "{name}"
        );
        assert_eq!(write_file(&mut machine, handle, rest), (0, true), "{name}");
        swap_away_and_back(&mut machine);
        assert_eq!(
            write_file(&mut machine, handle, &rest[..4]),
            (4, true),
            "{name}"
        );
        assert_eq!(write_file(&mut machine, handle, rest), (0, true), "{name}");
        swap_away_and_back(&mut machine);
        assert!(close_file(&mut machine, handle).1, "{name}");

        let volume = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
        let expected = &data[..first.len() + 4];
        assert!(disk.stored_file(&volume, 19) == expected, "{name}");
    }
}

#[test]
fn a_copy_that_does_not_fit_leaves_the_disk_unchanged() {
    let mut machine = boot_hle_ap();
    let source = create_test_floppy_with_files(&[(*b"FILE03  TXT", &[0x5A; 20_000])]);
    insert_arrived_floppy(&mut machine, 0, source);
    let disk = test_disks()[0];
    let mut volume = disk.volume_with_files();
    disk.fill(&mut volume, 5);
    let system_area = disk.layout.bpb.first_data_sector() as usize * 1024;
    for command in [&b"COPY /Y A:FILE03.TXT B:\r"[..], b"XCOPY A:*.* B:\r"] {
        insert_arrived_floppy(&mut machine, 1, disk.image(&volume));
        run_command(&mut machine, b"CLS\r");
        run_command(&mut machine, command);
        assert!(screen_shows(&machine, "Insufficient disk space"));
        let after = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
        assert!(after[..system_area] == volume[..system_area]);
        assert_eq!(disk.stored_file(&after, 3), file_content(3));
    }
}

#[test]
fn an_absolute_write_keeps_the_disk_of_an_open_file() {
    let mut machine = boot_with_file_names(19, 19);
    let disk = test_disks()[0];
    insert_arrived_floppy(&mut machine, 1, disk.image(&disk.volume_with_files()));
    let handle = open_file(&mut machine, FIRST_NAME);
    let free_sector = 1000;
    let write = Registers {
        ax: 1,
        bx: BUFFER,
        cx: 1,
        dx: free_sector,
    };
    assert!(call_interrupt(&mut machine, 0x26, write).1);
    swap_away_and_back(&mut machine);
    assert_eq!(write_file(&mut machine, handle, b"new!"), (4, true));
    assert!(close_file(&mut machine, handle).1);
    let volume = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
    assert_eq!(disk.stored_file(&volume, 19)[..8], *b"new!ent ");
}

#[test]
fn changed_files_and_a_duplicated_handle_survive_a_swap_and_return() {
    let mut machine = boot_with_file_names(3, 19);
    let disk = test_disks()[0];
    insert_arrived_floppy(&mut machine, 1, disk.image(&disk.volume_with_files()));
    let first = open_file(&mut machine, FIRST_NAME);
    let second = open_file(&mut machine, SECOND_NAME);
    let (duplicate, is_duplicated) = dos_call(&mut machine, 0x4500, second, 0, 0);
    assert!(is_duplicated);
    let long = vec![b'x'; 3000];
    assert_eq!(write_file(&mut machine, first, &long), (3000, true));
    assert_eq!(write_file(&mut machine, second, &long), (3000, true));

    swap_away_and_back(&mut machine);
    assert_eq!(write_file(&mut machine, first, b"1st"), (3, true));
    assert_eq!(write_file(&mut machine, duplicate, b"2nd"), (3, true));
    assert!(close_file(&mut machine, second).1);
    swap_away_and_back(&mut machine);
    assert_eq!(write_file(&mut machine, duplicate, b"end"), (3, true));
    for handle in [duplicate, first] {
        assert!(close_file(&mut machine, handle).1);
    }

    let volume = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
    for (index, tail) in [(3, &b"1st"[..]), (19, b"2ndend")] {
        let expected = [&long[..], tail].concat();
        assert!(disk.stored_file(&volume, index) == expected, "file {index}");
    }
}

#[test]
fn a_deleted_file_loses_its_handle_alone() {
    let mut machine = boot_with_file_names(3, 19);
    let disk = test_disks()[0];
    insert_arrived_floppy(&mut machine, 1, disk.image(&disk.volume_with_files()));
    let deleted = open_file(&mut machine, FIRST_NAME);
    let intact = open_file(&mut machine, SECOND_NAME);
    assert!(dos_call(&mut machine, 0x4100, 0, 0, FIRST_NAME).1);
    swap_away_and_back(&mut machine);

    assert!(!write_file(&mut machine, deleted, b"new!").1);
    assert_eq!(write_file(&mut machine, intact, b"new!"), (4, true));
    for handle in [deleted, intact] {
        assert!(close_file(&mut machine, handle).1);
    }
    let volume = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
    assert_eq!(disk.stored_file(&volume, 19)[..4], *b"new!");
}

#[test]
fn an_open_file_of_an_ejected_disk_survives_a_save_state() {
    let mut machine = boot_with_file_names(19, 19);
    let disk = test_disks()[0];
    insert_arrived_floppy(&mut machine, 1, disk.image(&disk.volume_with_files()));
    let handle = open_file(&mut machine, FIRST_NAME);
    assert_eq!(write_file(&mut machine, handle, b"new!"), (4, true));
    let image = machine.bus.floppy_disk(1).unwrap().clone();
    machine.bus.eject_floppy(1);
    machine.run_for(INJECT_BUDGET);
    let saved = machine.capture_state().unwrap();

    machine.restore_state(&saved).unwrap();
    assert!(!write_file(&mut machine, handle, b"lost").1);
    insert_arrived_floppy(&mut machine, 1, image);
    assert_eq!(write_file(&mut machine, handle, b"back"), (4, true));
    assert!(close_file(&mut machine, handle).1);
    let volume = disk.volume_of(machine.bus.floppy_disk(1).unwrap());
    assert_eq!(disk.stored_file(&volume, 19)[..8], *b"new!back");
}

#[test]
fn current_directory_follows_the_disk_in_the_drive() {
    let mut machine = boot_hle_ap();
    let disks = test_disks();
    let (disk_2hd, disk_720k) = (disks[0], disks[1]);
    for (name, other_volume, uses_other, expected) in [
        ("disk without SUB", disk_720k.volume(), true, "B:\\>"),
        (
            "disk with SUB",
            disk_720k.volume_with_files(),
            true,
            "B:\\SUB>",
        ),
        ("unused disk", disk_720k.volume(), false, "B:\\SUB>"),
    ] {
        insert_arrived_floppy(
            &mut machine,
            1,
            disk_2hd.image(&disk_2hd.volume_with_files()),
        );
        run_command(&mut machine, b"CD B:\\SUB\r");
        let image = machine.bus.floppy_disk(1).unwrap().clone();
        insert_arrived_floppy(&mut machine, 1, disk_720k.image(&other_volume));
        if uses_other {
            run_command(&mut machine, b"DIR B:\r");
        } else {
            insert_arrived_floppy(&mut machine, 1, image);
            run_command(&mut machine, b"DIR B:\r");
        }
        run_command(&mut machine, b"B:\r");
        run_command(&mut machine, b"CLS\r");
        let row = find_row_containing(&machine.bus, "B:\\").expect(name);
        let text = text_vram_row_to_string(&machine.bus, row);
        assert_eq!(text.trim_end(), expected, "{name}");
        run_command(&mut machine, b"Z:\r");
    }
}

/// Verifies that a file that the shell writes to a compressed image reaches the host file at the
/// eject and is there after a new insert.
#[test]
fn a_compressed_image_keeps_the_files_of_the_shell() {
    let blank = create_test_floppy().to_bytes();
    let folder = TemporaryFolder::new("dos_compressed_floppy");
    for (compression, ending) in [
        (Compression::Lzip, "lz"),
        (Compression::Gzip, "gz"),
        (Compression::Zstandard, "zst"),
    ] {
        let compressed = compression.compress(&blank).expect("compress the image");
        let path = folder.write_file(format!("disk.d88.{ending}"), &compressed);
        let mut machine = create_hle_machine();
        run_until_prompt_generic(&mut machine);
        insert_floppy_from_path(&mut machine, 0, &path).expect("insert the image");
        machine.run_for(FLOPPY_INSERT_CYCLES);
        run_command(&mut machine, b"COPY A:\\TESTFILE.TXT A:\\COPIED.TXT\r");
        assert_eq!(std::fs::read(&path).expect("read the file"), compressed);

        machine.eject_floppy(0);
        assert_ne!(std::fs::read(&path).expect("read the file"), compressed);
        let written = read_floppy_file(&path).expect("read the image");
        assert!(
            written.bytes.windows(11).any(|name| name == b"COPIED  TXT"),
            "{ending}"
        );

        insert_floppy_from_path(&mut machine, 0, &path).expect("insert the image again");
        machine.run_for(FLOPPY_INSERT_CYCLES);
        run_command(&mut machine, b"CLS\r");
        run_command(&mut machine, b"TYPE A:\\COPIED.TXT\r");
        assert!(
            find_row_containing(&machine.bus, "HELLO WORLD").is_some(),
            "{ending}"
        );
    }
}
