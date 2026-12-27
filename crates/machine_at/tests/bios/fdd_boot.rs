//! Floppy boot: a raw 1.44 MB image with a CLI;HLT boot sector boots to halt
//! on both AT models with no ROM files present. INT 19h uses the parameter table
//! of the ROM and rejects an all-zero boot sector.

use common::{Bus, Cpu};
use device::floppy::FloppyImage;
use machine_at::AtMachine;

use super::{
    BOOT_SECTOR_ADDRESS, FLOPPY_1440K_SIZE, HALT_BOOT_CODE, create_machine_dx50,
    create_machine_dx66, inject_and_run, make_halt_boot_floppy, make_halt_boot_hdd,
    read_ivt_vector, read_ram_u8, write_bytes,
};

/// IVT address of INT 1Eh, the diskette parameter table.
const PARAMETER_TABLE_VECTOR: u32 = 0x1E * 4;
/// Parameter table with the size code of 1024-byte sectors.
const PARAMETER_TABLE_1024_BYTES: [u8; 11] = [
    0xDF, 0x02, 0x25, 0x03, 0x08, 0x35, 0xFF, 0x74, 0xF6, 0x0F, 0x08,
];
/// INT 19h.
const BOOTSTRAP_CODE: [u8; 2] = [0xCD, 0x19];
/// BIOS data area: status of the last diskette operation.
const BDA_FLOPPY_STATUS: u32 = 0x441;
/// Text VRAM of the mode 03h screen.
const TEXT_VRAM: u32 = 0xB8000;

fn boot_floppy_to_halt(mut machine: AtMachine<common::NoTrace>) {
    machine
        .bus
        .insert_floppy(0, make_halt_boot_floppy(), None)
        .expect("insert boot floppy");

    let _cycles = boot_to_halt!(machine);

    for (index, &byte) in HALT_BOOT_CODE.iter().enumerate() {
        assert_eq!(
            read_ram_u8(&machine, BOOT_SECTOR_ADDRESS + index as u32),
            byte,
            "boot sector byte {index} at 0x7C00"
        );
    }
    assert_eq!(machine.cpu.dx() & 0x00FF, 0x0000, "DL is the floppy drive");
    assert_eq!(
        machine.cpu.sp(),
        0x7C00,
        "boot sector entered with SP 0x7C00"
    );
    assert_eq!(machine.cpu.ss(), 0x0000, "boot sector entered with SS 0");
}

#[test]
fn fdd_boot_halts_dx50() {
    boot_floppy_to_halt(create_machine_dx50());
}

#[test]
fn fdd_boot_halts_dx66() {
    boot_floppy_to_halt(create_machine_dx66());
}

/// The bootstrap reads the boot sector with the parameter table of the ROM. The
/// second table lies in the target of the boot sector.
#[test]
fn int19h_boots_the_floppy_with_a_guest_parameter_table() {
    for table in [0x7000, BOOT_SECTOR_ADDRESS + 0x10] {
        let mut machine = create_machine_dx50();
        machine
            .bus
            .insert_floppy(0, make_halt_boot_floppy(), None)
            .expect("insert boot floppy");
        let _cycles = boot_to_halt!(machine);
        let rom_table = read_ivt_vector(&machine, 0x1E);

        write_bytes(&mut machine, BOOT_SECTOR_ADDRESS, &[0; 2]);
        write_bytes(&mut machine, table, &PARAMETER_TABLE_1024_BYTES);
        write_bytes(&mut machine, PARAMETER_TABLE_VECTOR, &table.to_le_bytes());
        inject_and_run(&mut machine, &BOOTSTRAP_CODE, &[], 0);
        let _cycles = boot_to_halt!(machine);

        let boot_sector = [0, 1].map(|index| read_ram_u8(&machine, BOOT_SECTOR_ADDRESS + index));
        assert_eq!(boot_sector, HALT_BOOT_CODE, "table at {table:05X}h");
        assert_eq!(machine.cpu.cs(), 0x0000, "table at {table:05X}h");
        assert_eq!(machine.cpu.dx() & 0x00FF, 0x0000, "table at {table:05X}h");
        assert_eq!(read_ivt_vector(&machine, 0x1E), rom_table);
    }
}

/// A floppy without a boot sector gives way to the hard disk. Without a hard disk
/// the machine halts with the failure message. The read of the sector succeeds.
#[test]
fn an_all_zero_boot_sector_is_rejected() {
    let machine_with_blank_floppy = || {
        let blank = FloppyImage::from_img_bytes(&vec![0; FLOPPY_1440K_SIZE]).expect("blank floppy");
        let mut machine = create_machine_dx50();
        machine
            .bus
            .insert_floppy(0, blank, None)
            .expect("insert blank floppy");
        machine
    };

    let mut machine = machine_with_blank_floppy();
    machine
        .bus
        .insert_hdd(0, make_halt_boot_hdd(), None)
        .expect("insert boot hard disk");
    let _cycles = boot_to_halt!(machine);
    assert_eq!(machine.cpu.cs(), 0x0000, "the boot sector runs");
    assert_eq!(machine.cpu.dx() & 0x00FF, 0x0080, "DL is the hard disk");
    assert_eq!(read_ram_u8(&machine, BDA_FLOPPY_STATUS), 0x00, "40:41");

    let mut machine = machine_with_blank_floppy();
    let _cycles = boot_to_halt!(machine);
    assert_eq!(machine.cpu.cs(), 0xF000, "the halt loop of the ROM runs");
    assert_eq!(read_ram_u8(&machine, BDA_FLOPPY_STATUS), 0x00, "40:41");
    for (index, &character) in b"No bootable media.".iter().enumerate() {
        let address = TEXT_VRAM + index as u32 * 2;
        assert_eq!(machine.bus.read_byte(address), character, "message");
    }
}
