use common::{Bus, CpuMode, MachineModel, NoTrace};
use device::floppy::{
    FloppyImage,
    d88::{
        D88_DELETED_MARK, D88_STATUS_DATA_CRC_ERROR, D88_STATUS_DELETED,
        D88_STATUS_NO_DATA_ADDRESS_MARK,
    },
};
use machine_98::Pc9801Bus;

/// Builds a minimal D88 2HD image with sectors on track 0 (head 0).
fn build_test_d88(sectors: &[(u8, u8, u8, u8, &[u8])], write_protected: bool) -> Vec<u8> {
    const HEADER_SIZE: usize = 0x2B0;
    const SECTOR_HEADER_SIZE: usize = 16;

    let mut image = vec![0u8; HEADER_SIZE];
    image[..4].copy_from_slice(b"TEST");
    if write_protected {
        image[0x1A] = 0x10;
    }
    image[0x1B] = 0x20; // 2HD

    let track_offset = HEADER_SIZE as u32;
    image[0x20..0x24].copy_from_slice(&track_offset.to_le_bytes());

    let mut track_data = Vec::new();
    for &(c, h, r, n, data) in sectors {
        let mut header = [0u8; SECTOR_HEADER_SIZE];
        header[0] = c;
        header[1] = h;
        header[2] = r;
        header[3] = n;
        let sc = sectors.len() as u16;
        header[4..6].copy_from_slice(&sc.to_le_bytes());
        let data_size = data.len() as u16;
        header[0x0E..0x10].copy_from_slice(&data_size.to_le_bytes());
        track_data.extend_from_slice(&header);
        track_data.extend_from_slice(data);
    }

    image.extend_from_slice(&track_data);
    let disk_size = image.len() as u32;
    image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());
    image
}

/// Sets up DMA channel 2 to read from memory at `mem_addr` (memory -> FDC).
fn setup_dma_for_write(bus: &mut Pc9801Bus<NoTrace>, mem_addr: u32, byte_count: u16) {
    let addr_low = (mem_addr & 0xFF) as u8;
    let addr_high = ((mem_addr >> 8) & 0xFF) as u8;
    let page = (mem_addr >> 16) as u8;
    let count = byte_count - 1; // DMA count register = N-1
    let count_low = (count & 0xFF) as u8;
    let count_high = ((count >> 8) & 0xFF) as u8;

    bus.io_write_byte(0x19, 0x00); // Clear flip-flop
    bus.io_write_byte(0x09, addr_low); // Channel 2 address low
    bus.io_write_byte(0x09, addr_high); // Channel 2 address high
    bus.io_write_byte(0x19, 0x00); // Clear flip-flop
    bus.io_write_byte(0x0B, count_low); // Channel 2 count low
    bus.io_write_byte(0x0B, count_high); // Channel 2 count high
    bus.io_write_byte(0x23, page); // Channel 2 page register
    bus.io_write_byte(0x17, 0x4A); // Mode: single, read (mem->dev), increment, ch2
    bus.io_write_byte(0x15, 0x02); // Unmask channel 2
}

/// Issues a WRITE DATA command to the 1MB FDC via port 0x92.
fn issue_write_data(bus: &mut Pc9801Bus<NoTrace>, c: u8, h: u8, r: u8, n: u8, eot: u8) {
    let hd_us = h << 2; // Head in bit 2, drive 0
    bus.io_write_byte(0x92, 0x45); // WRITE DATA: MF=1, cmd=0x05
    bus.io_write_byte(0x92, hd_us);
    bus.io_write_byte(0x92, c);
    bus.io_write_byte(0x92, h);
    bus.io_write_byte(0x92, r);
    bus.io_write_byte(0x92, n);
    bus.io_write_byte(0x92, eot);
    bus.io_write_byte(0x92, 0x1B); // GPL
    bus.io_write_byte(0x92, 0xFF); // DTL
}

/// CPU cycles between two polls of the MSR.
const POLL_STEP_CYCLES: u64 = 100;

/// Upper bound of the polls of one wait: three revolutions at 10 MHz.
const POLL_LIMIT: u64 = 50_000;

/// Advances the bus until the MSR of the 1MB FDC shows the result phase and
/// returns the cycle of the first poll that saw it.
fn wait_for_fdc_result(bus: &mut Pc9801Bus<NoTrace>) -> u64 {
    let mut cycle = bus.current_cycle();
    for _ in 0..POLL_LIMIT {
        if bus.io_read_byte(0x90) & 0xC0 == 0xC0 {
            return cycle;
        }
        cycle += POLL_STEP_CYCLES;
        bus.set_current_cycle(cycle);
    }
    panic!("the FDC did not enter the result phase");
}

/// Reads 7 FDC result bytes from port 0x92.
fn read_fdc_results(bus: &mut Pc9801Bus<NoTrace>) -> [u8; 7] {
    let mut result = [0u8; 7];
    for byte in &mut result {
        *byte = bus.io_read_byte(0x92);
    }
    result
}

/// Issues a SENSE DRIVE STATUS command to the 1MB FDC and returns ST3.
fn issue_sense_drive_status(bus: &mut Pc9801Bus<NoTrace>, drive: u8, head: u8) -> u8 {
    let hd_us = (head << 2) | drive;
    bus.io_write_byte(0x92, 0x04); // Sense Drive Status command
    bus.io_write_byte(0x92, hd_us);
    bus.io_read_byte(0x92) // Read ST3 result
}

#[test]
fn fdc_sense_drive_status_two_side_with_disk() {
    let sector_data = vec![0x55u8; 1024];
    let d88_bytes = build_test_d88(&[(0, 0, 1, 3, &sector_data)], false);
    let disk = FloppyImage::from_d88_bytes(&d88_bytes).expect("floppy image parse failed");

    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, disk, None);

    let st3 = issue_sense_drive_status(&mut bus, 0, 0);

    assert_eq!(st3 & 0x20, 0x20, "ST3 Ready bit should be set");
    assert_eq!(st3 & 0x10, 0x10, "ST3 Track 0 bit should be set");
    assert_eq!(
        st3 & 0x08,
        0x08,
        "ST3 Two-Side bit should be set (required for BIOS 2HD sense)"
    );
}

#[test]
fn fdc_sense_drive_status_two_side_no_disk() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);

    let st3 = issue_sense_drive_status(&mut bus, 0, 0);

    assert_eq!(
        st3 & 0x08,
        0x08,
        "ST3 Two-Side bit should be set even without disk"
    );
    assert_eq!(
        st3 & 0x20,
        0x00,
        "ST3 Ready bit should NOT be set without disk"
    );
}

#[test]
fn fdc_sense_drive_status_after_eject_reinsert() {
    let sector_data = vec![0x55u8; 1024];
    let d88_bytes = build_test_d88(&[(0, 0, 1, 3, &sector_data)], false);
    let disk = FloppyImage::from_d88_bytes(&d88_bytes).expect("floppy image parse failed");

    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, disk, None);

    let st3 = issue_sense_drive_status(&mut bus, 0, 0);
    assert_eq!(st3 & 0x20, 0x20, "should be ready with disk");

    bus.eject_floppy(0);
    let st3 = issue_sense_drive_status(&mut bus, 0, 0);
    assert_eq!(st3 & 0x20, 0x00, "should not be ready after eject");
    assert_eq!(
        st3 & 0x08,
        0x08,
        "two-side should still be set (drive exists)"
    );

    let d88_bytes2 = build_test_d88(&[(0, 0, 1, 3, &vec![0xAAu8; 1024])], false);
    let disk2 = FloppyImage::from_d88_bytes(&d88_bytes2).expect("floppy image parse failed");
    bus.insert_floppy(0, disk2, None);

    let st3 = issue_sense_drive_status(&mut bus, 0, 0);
    assert_eq!(st3 & 0x20, 0x20, "should be ready after reinserting disk");
    assert_eq!(st3 & 0x08, 0x08, "two-side should be set");
}

#[test]
fn fdc_write_data_single_sector() {
    let sector_data = vec![0x55u8; 1024]; // N=3 -> 1024 bytes
    let d88_bytes = build_test_d88(&[(0, 0, 1, 3, &sector_data)], false);
    let disk = FloppyImage::from_d88_bytes(&d88_bytes).expect("floppy image parse failed");

    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, disk, None);

    // Write 0xAA pattern to RAM at physical address 0x10000.
    for i in 0..1024u32 {
        bus.write_byte(0x10000 + i, 0xAA);
    }

    setup_dma_for_write(&mut bus, 0x10000, 1024);
    issue_write_data(&mut bus, 0, 0, 1, 3, 1);

    wait_for_fdc_result(&mut bus);

    let result = read_fdc_results(&mut bus);

    // ST0: normal termination (IC=00).
    assert_eq!(
        result[0] & 0xC0,
        0x00,
        "ST0 should indicate normal termination"
    );
    assert_eq!(result[1], 0x00, "ST1 should be clean");
    assert_eq!(result[2], 0x00, "ST2 should be clean");

    // Verify sector data was overwritten from 0x55 to 0xAA.
    let disk = bus.floppy_disk(0).expect("disk should still be inserted");
    let sector = disk
        .find_sector_near_track_index(0, 0, 0, 1, 3)
        .expect("sector should exist");
    assert!(
        sector.data.iter().all(|&b| b == 0xAA),
        "sector data should be all 0xAA"
    );

    assert!(
        bus.is_floppy_dirty(0),
        "drive 0 should be dirty after write"
    );
}

#[test]
fn fdc_write_data_write_protected() {
    let sector_data = vec![0x55u8; 1024];
    let d88_bytes = build_test_d88(&[(0, 0, 1, 3, &sector_data)], true);
    let disk = FloppyImage::from_d88_bytes(&d88_bytes).expect("floppy image parse failed");

    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, disk, None);

    for i in 0..1024u32 {
        bus.write_byte(0x10000 + i, 0xAA);
    }

    setup_dma_for_write(&mut bus, 0x10000, 1024);
    issue_write_data(&mut bus, 0, 0, 1, 3, 1);
    wait_for_fdc_result(&mut bus);

    let result = read_fdc_results(&mut bus);

    // ST0: abnormal termination (IC=01).
    assert_eq!(
        result[0] & 0xC0,
        0x40,
        "ST0 should indicate abnormal termination"
    );
    // ST1: NW (not writable) bit set.
    assert_eq!(result[1] & 0x02, 0x02, "ST1 should have NW bit set");

    // Sector data should be unchanged.
    let disk = bus.floppy_disk(0).expect("disk should still be inserted");
    let sector = disk
        .find_sector_near_track_index(0, 0, 0, 1, 3)
        .expect("sector should exist");
    assert!(
        sector.data.iter().all(|&b| b == 0x55),
        "sector data should still be all 0x55"
    );
}

#[test]
fn fdc_write_data_no_disk() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);

    for i in 0..1024u32 {
        bus.write_byte(0x10000 + i, 0xAA);
    }

    setup_dma_for_write(&mut bus, 0x10000, 1024);
    issue_write_data(&mut bus, 0, 0, 1, 3, 1);
    wait_for_fdc_result(&mut bus);

    let result = read_fdc_results(&mut bus);

    // ST0: abnormal termination with NOT READY.
    assert_eq!(
        result[0] & 0xC0,
        0x40,
        "ST0 should indicate abnormal termination"
    );
    assert_eq!(
        result[0] & 0x08,
        0x08,
        "ST0 should have NR (not ready) bit set"
    );
}

#[test]
fn fdc_write_data_updates_dirty_flag() {
    let sector_data = vec![0x55u8; 1024];
    let d88_bytes = build_test_d88(&[(0, 0, 1, 3, &sector_data)], false);
    let disk = FloppyImage::from_d88_bytes(&d88_bytes).expect("floppy image parse failed");

    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, disk, None);

    assert!(
        !bus.is_floppy_dirty(0),
        "drive 0 should not be dirty before write"
    );

    for i in 0..1024u32 {
        bus.write_byte(0x10000 + i, 0xAA);
    }

    setup_dma_for_write(&mut bus, 0x10000, 1024);
    issue_write_data(&mut bus, 0, 0, 1, 3, 1);
    wait_for_fdc_result(&mut bus);

    let _result = read_fdc_results(&mut bus);

    assert!(
        bus.is_floppy_dirty(0),
        "drive 0 should be dirty after write"
    );

    // Eject clears the dirty flag (no path, so no file I/O).
    bus.eject_floppy(0);
    assert!(
        !bus.is_floppy_dirty(0),
        "drive 0 should not be dirty after eject"
    );
}

/// Writes sector C=0 H=0 R=1 N=3 of a fresh disk through DMA channel 2 programmed with
/// `dma_addr` and returns the written sector data.
fn write_sector_through_dma(bus: &mut Pc9801Bus<NoTrace>, dma_addr: u32) -> Vec<u8> {
    let sector_data = vec![0x55u8; 1024];
    let d88_bytes = build_test_d88(&[(0, 0, 1, 3, &sector_data)], false);
    let disk = FloppyImage::from_d88_bytes(&d88_bytes).expect("floppy image parse failed");
    bus.insert_floppy(0, disk, None);

    setup_dma_for_write(bus, dma_addr, 1024);
    issue_write_data(bus, 0, 0, 1, 3, 1);
    wait_for_fdc_result(bus);

    let result = read_fdc_results(bus);
    assert_eq!(
        result[0] & 0xC0,
        0x00,
        "ST0 should indicate normal termination"
    );

    bus.floppy_disk(0)
        .expect("disk should still be inserted")
        .find_sector_near_track_index(0, 0, 0, 1, 3)
        .expect("sector should exist")
        .data
        .clone()
}

#[test]
fn fdc_dma_bank_register_drives_a23_a20_on_pc9821ap() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    for i in 0..1024u32 {
        bus.write_byte(0x36000 + i, 0x11);
        bus.write_byte(0xE36000 + i, 0xAA);
    }

    let sector = write_sector_through_dma(&mut bus, 0xE36000);

    assert!(
        sector.iter().all(|&b| b == 0xAA),
        "DMA should read the buffer at 0xE36000"
    );
}

/// Initializes both PICs with the PC-98 vector bases and unmasks every line.
fn initialize_pics(bus: &mut Pc9801Bus<NoTrace>) {
    bus.io_write_byte(0x00, 0x11);
    bus.io_write_byte(0x02, 0x08);
    bus.io_write_byte(0x02, 0x80);
    bus.io_write_byte(0x02, 0x1D);
    bus.io_write_byte(0x02, 0x00);
    bus.io_write_byte(0x08, 0x11);
    bus.io_write_byte(0x0A, 0x10);
    bus.io_write_byte(0x0A, 0x07);
    bus.io_write_byte(0x0A, 0x09);
    bus.io_write_byte(0x0A, 0x00);
}

/// Masks every interrupt line except the cascade and IRQ 11 of the 1MB FDC.
fn unmask_only_fdc_1mb_irq(bus: &mut Pc9801Bus<NoTrace>) {
    bus.io_write_byte(0x02, 0x7F);
    bus.io_write_byte(0x0A, 0xF7);
}

/// Issues SENSE INTERRUPT STATUS on an FDC data port until no drive status is
/// left and returns the ST0 values.
fn drain_fdc_interrupt_statuses(bus: &mut Pc9801Bus<NoTrace>, data_port: u16) -> Vec<u8> {
    let mut statuses = Vec::new();
    loop {
        bus.io_write_byte(data_port, 0x08);
        let st0 = bus.io_read_byte(data_port);
        if st0 == 0x80 {
            return statuses;
        }
        let _pcn = bus.io_read_byte(data_port);
        statuses.push(st0);
    }
}

/// Takes the pending interrupt, issues SENSE INTERRUPT STATUS to the 1MB FDC,
/// ends the interrupt on both PICs and returns the vector and ST0.
fn service_fdc_interrupt(bus: &mut Pc9801Bus<NoTrace>) -> (u8, u8) {
    let vector = bus.acknowledge_irq();
    bus.io_write_byte(0x92, 0x08);
    let st0 = bus.io_read_byte(0x92);
    let _pcn = bus.io_read_byte(0x92);
    bus.io_write_byte(0x08, 0x20);
    bus.io_write_byte(0x00, 0x20);
    (vector, st0)
}

/// Builds a 2HD test disk.
fn test_disk(fill: u8) -> FloppyImage {
    let d88 = build_test_d88(&[(0, 0, 1, 3, &vec![fill; 1024])], false);
    FloppyImage::from_d88_bytes(&d88).expect("floppy image parse failed")
}

#[test]
fn fdc_power_on_mount_reports_no_ready_line_change() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    initialize_pics(&mut bus);
    bus.insert_floppy(0, test_disk(0x55), None);
    bus.set_current_cycle(1000);

    let statuses = drain_fdc_interrupt_statuses(&mut bus, 0x92);
    assert!(
        statuses.iter().all(|&st0| st0 & 0xC0 != 0xC0),
        "the power-on mount reports no ready line change: {statuses:02X?}"
    );
    bus.set_current_cycle(2000);
    assert!(!bus.has_irq());
}

#[test]
fn fdc_disk_swap_reports_not_ready_then_ready_change() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    initialize_pics(&mut bus);
    unmask_only_fdc_1mb_irq(&mut bus);
    bus.insert_floppy(0, test_disk(0x55), None);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);

    bus.eject_floppy(0);
    bus.insert_floppy(0, test_disk(0xAA), None);
    bus.set_current_cycle(2000);
    assert!(bus.has_irq(), "the removal raises the FDC interrupt");
    assert_eq!(service_fdc_interrupt(&mut bus), (0x13, 0xC8));

    bus.set_current_cycle(3000);
    assert!(!bus.has_irq(), "the new disk is not spun up yet");

    let spun_up_cycle = 2000 + u64::from(bus.cpu_clock_hz());
    bus.set_current_cycle(spun_up_cycle);
    bus.set_current_cycle(spun_up_cycle + 1000);
    assert!(
        bus.has_irq(),
        "the spun up disk raises a second FDC interrupt"
    );
    assert_eq!(service_fdc_interrupt(&mut bus), (0x13, 0xC0));

    bus.set_current_cycle(spun_up_cycle + 2000);
    assert!(!bus.has_irq());
}

#[test]
fn fdc_disk_replacement_reports_not_ready_then_ready_change() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    initialize_pics(&mut bus);
    unmask_only_fdc_1mb_irq(&mut bus);
    bus.insert_floppy(0, test_disk(0x55), None);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);

    bus.insert_floppy(0, test_disk(0xAA), None);
    bus.set_current_cycle(2000);
    assert!(bus.has_irq(), "the replaced disk raises the FDC interrupt");
    assert_eq!(service_fdc_interrupt(&mut bus), (0x13, 0xC8));

    bus.set_current_cycle(3000);
    assert!(!bus.has_irq(), "the new disk is not spun up yet");

    let spun_up_cycle = 2000 + u64::from(bus.cpu_clock_hz());
    bus.set_current_cycle(spun_up_cycle);
    bus.set_current_cycle(spun_up_cycle + 1000);
    assert!(
        bus.has_irq(),
        "the spun up disk raises a second FDC interrupt"
    );
    assert_eq!(service_fdc_interrupt(&mut bus), (0x13, 0xC0));

    bus.set_current_cycle(spun_up_cycle + 2000);
    assert!(!bus.has_irq());
}

#[test]
fn fdc_floppy_move_reports_not_ready_on_the_source_then_ready_on_the_target() {
    let bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    let mut machine = machine_98::Pc9821Ap::new(cpu::I386::new(), bus);
    initialize_pics(&mut machine.bus);
    unmask_only_fdc_1mb_irq(&mut machine.bus);
    machine.bus.insert_floppy(1, test_disk(0x55), None);
    machine.bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut machine.bus, 0x92);

    common::Machine::move_floppy(&mut machine, 1, 0).expect("move");
    machine.bus.set_current_cycle(2000);
    assert!(
        machine.bus.has_irq(),
        "the removal from drive 1 raises the FDC interrupt"
    );
    assert_eq!(service_fdc_interrupt(&mut machine.bus), (0x13, 0xC9));
    assert!(!machine.bus.floppy_present(1));

    machine.bus.set_current_cycle(3000);
    assert!(
        !machine.bus.has_irq(),
        "the disk is not spun up in drive 0 yet"
    );
    assert!(!machine.bus.floppy_present(0));

    let spun_up_cycle = 2000 + u64::from(machine.bus.cpu_clock_hz());
    machine.bus.set_current_cycle(spun_up_cycle);
    machine.bus.set_current_cycle(spun_up_cycle + 1000);
    assert!(
        machine.bus.has_irq(),
        "the spun up disk in drive 0 raises a second FDC interrupt"
    );
    assert_eq!(service_fdc_interrupt(&mut machine.bus), (0x13, 0xC0));
    assert!(machine.bus.floppy_present(0));

    machine.bus.set_current_cycle(spun_up_cycle + 2000);
    assert!(!machine.bus.has_irq());
}

#[test]
fn fdc_640k_forced_ready_reports_no_disk_swap() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    initialize_pics(&mut bus);
    bus.io_write_byte(0xBE, 0x00);
    bus.io_write_byte(0xCC, 0x48);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0xCA);

    bus.io_write_byte(0x02, 0x7F);
    bus.io_write_byte(0x0A, 0xFB);

    bus.insert_floppy(0, test_disk(0x55), None);
    run_until_floppy_present(&mut bus, 0);
    let arrival_cycle = bus.current_cycle();
    bus.set_current_cycle(arrival_cycle + 1000);
    assert!(
        !bus.has_irq(),
        "FRY holds RDY active, so the arrival leaves IRQ 10 low"
    );
    assert!(drain_fdc_interrupt_statuses(&mut bus, 0xCA).is_empty());

    bus.eject_floppy(0);
    bus.set_current_cycle(arrival_cycle + 2000);
    assert!(
        !bus.has_irq(),
        "FRY holds RDY active, so the eject leaves IRQ 10 low"
    );
    assert!(drain_fdc_interrupt_statuses(&mut bus, 0xCA).is_empty());
}

/// Largest number of bus events served while a disk is on its way.
const ARRIVAL_EVENT_LIMIT: usize = 100_000;

/// Serves the bus events until the disk in `drive` arrived.
fn run_until_floppy_present(bus: &mut Pc9801Bus<NoTrace>, drive: usize) {
    for _ in 0..ARRIVAL_EVENT_LIMIT {
        if bus.floppy_present(drive) {
            return;
        }
        let next_event = bus.next_event_cycle().expect("the arrival is scheduled");
        bus.set_current_cycle(next_event.max(bus.current_cycle() + 1));
    }
    panic!("the disk in drive {drive} did not arrive");
}

/// Bytes of a sector with size code 3.
const SECTOR_BYTES: usize = 1024;

/// Physical address of the DMA buffer of the timing tests.
const DMA_BUFFER: u32 = 0x20000;

/// Physical address of the blue plane of the graphics VRAM.
const GRAPHICS_VRAM: u32 = 0xA8000;

/// Builds a 2HD disk with eight 1024-byte sectors on cylinder 0 head 0. Every
/// byte of sector R holds R.
fn eight_sector_disk() -> FloppyImage {
    let sectors: Vec<Vec<u8>> = (1..=8u8).map(|record| vec![record; SECTOR_BYTES]).collect();
    let layout: Vec<(u8, u8, u8, u8, &[u8])> = sectors
        .iter()
        .enumerate()
        .map(|(index, data)| (0, 0, index as u8 + 1, 3, data.as_slice()))
        .collect();
    FloppyImage::from_d88_bytes(&build_test_d88(&layout, false)).expect("floppy image parse failed")
}

/// Creates a PC-9801VM bus with the eight sector disk in drive 0.
fn rotational_bus() -> Pc9801Bus<NoTrace> {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, eight_sector_disk(), None);
    bus
}

/// Returns the microseconds of a CPU cycle count.
fn microseconds(bus: &Pc9801Bus<NoTrace>, cycles: u64) -> u64 {
    cycles * 1_000_000 / u64::from(bus.cpu_clock_hz())
}

/// Sets up DMA channel 2 to write to memory at `mem_addr` (FDC -> memory).
fn setup_dma_for_read(bus: &mut Pc9801Bus<NoTrace>, mem_addr: u32, byte_count: u16) {
    let count = byte_count - 1;
    bus.io_write_byte(0x19, 0x00);
    bus.io_write_byte(0x09, mem_addr as u8);
    bus.io_write_byte(0x09, (mem_addr >> 8) as u8);
    bus.io_write_byte(0x19, 0x00);
    bus.io_write_byte(0x0B, count as u8);
    bus.io_write_byte(0x0B, (count >> 8) as u8);
    bus.io_write_byte(0x23, (mem_addr >> 16) as u8);
    bus.io_write_byte(0x17, 0x46);
    bus.io_write_byte(0x15, 0x02);
}

/// Reads the current count of DMA channel 2.
fn read_dma_count(bus: &mut Pc9801Bus<NoTrace>) -> u16 {
    bus.io_write_byte(0x19, 0x00);
    let low = bus.io_read_byte(0x0B);
    let high = bus.io_read_byte(0x0B);
    u16::from_le_bytes([low, high])
}

/// Issues a READ DATA command for cylinder 0 of drive 0.
fn issue_read_data(bus: &mut Pc9801Bus<NoTrace>, head: u8, record: u8, eot: u8) {
    for byte in [0x46, head << 2, 0, head, record, 3, eot, 0x35, 0xFF] {
        bus.io_write_byte(0x92, byte);
    }
}

/// Issues READ ID on drive 0 head 0, waits for the result and returns the
/// cycle of the result and the record.
fn read_id(bus: &mut Pc9801Bus<NoTrace>) -> (u64, u8) {
    bus.io_write_byte(0x92, 0x4A);
    bus.io_write_byte(0x92, 0x00);
    let cycle = wait_for_fdc_result(bus);
    let result = read_fdc_results(bus);
    assert_eq!(result[0] & 0xC0, 0x00, "READ ID terminates normally");
    (cycle, result[5])
}

/// Issues READ ID until the ID of `record` passes and returns its cycle.
fn wait_for_id(bus: &mut Pc9801Bus<NoTrace>, record: u8) -> u64 {
    for _ in 0..16 {
        let (cycle, found) = read_id(bus);
        if found == record {
            return cycle;
        }
    }
    panic!("the ID of record {record} did not pass");
}

#[test]
fn rotational_read_id_follows_the_sector_spacing() {
    let mut bus = rotational_bus();
    let first = wait_for_id(&mut bus, 1);
    let mut previous = first;
    for record in 2..=8 {
        let (cycle, found) = read_id(&mut bus);
        assert_eq!(found, record);
        let spacing = microseconds(&bus, cycle - previous);
        assert!(
            spacing.abs_diff(19_232) <= 20,
            "ID {record} follows after {spacing} us"
        );
        previous = cycle;
    }
    let (cycle, found) = read_id(&mut bus);
    assert_eq!(found, 1);
    let index_gap = microseconds(&bus, cycle - previous);
    assert!(index_gap.abs_diff(32_032) <= 20, "index gap {index_gap} us");
    let revolution = microseconds(&bus, cycle - first);
    assert!(
        revolution.abs_diff(166_666) <= 20,
        "revolution {revolution} us"
    );
}

#[test]
fn rotational_read_data_moves_one_byte_every_16_us() {
    let mut bus = rotational_bus();
    wait_for_id(&mut bus, 1);
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_read_data(&mut bus, 0, 2, 2);

    let initial = read_dma_count(&mut bus);
    let mut cycle = bus.current_cycle();
    let mut first_change = None;
    let last_byte = loop {
        cycle += 10;
        bus.set_current_cycle(cycle);
        let count = read_dma_count(&mut bus);
        if count != initial && first_change.is_none() {
            first_change = Some(cycle);
        }
        if count == 0xFFFF {
            break cycle;
        }
    };
    let first_change = first_change.expect("the count changed");
    let transfer = microseconds(&bus, last_byte - first_change);
    assert!(
        transfer.abs_diff(16_368) <= 2,
        "byte 1 to the last took {transfer} us"
    );

    let result_cycle = wait_for_fdc_result(&mut bus);
    let last_to_result = microseconds(&bus, result_cycle - last_byte);
    let crc_and_completion = 2 * 16 + 24;
    assert!(
        last_to_result.abs_diff(crc_and_completion) <= 8,
        "last byte to the result took {last_to_result} us"
    );
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[..3], [0x00, 0x00, 0x00]);
    assert_eq!(result[3..], [1, 0, 1, 3], "TC at EOT advances the cylinder");
    for offset in 0..SECTOR_BYTES as u32 {
        assert_eq!(bus.read_byte(DMA_BUFFER + offset), 2);
    }
}

#[test]
fn fdc_dma_reaches_the_graphics_vram_page_of_the_access_page_register() {
    let mut bus = rotational_bus();
    setup_dma_for_read(&mut bus, GRAPHICS_VRAM, SECTOR_BYTES as u16);
    bus.io_write_byte(0xA6, 0x01);
    issue_read_data(&mut bus, 0, 2, 2);
    wait_for_fdc_result(&mut bus);
    read_fdc_results(&mut bus);

    assert_eq!(bus.read_byte(GRAPHICS_VRAM), 2);
    bus.io_write_byte(0xA6, 0x00);
    assert_eq!(bus.read_byte(GRAPHICS_VRAM), 0);
}

#[test]
fn rotational_terminal_count_mid_sector_ends_after_the_sector() {
    let mut bus = rotational_bus();
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0xEE);
    }
    let id_cycle = wait_for_id(&mut bus, 1);
    setup_dma_for_read(&mut bus, DMA_BUFFER, 100);
    issue_read_data(&mut bus, 0, 2, 8);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[..3], [0x00, 0x00, 0x00]);
    assert_eq!(result[5], 3, "R advances past the sector of the TC");
    let elapsed = microseconds(&bus, result_cycle - id_cycle);
    assert!(
        elapsed.abs_diff(36_256) <= 50,
        "the command ends after the CRC of sector 2, {elapsed} us after ID 1"
    );
    assert_eq!(bus.read_byte(DMA_BUFFER + 99), 2);
    assert_eq!(bus.read_byte(DMA_BUFFER + 100), 0xEE);
}

#[test]
fn rotational_read_past_eot_ends_with_end_of_cylinder() {
    let mut bus = rotational_bus();
    wait_for_id(&mut bus, 6);
    setup_dma_for_read(&mut bus, DMA_BUFFER, 4 * SECTOR_BYTES as u16);
    issue_read_data(&mut bus, 0, 7, 8);

    wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
    assert_eq!(result[1], 0x80, "ST1 End of Cylinder");
    assert_eq!(result[5], 8, "R stays at EOT");
    assert_eq!(bus.read_byte(DMA_BUFFER + 2 * SECTOR_BYTES as u32 - 1), 8);
}

#[test]
fn rotational_missing_sector_ends_with_no_data_after_two_index_pulses() {
    let mut bus = rotational_bus();
    let id_cycle = wait_for_id(&mut bus, 1);
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_read_data(&mut bus, 0, 9, 9);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
    assert_eq!(result[1], 0x04, "ST1 No Data");
    let elapsed = microseconds(&bus, result_cycle - id_cycle);
    let second_index_after_id_1 = 2 * 166_666 - 158 * 16 - 160;
    assert!(
        elapsed.abs_diff(second_index_after_id_1) <= 200,
        "No Data at the second index pulse, {elapsed} us after ID 1"
    );
}

#[test]
fn rotational_unformatted_track_ends_with_missing_address_mark() {
    let mut bus = rotational_bus();
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    let start = bus.current_cycle();
    issue_read_data(&mut bus, 1, 1, 8);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
    assert_eq!(result[1], 0x01, "ST1 Missing Address Mark");
    assert!(microseconds(&bus, result_cycle - start) > 166_666);
}

#[test]
fn rotational_write_data_stores_the_sector_after_its_id() {
    let mut bus = rotational_bus();
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0xA5);
    }
    let id_cycle = wait_for_id(&mut bus, 1);
    setup_dma_for_write(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_write_data(&mut bus, 0, 0, 2, 3, 2);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[..3], [0x00, 0x00, 0x00]);
    let elapsed = microseconds(&bus, result_cycle - id_cycle);
    assert!(
        elapsed > 36_000 && elapsed < 36_400,
        "{elapsed} us after ID 1"
    );
    let sector = bus
        .floppy_disk(0)
        .expect("disk should still be inserted")
        .find_sector_near_track_index(0, 0, 0, 2, 3)
        .expect("sector should exist");
    assert!(sector.data.iter().all(|&byte| byte == 0xA5));
}

#[test]
fn rotational_msr_shows_the_command_and_result_latencies() {
    let mut bus = rotational_bus();
    let mut cycle = bus.current_cycle();
    let decode = u64::from(bus.cpu_clock_hz()) * 195 / 10_000_000;
    let sense = u64::from(bus.cpu_clock_hz()) * 315 / 10_000_000;
    let invalid = u64::from(bus.cpu_clock_hz()) * 505 / 10_000_000;

    bus.io_write_byte(0x92, 0x04);
    assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0x00, "decoding the opcode");
    cycle += decode + 1;
    bus.set_current_cycle(cycle);
    assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0x80, "RQM after the decode");

    bus.io_write_byte(0x92, 0x00);
    assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0x00, "preparing ST3");
    cycle += sense + 1;
    bus.set_current_cycle(cycle);
    assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0xC0, "ST3 ready");
    bus.io_read_byte(0x92);
    assert_eq!(bus.io_read_byte(0x90) & 0xD0, 0x80, "idle at once");

    bus.io_write_byte(0x92, 0x00);
    cycle += sense + 1;
    bus.set_current_cycle(cycle);
    assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0x00, "invalid command");
    cycle += invalid - sense;
    bus.set_current_cycle(cycle);
    assert_eq!(
        bus.io_read_byte(0x90) & 0xC0,
        0xC0,
        "invalid command result"
    );
    assert_eq!(bus.io_read_byte(0x92), 0x80);

    bus.io_write_byte(0x92, 0x03);
    assert_eq!(bus.io_read_byte(0x90) & 0x80, 0x80, "SPECIFY without delay");
}

#[test]
fn fixed_profile_keeps_the_512_cycle_delays() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    bus.insert_floppy(0, eight_sector_disk(), None);
    initialize_pics(&mut bus);
    unmask_only_fdc_1mb_irq(&mut bus);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    let start = bus.current_cycle();
    issue_read_data(&mut bus, 0, 5, 5);

    bus.set_current_cycle(start + 511);
    assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0x00, "executing");
    bus.set_current_cycle(start + 512);
    assert_eq!(
        bus.io_read_byte(0x90) & 0xC0,
        0xC0,
        "result after 512 cycles"
    );
    assert_eq!(bus.read_byte(DMA_BUFFER + SECTOR_BYTES as u32 - 1), 5);
    bus.set_current_cycle(start + 1023);
    assert!(!bus.has_irq());
    bus.set_current_cycle(start + 1024);
    assert!(bus.has_irq(), "interrupt 512 cycles after the result");
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[..3], [0x00, 0x00, 0x00]);
}

#[test]
fn rotational_non_dma_read_raises_irq_11_for_each_byte() {
    let mut bus = rotational_bus();
    initialize_pics(&mut bus);
    unmask_only_fdc_1mb_irq(&mut bus);
    for byte in [0x03, 0xAF, 0x03] {
        bus.io_write_byte(0x92, byte);
    }
    issue_read_data(&mut bus, 0, 1, 1);

    let mut bytes = Vec::new();
    let mut cycle = bus.current_cycle();
    while bytes.len() < SECTOR_BYTES {
        cycle += 50;
        bus.set_current_cycle(cycle);
        if bus.has_irq() {
            assert_eq!(bus.acknowledge_irq(), 0x13, "IRQ 11 on the slave PIC");
            assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0xC0, "the byte waits");
            bytes.push(bus.io_read_byte(0x92));
            bus.io_write_byte(0x08, 0x20);
            bus.io_write_byte(0x00, 0x20);
        }
    }
    assert!(bytes.iter().all(|&byte| byte == 1));

    wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
    assert_eq!(result[1], 0x80, "ST1 End of Cylinder without TC");
}

#[test]
fn rotational_dma_verify_reads_without_writing_memory() {
    let mut bus = rotational_bus();
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0xEE);
    }
    wait_for_id(&mut bus, 1);
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    bus.io_write_byte(0x17, 0x42);
    issue_read_data(&mut bus, 0, 2, 8);

    wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[..3], [0x00, 0x00, 0x00], "TC of the verify count");
    assert_eq!(result[5], 3);
    assert_eq!(read_dma_count(&mut bus), 0xFFFF);
    for offset in 0..SECTOR_BYTES as u32 {
        assert_eq!(bus.read_byte(DMA_BUFFER + offset), 0xEE);
    }
}

#[test]
fn rotational_dma_verify_write_stores_the_data_latch_byte() {
    let mut bus = rotational_bus();
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0xA5);
    }
    wait_for_id(&mut bus, 1);
    setup_dma_for_write(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    bus.io_write_byte(0x17, 0x42);
    for byte in [0x45, 0x00, 0, 0, 2, 3, 8, 0x1B, 0x5A] {
        bus.io_write_byte(0x92, byte);
    }

    wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[..3], [0x00, 0x00, 0x00], "TC of the verify count");
    assert_eq!(read_dma_count(&mut bus), 0xFFFF);
    let sector = bus
        .floppy_disk(0)
        .expect("disk should still be inserted")
        .find_sector_near_track_index(0, 0, 0, 2, 3)
        .expect("sector should exist");
    assert!(
        sector.data.iter().all(|&byte| byte == 0x5A),
        "the last command byte stays in the data latch"
    );
    for offset in 0..SECTOR_BYTES as u32 {
        assert_eq!(bus.read_byte(DMA_BUFFER + offset), 0xA5);
    }
}

/// Advances the bus until an interrupt is pending and returns the cycle of
/// the first poll that saw it.
fn wait_for_irq(bus: &mut Pc9801Bus<NoTrace>) -> u64 {
    let mut cycle = bus.current_cycle();
    for _ in 0..POLL_LIMIT {
        if bus.has_irq() {
            return cycle;
        }
        cycle += POLL_STEP_CYCLES;
        bus.set_current_cycle(cycle);
    }
    panic!("no interrupt came");
}

/// Creates a PC-9801VM bus with the eight sector disk in drive 0, the PICs
/// set up for the 1MB FDC and no pending drive status.
fn interrupt_ready_rotational_bus() -> Pc9801Bus<NoTrace> {
    let mut bus = rotational_bus();
    initialize_pics(&mut bus);
    unmask_only_fdc_1mb_irq(&mut bus);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);
    bus
}

#[test]
fn rotational_seek_steps_at_the_step_rate() {
    let mut bus = interrupt_ready_rotational_bus();
    for byte in [0x03, 0xBF, 0x02] {
        bus.io_write_byte(0x92, byte);
    }
    let start = bus.current_cycle();
    for byte in [0x0F, 0x00, 10] {
        bus.io_write_byte(0x92, byte);
    }
    let interrupt_cycle = wait_for_irq(&mut bus);
    let interrupt = microseconds(&bus, interrupt_cycle - start);
    let steps = 10 * 5 * 1023;
    assert!(
        (steps..steps + 1100).contains(&interrupt),
        "SEEK of 10 cylinders ends after {interrupt} us"
    );
    let (vector, st0) = service_fdc_interrupt(&mut bus);
    assert_eq!(vector, 0x13);
    assert_eq!(st0, 0x20);
}

#[test]
fn rotational_reset_release_reports_the_ready_drives() {
    for (control, expected) in [(0x18, vec![0xC0]), (0x58, vec![0xC0, 0xC1, 0xC2, 0xC3])] {
        let mut bus = interrupt_ready_rotational_bus();
        bus.io_write_byte(0x94, control | 0x80);
        bus.set_current_cycle(bus.current_cycle() + 100);
        bus.io_write_byte(0x94, control);
        let release = bus.current_cycle();
        let interrupt_cycle = wait_for_irq(&mut bus);
        let interrupt = microseconds(&bus, interrupt_cycle - release);
        assert!(
            (1080..=1090).contains(&interrupt),
            "reset release to interrupt {interrupt} us"
        );
        assert_eq!(drain_fdc_interrupt_statuses(&mut bus, 0x92), expected);
    }
}

#[test]
fn fixed_profile_ends_a_seek_after_5000_cycles() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
    bus.insert_floppy(0, eight_sector_disk(), None);
    initialize_pics(&mut bus);
    unmask_only_fdc_1mb_irq(&mut bus);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);
    let start = bus.current_cycle();
    for byte in [0x0F, 0x00, 40] {
        bus.io_write_byte(0x92, byte);
    }
    bus.set_current_cycle(start + 4999);
    assert!(!bus.has_irq());
    bus.set_current_cycle(start + 5000);
    assert!(bus.has_irq(), "Seek End 5000 cycles after the last byte");
    let (_, st0) = service_fdc_interrupt(&mut bus);
    assert_eq!(st0, 0x20);
}

/// Returns the CPU cycles of a time in microseconds.
fn cycles_of_microseconds(bus: &Pc9801Bus<NoTrace>, microseconds: u64) -> u64 {
    microseconds * u64::from(bus.cpu_clock_hz()) / 1_000_000
}

/// Issues SPECIFY with a step rate, HUT = Fh and HLT = 1 in DMA mode.
fn specify_step_rate(bus: &mut Pc9801Bus<NoTrace>, step_rate: u8) {
    for byte in [0x03, (step_rate << 4) | 0x0F, 0x02] {
        bus.io_write_byte(0x92, byte);
    }
}

/// Issues SEEK of drive 0 to a cylinder, waits for its interrupt and takes
/// the Seek End status.
fn seek_and_sense(bus: &mut Pc9801Bus<NoTrace>, cylinder: u8) {
    for byte in [0x0F, 0x00, cylinder] {
        bus.io_write_byte(0x92, byte);
    }
    wait_for_irq(bus);
    let (_, st0) = service_fdc_interrupt(bus);
    assert_eq!(st0, 0x20);
}

#[test]
fn rotational_seek_end_during_a_command_follows_every_return_to_idle() {
    for case in ["specify", "seek of another drive", "result phase"] {
        let mut bus = interrupt_ready_rotational_bus();
        specify_step_rate(&mut bus, 0x0B);
        let start = bus.current_cycle();
        for byte in [0x0F, 0x00, 10] {
            bus.io_write_byte(0x92, byte);
        }
        let after_seek = start + cycles_of_microseconds(&bus, 60_000);
        match case {
            "specify" => {
                bus.io_write_byte(0x92, 0x03);
                bus.set_current_cycle(after_seek);
                assert!(!bus.has_irq(), "{case}: the Seek End waits");
                bus.io_write_byte(0x92, 0xBF);
                bus.io_write_byte(0x92, 0x02);
            }
            "seek of another drive" => {
                bus.io_write_byte(0x92, 0x0F);
                bus.io_write_byte(0x92, 0x01);
                bus.set_current_cycle(after_seek);
                assert!(!bus.has_irq(), "{case}: the Seek End waits");
                bus.io_write_byte(0x92, 5);
            }
            _ => {
                bus.set_current_cycle(start + cycles_of_microseconds(&bus, 40_000));
                bus.io_write_byte(0x92, 0x4A);
                bus.io_write_byte(0x92, 0x00);
                wait_for_fdc_result(&mut bus);
                assert!(bus.has_irq(), "the READ ID interrupt");
                bus.acknowledge_irq();
                bus.io_write_byte(0x08, 0x20);
                bus.io_write_byte(0x00, 0x20);
                let result = read_fdc_results(&mut bus);
                assert_eq!(result[1], 0x01, "no ID on cylinder 10");
            }
        }
        wait_for_irq(&mut bus);
        let (_, st0) = service_fdc_interrupt(&mut bus);
        assert_eq!(st0, 0x20, "{case}");
    }
}

#[test]
fn rotational_seek_keeps_its_drive_busy_bit_until_sense_interrupt_status() {
    let mut bus = interrupt_ready_rotational_bus();
    specify_step_rate(&mut bus, 0x0B);
    for byte in [0x0F, 0x00, 10] {
        bus.io_write_byte(0x92, byte);
    }
    assert_eq!(bus.io_read_byte(0x90) & 0x0F, 0x01);
    bus.io_write_byte(0x92, 0x04);
    bus.io_write_byte(0x92, 0x00);
    wait_for_fdc_result(&mut bus);
    bus.io_read_byte(0x92);
    assert_eq!(
        bus.io_read_byte(0x90) & 0x0F,
        0x01,
        "after SENSE DRIVE STATUS"
    );
    wait_for_irq(&mut bus);
    assert_eq!(
        bus.io_read_byte(0x90) & 0x0F,
        0x01,
        "until the status is taken"
    );
    let (_, st0) = service_fdc_interrupt(&mut bus);
    assert_eq!(st0, 0x20);
    assert_eq!(bus.io_read_byte(0x90) & 0x0F, 0x00);
}

#[test]
fn rotational_track_0_signal_follows_the_head_after_lost_steps() {
    let mut bus = interrupt_ready_rotational_bus();
    specify_step_rate(&mut bus, 0x0B);
    seek_and_sense(&mut bus, 40);
    specify_step_rate(&mut bus, 0x0F);
    seek_and_sense(&mut bus, 0);
    let rest = bus.current_cycle() + cycles_of_microseconds(&bus, 200_000);
    bus.set_current_cycle(rest);
    let st3 = issue_sense_drive_status(&mut bus, 0, 0);
    assert_eq!(st3 & 0x10, 0x00, "PCN 0 with the head off track 0");
    specify_step_rate(&mut bus, 0x0B);
    for byte in [0x07, 0x00] {
        bus.io_write_byte(0x92, byte);
    }
    wait_for_irq(&mut bus);
    service_fdc_interrupt(&mut bus);
    let st3 = issue_sense_drive_status(&mut bus, 0, 0);
    assert_eq!(st3 & 0x10, 0x10, "track 0 after RECALIBRATE");
}

#[test]
fn rotational_command_on_an_empty_drive_starts_when_a_disk_arrives() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    initialize_pics(&mut bus);
    bus.set_current_cycle(1000);
    bus.io_write_byte(0x94, 0x58);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);
    bus.io_write_byte(0x92, 0x4A);
    bus.io_write_byte(0x92, 0x00);
    let waited = bus.current_cycle() + cycles_of_microseconds(&bus, 1_000_000);
    bus.set_current_cycle(waited);
    assert_eq!(
        bus.io_read_byte(0x90) & 0xC0,
        0x00,
        "READ ID waits for a disk"
    );
    bus.insert_floppy(0, eight_sector_disk(), None);
    wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x00);
    assert!((1..=8).contains(&result[5]));
}

/// Microseconds of one byte cell at 500 kbit/s in MFM.
const CELL_MICROSECONDS: u64 = 16;

/// Cells from one ID address mark to the next on the eight sector disk.
const SECTOR_PITCH_CELLS: u64 = 1202;

/// Cells from an ID address mark to the end of its ID CRC.
const ID_MARK_TO_ID_END_CELLS: u64 = 10;

/// Cells from an ID address mark to the end of its data CRC.
const ID_MARK_TO_CRC_END_CELLS: u64 = 1074;

/// Cells after an MFM ID field in which the controller searches for the
/// data address mark.
const DATA_MARK_SEARCH_CELLS: u64 = 62;

/// Microseconds of one revolution of the FD1155D.
const REVOLUTION_MICROSECONDS: u64 = 166_666;

/// Builds the eight sector disk as D88 bytes with the deleted flag and the
/// status byte of some sectors set. Every byte of sector R holds R.
fn protected_disk(marks: &[(u8, u8, u8)]) -> FloppyImage {
    const SECTOR_HEADER_SIZE: usize = 16;
    const HEADER_SIZE: usize = 0x2B0;
    let sectors: Vec<Vec<u8>> = (1..=8u8).map(|record| vec![record; SECTOR_BYTES]).collect();
    let layout: Vec<(u8, u8, u8, u8, &[u8])> = sectors
        .iter()
        .enumerate()
        .map(|(index, data)| (0, 0, index as u8 + 1, 3, data.as_slice()))
        .collect();
    let mut bytes = build_test_d88(&layout, false);
    for &(record, deleted, status) in marks {
        let header = HEADER_SIZE + usize::from(record - 1) * (SECTOR_HEADER_SIZE + SECTOR_BYTES);
        bytes[header + 7] = deleted;
        bytes[header + 8] = status;
    }
    FloppyImage::from_d88_bytes(&bytes).expect("floppy image parse failed")
}

/// Issues a data command with C=0, H=0, N=3 to drive 0 of the 1MB FDC.
fn issue_data_command(bus: &mut Pc9801Bus<NoTrace>, opcode: u8, record: u8, eot: u8) {
    for byte in [opcode, 0x00, 0, 0, record, 3, eot, 0x35, 0xFF] {
        bus.io_write_byte(0x92, byte);
    }
}

/// Runs a data command on a disk with a deleted sector 4, a data CRC error
/// in sector 2 and no data address mark in sector 3, and returns the
/// result.
fn protected_read(model: MachineModel, opcode: u8, record: u8, eot: u8, dma_bytes: u16) -> [u8; 7] {
    let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
    bus.insert_floppy(
        0,
        protected_disk(&[
            (2, 0x00, D88_STATUS_DATA_CRC_ERROR),
            (3, 0x00, D88_STATUS_NO_DATA_ADDRESS_MARK),
            (4, D88_DELETED_MARK, D88_STATUS_DELETED),
        ]),
        None,
    );
    initialize_pics(&mut bus);
    bus.set_current_cycle(1000);
    drain_fdc_interrupt_statuses(&mut bus, 0x92);
    setup_dma_for_read(&mut bus, DMA_BUFFER, dma_bytes);
    issue_data_command(&mut bus, opcode, record, eot);
    wait_for_fdc_result(&mut bus);
    read_fdc_results(&mut bus)
}

#[test]
fn protected_sectors_read_with_the_statuses_of_a_upd765a() {
    const SECTOR: u16 = SECTOR_BYTES as u16;
    for model in [MachineModel::PC9801VM, MachineModel::PC9821AP] {
        let cases = [
            (0x46, 2, 8, SECTOR, [0x40, 0x20, 0x20, 0, 0, 2, 3]),
            (0x46, 3, 8, SECTOR, [0x40, 0x01, 0x01, 0, 0, 3, 3]),
            (0x46, 4, 8, SECTOR, [0x00, 0x00, 0x40, 0, 0, 4, 3]),
            (0x66, 4, 8, SECTOR, [0x00, 0x00, 0x40, 0, 0, 6, 3]),
            (0x66, 4, 4, SECTOR, [0x40, 0x80, 0x40, 0, 0, 4, 3]),
            (0x4C, 4, 4, SECTOR, [0x00, 0x00, 0x00, 1, 0, 1, 3]),
            (0x4C, 5, 8, SECTOR, [0x00, 0x00, 0x40, 0, 0, 5, 3]),
        ];
        for (opcode, record, eot, dma_bytes, expected) in cases {
            assert_eq!(
                protected_read(model, opcode, record, eot, dma_bytes),
                expected,
                "{model:?} opcode {opcode:#04X} R={record}"
            );
        }
    }
}

#[test]
fn rotational_data_crc_error_transfers_the_sector_and_ends_after_its_crc() {
    let mut bus = rotational_bus();
    bus.insert_floppy(
        0,
        protected_disk(&[(2, 0x00, D88_STATUS_DATA_CRC_ERROR)]),
        None,
    );
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0xEE);
    }
    let id_cycle = wait_for_id(&mut bus, 1);
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_read_data(&mut bus, 0, 2, 8);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result, [0x40, 0x20, 0x20, 0, 0, 2, 3]);
    for offset in 0..SECTOR_BYTES as u32 {
        assert_eq!(bus.read_byte(DMA_BUFFER + offset), 2);
    }
    let elapsed = microseconds(&bus, result_cycle - id_cycle);
    let id_1_end_to_crc_2_end = (SECTOR_PITCH_CELLS + ID_MARK_TO_CRC_END_CELLS
        - ID_MARK_TO_ID_END_CELLS)
        * CELL_MICROSECONDS;
    assert!(
        elapsed.abs_diff(id_1_end_to_crc_2_end) <= 50,
        "Data Error after the CRC of sector 2, {elapsed} us after ID 1"
    );
}

#[test]
fn rotational_missing_data_mark_ends_after_the_search_window() {
    let mut bus = rotational_bus();
    bus.insert_floppy(
        0,
        protected_disk(&[(3, 0x00, D88_STATUS_NO_DATA_ADDRESS_MARK)]),
        None,
    );
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0xEE);
    }
    let id_cycle = wait_for_id(&mut bus, 2);
    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_read_data(&mut bus, 0, 3, 8);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result, [0x40, 0x01, 0x01, 0, 0, 3, 3]);
    assert_eq!(bus.read_byte(DMA_BUFFER), 0xEE, "no byte transferred");
    let elapsed = microseconds(&bus, result_cycle - id_cycle);
    let id_2_end_to_search_end = (SECTOR_PITCH_CELLS + DATA_MARK_SEARCH_CELLS) * CELL_MICROSECONDS;
    assert!(
        elapsed.abs_diff(id_2_end_to_search_end) <= 50,
        "Missing Address Mark 62 bytes after ID 3, {elapsed} us after ID 2"
    );
}

#[test]
fn rotational_write_deleted_data_stores_a_deleted_mark() {
    let mut bus = rotational_bus();
    for offset in 0..SECTOR_BYTES as u32 {
        bus.write_byte(DMA_BUFFER + offset, 0x6D);
    }
    wait_for_id(&mut bus, 5);
    setup_dma_for_write(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_data_command(&mut bus, 0x49, 6, 8);
    wait_for_fdc_result(&mut bus);
    assert_eq!(read_fdc_results(&mut bus), [0x00, 0x00, 0x00, 0, 0, 7, 3]);
    let sector = bus
        .floppy_disk(0)
        .expect("disk should still be inserted")
        .find_sector_near_track_index(0, 0, 0, 6, 3)
        .expect("sector should exist");
    assert_eq!(sector.deleted, D88_DELETED_MARK);
    assert_eq!(sector.status, D88_STATUS_DELETED);
    assert!(sector.data.iter().all(|&byte| byte == 0x6D));

    setup_dma_for_read(&mut bus, DMA_BUFFER, SECTOR_BYTES as u16);
    issue_read_data(&mut bus, 0, 6, 8);
    wait_for_fdc_result(&mut bus);
    assert_eq!(read_fdc_results(&mut bus), [0x00, 0x00, 0x40, 0, 0, 6, 3]);
}

#[test]
fn rotational_read_diagnostic_reads_the_track_from_the_index() {
    const TRACK_BYTES: u16 = 8 * SECTOR_BYTES as u16;
    let mut bus = rotational_bus();
    let id_cycle = wait_for_id(&mut bus, 1);
    setup_dma_for_read(&mut bus, DMA_BUFFER, TRACK_BYTES);
    issue_data_command(&mut bus, 0x42, 1, 8);

    let result_cycle = wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result, [0x00, 0x00, 0x00, 1, 0, 1, 3], "TC after sector 8");
    for offset in 0..u32::from(TRACK_BYTES) {
        let record = (offset / SECTOR_BYTES as u32 + 1) as u8;
        assert_eq!(bus.read_byte(DMA_BUFFER + offset), record);
    }
    let elapsed = microseconds(&bus, result_cycle - id_cycle);
    let next_revolution_crc_8_end = REVOLUTION_MICROSECONDS
        + (7 * SECTOR_PITCH_CELLS + ID_MARK_TO_CRC_END_CELLS - ID_MARK_TO_ID_END_CELLS)
            * CELL_MICROSECONDS;
    assert!(
        elapsed.abs_diff(next_revolution_crc_8_end) <= 60,
        "the track from the next index ends {elapsed} us after ID 1"
    );
}

#[test]
fn rotational_read_diagnostic_sets_no_data_on_a_foreign_id() {
    let mut bus = rotational_bus();
    setup_dma_for_read(&mut bus, DMA_BUFFER, 2 * SECTOR_BYTES as u16);
    issue_data_command(&mut bus, 0x42, 2, 8);
    wait_for_fdc_result(&mut bus);
    let result = read_fdc_results(&mut bus);
    assert_eq!(result, [0x00, 0x04, 0x00, 0, 0, 4, 3]);
    assert_eq!(bus.read_byte(DMA_BUFFER), 1, "sector 1 after the index");
    assert_eq!(bus.read_byte(DMA_BUFFER + SECTOR_BYTES as u32), 2);
}
