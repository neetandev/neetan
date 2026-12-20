//! Bus tests of the MPU-PC98II interrupt request on IRQ 3.

use common::{Bus, CpuMode, MachineModel, NoTrace};
use machine_98::Pc9801Bus;

const MPU_DATA: u16 = 0xE0D0;
const MPU_COMMAND: u16 = 0xE0D2;

/// MPU-401 acknowledge byte.
const ACK: u8 = 0xFE;
/// Data request of track 1.
const REQUEST_TRACK_1: u8 = 0xF0;
/// Clock cycles that hold more than one internal clock of the MPU.
const CYCLES_OF_ONE_MPU_CLOCK: u64 = 1_000_000;

/// Initializes the master PIC and unmasks IRQ 3 only.
fn initialize_pic_for_mpu(bus: &mut Pc9801Bus<NoTrace>) {
    bus.io_write_byte(0x00, 0x11);
    bus.io_write_byte(0x02, 0x08);
    bus.io_write_byte(0x02, 0x80);
    bus.io_write_byte(0x02, 0x1D);
    bus.io_write_byte(0x02, !0x08);
}

/// Sends a command and reads its acknowledge.
fn send_command(bus: &mut Pc9801Bus<NoTrace>, command: u8) {
    bus.io_write_byte(MPU_COMMAND, command);
    assert_eq!(bus.io_read_byte(MPU_DATA), ACK);
}

#[test]
fn mpu401_interrupt_request_survives_data_writes() {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::High, 48000);
    initialize_pic_for_mpu(&mut bus);
    send_command(&mut bus, 0xEC); // Active tracks
    bus.io_write_byte(MPU_DATA, 0x01);
    send_command(&mut bus, 0x0A); // Start play
    send_command(&mut bus, 0xD0); // Want to send data on track 1
    assert!(!bus.has_irq());

    bus.set_current_cycle(CYCLES_OF_ONE_MPU_CLOCK);
    assert!(bus.has_irq(), "the track request raises IRQ 3");

    for byte in [0x90, 0x3C, 0x7F] {
        bus.io_write_byte(MPU_DATA, byte);
        assert!(bus.has_irq(), "a data write keeps the request");
    }

    assert_eq!(bus.io_read_byte(MPU_DATA), REQUEST_TRACK_1);
    assert!(!bus.has_irq(), "the data read ends the request");
}
