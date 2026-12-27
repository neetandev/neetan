//! INT 12h (640K FDC) and INT 13h (1MB FDC) result-drain interrupts.

use common::Cpu;

use super::super::Pc9801Bus;
use crate::TraceSink;

/// Number of the 1 MB interface.
const INTERFACE_1MB: u8 = 0;

/// Number of the 640 KB interface.
pub(super) const INTERFACE_640K: u8 = 1;

/// Work area address of the results of the 1 MB interface.
pub(super) const RESULTS_1MB: usize = 0x0564;

/// Bytes of the results of one unit of the 1 MB interface.
pub(super) const RESULTS_1MB_STRIDE: usize = 8;

/// Work area address of the data command results of the 640 KB interface.
pub(super) const DATA_RESULTS_640K: usize = 0x05D0;

/// Work area address of the seek results of the 640 KB interface.
pub(super) const SEEK_RESULTS_640K: usize = 0x05D8;

/// Bytes of the seek results of one unit of the 640 KB interface.
pub(super) const SEEK_RESULTS_640K_STRIDE: usize = 2;

/// Work area address of the interrupt flags of the 1 MB interface.
pub(super) const FLAGS_1MB: usize = 0x055E;

/// Work area address of the interrupt flags of the 640 KB interface.
pub(super) const FLAGS_640K: usize = 0x055F;

/// FDC command that returns a drive status.
const SENSE_INTERRUPT_STATUS: u8 = 0x08;

/// MSR bit of a command in progress.
const MSR_BUSY: u8 = 0x10;

/// MSR bits of the data register transfer.
const MSR_TRANSFER: u8 = 0xC0;

/// MSR transfer bits of an FDC that takes a byte.
const MSR_TAKES_BYTE: u8 = 0x80;

/// MSR bits of an FDC that gives a result byte.
const MSR_GIVES_RESULT: u8 = 0xD0;

/// ST0 of an FDC without a drive status.
const ST0_INVALID_COMMAND: u8 = 0x80;

/// ST0 bit of a ready line report.
pub(super) const ST0_READY_REPORT: u8 = 0x80;

/// ST0 bit of a completed seek.
pub(super) const ST0_SEEK_END: u8 = 0x20;

/// ST0 bits of the unit number.
const ST0_UNIT: u8 = 0x03;

/// Status that the interrupt handler takes from an FDC.
struct FdcStatus {
    /// First result byte.
    st0: u8,
    /// Whether the status reports a change of a ready line.
    is_ready_report: bool,
}

impl<T: TraceSink> Pc9801Bus<T> {
    pub(in crate::bus) fn hle_int12h(&mut self, _cpu: &mut impl Cpu) {
        if self.drain_fdc_640k_statuses() && self.memory.state.ram[0x05D7] > 0 {
            self.memory.state.ram[0x05D7] -= 1;
        }
    }

    pub(in crate::bus) fn hle_int13h(&mut self, _cpu: &mut impl Cpu) {
        self.drain_fdc_1mb_statuses();

        // Motor-off timer: decrement counter, mark drives for motor-off at zero.
        if self.memory.state.ram[0x0480] & 0x10 != 0 && self.memory.state.ram[0x0485] > 0 {
            self.memory.state.ram[0x0485] -= 1;
            if self.memory.state.ram[0x0485] == 0 {
                self.memory.state.ram[0x05A4] |= 0x0F;
            }
        }
    }

    /// Takes every pending drive status of the 640 KB FDC with SENSE INTERRUPT
    /// STATUS and stores it in the disk result area. A seek or ready line
    /// status goes to the seek results of its unit. Returns whether the FDC
    /// answered that no status is left.
    pub(super) fn drain_fdc_640k_statuses(&mut self) -> bool {
        while let Some(status) = self.next_fdc_status(INTERFACE_640K) {
            if status.st0 == ST0_INVALID_COMMAND {
                return true;
            }
            let unit = usize::from(status.st0 & ST0_UNIT);
            let results = if status.st0 & (ST0_READY_REPORT | ST0_SEEK_END) != 0 {
                SEEK_RESULTS_640K + unit * SEEK_RESULTS_640K_STRIDE
            } else {
                DATA_RESULTS_640K
            };
            self.store_fdc_status(INTERFACE_640K, &status, results, FLAGS_640K, 0x10 << unit);
        }
        false
    }

    /// Takes every pending drive status of the 1 MB FDC with SENSE INTERRUPT
    /// STATUS and stores it in the disk result area of its drive.
    pub(super) fn drain_fdc_1mb_statuses(&mut self) {
        while let Some(status) = self.next_fdc_status(INTERFACE_1MB) {
            if status.st0 == ST0_INVALID_COMMAND {
                break;
            }
            let unit = usize::from(status.st0 & ST0_UNIT);
            let results = RESULTS_1MB + unit * RESULTS_1MB_STRIDE;
            self.store_fdc_status(INTERFACE_1MB, &status, results, FLAGS_1MB, 0x01 << unit);
        }
    }

    /// Reads ST0 of the next status of an FDC. An idle FDC first gets SENSE
    /// INTERRUPT STATUS. Returns `None` when the FDC gives no result.
    fn next_fdc_status(&mut self, interface: u8) -> Option<FdcStatus> {
        let main_status = self.floppy.interface_fdc_mut(interface).read_status();
        let ends_command = main_status & MSR_BUSY != 0;
        if !ends_command {
            if main_status & MSR_TRANSFER != MSR_TAKES_BYTE {
                return None;
            }
            self.write_fdc_data(interface, SENSE_INTERRUPT_STATUS);
        }
        let st0 = self.next_fdc_result(interface)?;
        Some(FdcStatus {
            st0,
            is_ready_report: !ends_command && st0 & ST0_READY_REPORT != 0,
        })
    }

    /// Reads the next result byte of an FDC, or returns `None` after the last
    /// one.
    fn next_fdc_result(&mut self, interface: u8) -> Option<u8> {
        let status = self.floppy.interface_fdc_mut(interface).read_status();
        (status & MSR_GIVES_RESULT == MSR_GIVES_RESULT).then(|| self.read_fdc_data(interface))
    }

    /// Stores ST0 and the other result bytes of a status at `results` and sets
    /// the interrupt flag of the unit. A ready line report sets no flag. It is
    /// dropped while the flag of the unit is set, and the results of the unit
    /// keep their values.
    fn store_fdc_status(
        &mut self,
        interface: u8,
        status: &FdcStatus,
        results: usize,
        flags: usize,
        unit_flag: u8,
    ) {
        let dropped = status.is_ready_report && self.memory.state.ram[flags] & unit_flag != 0;
        let mut address = results;
        let mut result = Some(status.st0);
        while let Some(value) = result {
            if !dropped {
                self.memory.state.ram[address] = value;
                address += 1;
            }
            result = self.next_fdc_result(interface);
        }
        if !status.is_ready_report {
            self.memory.state.ram[flags] |= unit_flag;
        }
    }
}

#[cfg(test)]
mod tests {
    use common::{CpuMode, MachineModel, NoTrace};
    use device::floppy::{D88Disk, D88MediaType, FloppyImage};

    use super::*;

    #[test]
    fn a_ready_line_report_sets_no_flag_and_keeps_the_results_of_a_flagged_unit() {
        for (is_1mb, results, flags, unit_flag) in [
            (true, RESULTS_1MB, FLAGS_1MB, 0x01),
            (false, SEEK_RESULTS_640K, FLAGS_640K, 0x10),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48_000);
            bus.select_floppy_interface_mode(is_1mb);
            bus.write_fdc_control(1, 0x28);
            bus.write_fdc_control(0, 0x18);
            let disk = D88Disk::from_tracks(String::new(), false, D88MediaType::Disk2HD, vec![]);
            bus.insert_floppy(0, FloppyImage::from_d88(disk), None);
            bus.current_cycle = 1_000;
            bus.eject_floppy(0);
            bus.drain_fdc_1mb_statuses();
            bus.drain_fdc_640k_statuses();
            assert_eq!(bus.memory.state.ram[results], 0xC8);
            assert_eq!(bus.memory.state.ram[flags], 0x00);

            bus.memory.state.ram[results] = 0x20;
            bus.memory.state.ram[flags] = unit_flag;
            bus.floppy
                .interface_fdc_mut(u8::from(!is_1mb))
                .signal_ready_line_change(0, true);
            bus.drain_fdc_1mb_statuses();
            bus.drain_fdc_640k_statuses();
            assert_eq!(bus.memory.state.ram[results], 0x20);
            assert_eq!(bus.memory.state.ram[flags], unit_flag);
        }
    }
}
