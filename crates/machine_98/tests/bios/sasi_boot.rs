use super::{
    create_machine_f_hdd, create_machine_ra_hdd, create_machine_vm_empty_hdd,
    create_machine_vm_hdd, create_machine_vx_hdd, read_ram_u16,
};

const BDA_DISK_EQUIP: usize = 0x055C;
const BDA_F2HD_MODE: usize = 0x0493;
const BDA_BOOT_DEVICE: usize = 0x0584;

#[test]
fn sasi_initialization_f() {
    let mut machine = create_machine_f_hdd();
    let _cycles = boot_to_halt_hdd!(machine);
    let state = machine.inspection_state();

    let disk_equip = read_ram_u16(&state.memory.ram, BDA_DISK_EQUIP);
    assert_eq!(
        disk_equip, 0x3103,
        "DISK_EQUIP should have SASI drive 0 and the FDD drives of both interfaces (got {disk_equip:#06X})"
    );
    assert_eq!(
        state.memory.ram[BDA_BOOT_DEVICE], 0x80,
        "BOOT_DEVICE should be 0x80 for SASI-0"
    );
    assert_eq!(state.memory.ram[BDA_F2HD_MODE], 0xFF, "F2HD_MODE");
    assert_eq!(state.memory.ram[0x1FC00], 0xFA, "Boot sector byte 0 (CLI)");
    assert_eq!(state.memory.ram[0x1FC01], 0xF4, "Boot sector byte 1 (HLT)");
}

#[test]
fn sasi_initialization_vm() {
    let mut machine = create_machine_vm_hdd();
    let _cycles = boot_to_halt_hdd!(machine);
    let state = machine.inspection_state();

    let disk_equip = read_ram_u16(&state.memory.ram, BDA_DISK_EQUIP);
    assert_eq!(
        disk_equip, 0x0103,
        "DISK_EQUIP should have SASI drive 0 + 2 FDD drives (got {disk_equip:#06X})"
    );
    assert_eq!(
        state.memory.ram[BDA_BOOT_DEVICE], 0x80,
        "BOOT_DEVICE should be 0x80 for SASI-0"
    );
    assert_eq!(state.memory.ram[BDA_F2HD_MODE], 0xFF, "F2HD_MODE");
    assert_eq!(state.memory.ram[0x1FC00], 0xFA, "Boot sector byte 0 (CLI)");
    assert_eq!(state.memory.ram[0x1FC01], 0xF4, "Boot sector byte 1 (HLT)");
}

#[test]
fn sasi_initialization_vx() {
    let mut machine = create_machine_vx_hdd();
    let _cycles = boot_to_halt_hdd!(machine);
    let state = machine.inspection_state();

    let disk_equip = read_ram_u16(&state.memory.ram, BDA_DISK_EQUIP);
    assert_eq!(
        disk_equip, 0x0103,
        "DISK_EQUIP should have SASI drive 0 + 2 FDD drives (got {disk_equip:#06X})"
    );
    assert_eq!(
        state.memory.ram[BDA_BOOT_DEVICE], 0x80,
        "BOOT_DEVICE should be 0x80 for SASI-0"
    );
    assert_eq!(state.memory.ram[BDA_F2HD_MODE], 0xFF, "F2HD_MODE");
    assert_eq!(state.memory.ram[0x1FC00], 0xFA, "Boot sector byte 0 (CLI)");
    assert_eq!(state.memory.ram[0x1FC01], 0xF4, "Boot sector byte 1 (HLT)");
}

#[test]
fn sasi_initialization_ra() {
    let mut machine = create_machine_ra_hdd();
    let _cycles = boot_to_halt_hdd!(machine);
    let state = machine.inspection_state();

    let disk_equip = read_ram_u16(&state.memory.ram, BDA_DISK_EQUIP);
    assert_eq!(
        disk_equip, 0x0103,
        "DISK_EQUIP should have SASI drive 0 + 2 FDD drives (got {disk_equip:#06X})"
    );
    assert_eq!(
        state.memory.ram[BDA_BOOT_DEVICE], 0x80,
        "BOOT_DEVICE should be 0x80 for SASI-0"
    );
    assert_eq!(state.memory.ram[BDA_F2HD_MODE], 0xFF, "F2HD_MODE");
    assert_eq!(state.memory.ram[0x1FC00], 0xFA, "Boot sector byte 0 (CLI)");
    assert_eq!(state.memory.ram[0x1FC01], 0xF4, "Boot sector byte 1 (HLT)");
}

#[test]
fn sasi_empty_boot_sector_falls_through_to_fdd() {
    let mut machine = create_machine_vm_empty_hdd();
    let _cycles = boot_to_halt!(machine);
    let state = machine.inspection_state();
    assert_eq!(
        state.memory.ram[BDA_BOOT_DEVICE], 0x90,
        "BOOT_DEVICE should be 0x90 for FDD-0 (got {:#04X})",
        state.memory.ram[BDA_BOOT_DEVICE]
    );
    assert_eq!(state.memory.ram[0x1FC00], 0xFA, "Boot sector byte 0 (CLI)");
    assert_eq!(state.memory.ram[0x1FC01], 0xF4, "Boot sector byte 1 (HLT)");
}
