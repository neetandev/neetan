//! Data commands of the INT 1Bh floppy calls that run on the FDC.
//!
//! A transfer first programs the DMA channel of the interface with the linear
//! address of the buffer and the byte count. The FDC then runs the command with
//! the end of track and the gap 3 of the format table. A format takes its own
//! sector count and gap 3 from the table and the ID of each sector from the
//! buffer. The interrupt handler stores ST0, ST1, ST2 and the C, H, R and N of
//! the last sector in the work area. The last step turns the status bytes into
//! the INT 1Bh result.

use device::upd765a_fdc::{
    CMD_READ_DATA, ST0_EQUIPMENT_CHECK, ST0_NOT_READY, ST0_SEEK_END, ST1_DATA_ERROR,
    ST1_END_OF_CYLINDER, ST1_NO_DATA, ST1_NOT_WRITABLE, ST1_OVERRUN, ST2_BAD_CYLINDER,
    ST2_CONTROL_MARK, ST2_DATA_ERROR, ST2_MISSING_DATA_ADDRESS_MARK,
};

use super::{
    super::Pc9801Bus,
    disk::{
        FDD_RESULT_CONTROL_MARK, FDD_RESULT_DATA_CRC_ERROR, FDD_RESULT_DMA_BOUNDARY,
        FDD_RESULT_END_OF_CYLINDER, FDD_RESULT_EQUIPMENT_CHECK, FDD_RESULT_ID_CRC_ERROR,
        FDD_RESULT_MISSING_ADDRESS_MARK, FDD_RESULT_NO_DATA, FDD_RESULT_NO_DATA_ADDRESS_MARK,
        FORMAT_TABLE_END_OF_TRACK, FORMAT_TABLE_FORMAT_GAP3, FORMAT_TABLE_FORMAT_SECTORS,
        FORMAT_TABLE_GAP3,
    },
    floppy_call::{
        COMMAND_WAIT_ROUNDS, FUNCTION_FORMAT, FUNCTION_READ_DATA, FUNCTION_READ_DELETED_DATA,
        FUNCTION_READ_DIAGNOSTIC, FUNCTION_VERIFY, FUNCTION_WRITE_DATA,
        FUNCTION_WRITE_DELETED_DATA, FloppyCall, FloppyInterface, FloppyStep, ST0_INTERRUPT_CODE,
    },
    floppy_script::{FloppyCallFrame, FloppyPort},
};
use crate::TraceSink;

/// INT 1Bh floppy result of a transfer with a lost data byte.
const FDD_RESULT_OVERRUN: u8 = 0x50;

/// INT 1Bh floppy result of a drive that is not ready.
pub(super) const FDD_RESULT_NOT_READY: u8 = 0x60;

/// INT 1Bh floppy result of a disk with write protection.
pub(super) const FDD_RESULT_WRITE_PROTECTED: u8 = 0x70;

/// INT 1Bh floppy result of a sector search on a track that is marked as bad.
const FDD_RESULT_BAD_CYLINDER: u8 = 0xD0;

/// AH bits of the function code and of the MT and MF bits, which the FDC takes
/// as its command byte.
const COMMAND_FDC_BITS: u8 = 0xCF;

/// AH bits of MT and MF.
const COMMAND_MODE_BITS: u8 = 0xC0;

/// AH bit of MF.
const COMMAND_MFM: u8 = 0x40;

/// SK bit of an FDC command, which skips the sectors with a deleted mark.
const COMMAND_SKIPS_DELETED: u8 = 0x20;

/// DTL parameter of the FDC commands.
const DATA_LENGTH: u8 = 0xFF;

/// DMA mode bits of a single transfer with rising addresses that writes no
/// memory.
const DMA_MODE_VERIFY: u8 = 0x40;

/// DMA mode bits of a single transfer with rising addresses from the FDC to
/// memory.
const DMA_MODE_TO_MEMORY: u8 = 0x44;

/// DMA mode bits of a single transfer with rising addresses from memory to
/// the FDC.
const DMA_MODE_FROM_MEMORY: u8 = 0x48;

/// Delay units after a write or a format.
const DELAY_WRITE: u16 = 0x01;

/// DMA mask register bit that masks the channel.
const DMA_MASK_CHANNEL: u8 = 0x04;

/// Address bits of a DMA bank register.
const DMA_BANK_BITS: u8 = 0x0F;

/// Control value that turns on the DMA requests of the FDC and the motor.
const CONTROL_DMA_AND_MOTOR: u8 = 0x18;

/// Control value that turns off the DMA requests and leaves the motor on.
const CONTROL_MOTOR_ON: u8 = 0x08;

/// Offset of the C, H, R and N in the results of a command.
const RESULTS_IDENTIFIER: usize = 3;

/// DMA channel of a floppy interface with its ports.
struct FloppyDmaChannel {
    /// Channel number.
    number: u8,
    /// Address port.
    address: FloppyPort,
    /// Port of the address bits 16 to 19.
    bank: FloppyPort,
    /// Byte count port.
    count: FloppyPort,
}

impl FloppyDmaChannel {
    /// Returns the channel of an interface.
    const fn of_interface(interface: FloppyInterface) -> Self {
        match interface {
            FloppyInterface::High => Self {
                number: 2,
                address: FloppyPort::DmaAddress2,
                bank: FloppyPort::DmaBank2,
                count: FloppyPort::DmaCount2,
            },
            FloppyInterface::Double => Self {
                number: 3,
                address: FloppyPort::DmaAddress3,
                bank: FloppyPort::DmaBank3,
                count: FloppyPort::DmaCount3,
            },
        }
    }
}

/// FDC command that transfers its data with DMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FloppyTransfer {
    /// Command byte of the FDC.
    command: u8,
    /// Mode bits of the DMA channel.
    dma_mode: u8,
    /// Whether the command formats a track.
    formats: bool,
}

impl FloppyCall {
    /// Returns the function code of AH with the bits that the FDC knows. The
    /// disks of device type 50h are always in MFM.
    fn fdc_command(&self) -> u8 {
        let encoding = if self.frame.device & 0xF0 == 0x50 {
            COMMAND_MFM
        } else {
            0x00
        };
        self.frame.command & COMMAND_FDC_BITS | encoding
    }
}

impl FloppyTransfer {
    /// Returns the transfer of the function in a function code, or `None` for a
    /// function without a transfer.
    fn of_command(command: u8) -> Option<Self> {
        let command = command & COMMAND_FDC_BITS;
        match command & 0x0F {
            FUNCTION_VERIFY => Some(Self {
                command: command & COMMAND_MODE_BITS | COMMAND_SKIPS_DELETED | CMD_READ_DATA,
                dma_mode: DMA_MODE_VERIFY,
                formats: false,
            }),
            FUNCTION_READ_DIAGNOSTIC | FUNCTION_READ_DATA | FUNCTION_READ_DELETED_DATA => {
                Some(Self {
                    command,
                    dma_mode: DMA_MODE_TO_MEMORY,
                    formats: false,
                })
            }
            function @ (FUNCTION_WRITE_DATA | FUNCTION_WRITE_DELETED_DATA | FUNCTION_FORMAT) => {
                Some(Self {
                    command,
                    dma_mode: DMA_MODE_FROM_MEMORY,
                    formats: function == FUNCTION_FORMAT,
                })
            }
            _ => None,
        }
    }
}

/// Returns the linear address of the buffer ES:BP.
fn buffer_address(frame: &FloppyCallFrame) -> u32 {
    (u32::from(frame.buffer_segment) << 4) + u32::from(frame.buffer_offset)
}

/// Returns the INT 1Bh result of the status bytes of an FDC command.
pub(super) const fn floppy_result(st0: u8, st1: u8, st2: u8) -> u8 {
    if st0 & ST0_INTERRUPT_CODE == 0 {
        if st0 & ST0_SEEK_END == 0 && st2 & ST2_CONTROL_MARK != 0 {
            FDD_RESULT_CONTROL_MARK
        } else {
            0x00
        }
    } else if st0 & ST0_EQUIPMENT_CHECK != 0 {
        FDD_RESULT_EQUIPMENT_CHECK
    } else if st0 & ST0_NOT_READY != 0 {
        FDD_RESULT_NOT_READY
    } else if st1 & ST1_END_OF_CYLINDER != 0 {
        FDD_RESULT_END_OF_CYLINDER
    } else if st1 & ST1_DATA_ERROR != 0 {
        if st2 & ST2_DATA_ERROR != 0 {
            FDD_RESULT_DATA_CRC_ERROR
        } else {
            FDD_RESULT_ID_CRC_ERROR
        }
    } else if st1 & ST1_OVERRUN != 0 {
        FDD_RESULT_OVERRUN
    } else if st1 & ST1_NO_DATA != 0 {
        if st2 & ST2_BAD_CYLINDER != 0 {
            FDD_RESULT_BAD_CYLINDER
        } else {
            FDD_RESULT_NO_DATA
        }
    } else if st1 & ST1_NOT_WRITABLE != 0 {
        FDD_RESULT_WRITE_PROTECTED
    } else if st2 & ST2_MISSING_DATA_ADDRESS_MARK != 0 {
        FDD_RESULT_NO_DATA_ADDRESS_MARK
    } else {
        FDD_RESULT_MISSING_ADDRESS_MARK
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Programs the DMA channel with the mode, the address and the byte count of
    /// a transfer. A byte count of zero transfers 64 KB.
    pub(super) fn program_floppy_dma(&mut self, call: &mut FloppyCall) {
        let Some(transfer) = FloppyTransfer::of_command(call.fdc_command()) else {
            self.finish_floppy_attempt(call, FDD_RESULT_EQUIPMENT_CHECK);
            return;
        };
        let channel = FloppyDmaChannel::of_interface(call.interface);
        let address = buffer_address(&call.frame);
        let mode = transfer.dma_mode | channel.number;
        call.script.write_port(FloppyPort::DmaBytePointer, mode);
        call.script.write_port(FloppyPort::DmaMode, mode);
        call.script.write_port_word(channel.address, address as u16);
        call.script
            .write_port(channel.bank, (address >> 16) as u8 & DMA_BANK_BITS);
        call.script
            .write_port_word(channel.count, call.frame.transfer_bytes.wrapping_sub(1));
        call.next(FloppyStep::StartTransfer);
    }

    /// Opens the DMA channel and writes the first bytes of the command. The DMA
    /// controller cannot cross a 64 KB boundary. A buffer across one ends the
    /// attempt before the command.
    pub(super) fn start_floppy_transfer(&mut self, call: &mut FloppyCall) {
        let Some(transfer) = FloppyTransfer::of_command(call.fdc_command()) else {
            self.finish_floppy_attempt(call, FDD_RESULT_EQUIPMENT_CHECK);
            return;
        };
        let channel = FloppyDmaChannel::of_interface(call.interface);
        if call.interface == FloppyInterface::Double {
            call.script
                .write_port(FloppyPort::Control640Kb, CONTROL_DMA_AND_MOTOR);
        }
        call.script.write_port(FloppyPort::DmaMask, channel.number);

        let last_byte = call.frame.transfer_bytes.wrapping_sub(1);
        let crosses_boundary = (buffer_address(&call.frame) as u16)
            .checked_add(last_byte)
            .is_none();
        if crosses_boundary {
            Self::stop_floppy_dma(call);
            if transfer.dma_mode == DMA_MODE_FROM_MEMORY && !transfer.formats {
                Self::settle_floppy_write(call, FDD_RESULT_DMA_BOUNDARY);
            } else {
                self.finish_floppy_attempt(call, FDD_RESULT_DMA_BOUNDARY);
            }
            return;
        }
        if transfer.dma_mode == DMA_MODE_VERIFY {
            call.script
                .write_port(FloppyPort::Control640Kb, CONTROL_DMA_AND_MOTOR);
        }
        self.clear_floppy_interrupt_flag(call);
        let head_and_unit = call.head_and_unit();
        if transfer.formats {
            let parameters = [head_and_unit, call.frame.size_code];
            call.script.command(transfer.command, &parameters);
        } else {
            let parameters = [head_and_unit, call.frame.cylinder, call.frame.head];
            call.script.command(transfer.command, &parameters);
        }
        call.next(FloppyStep::ContinueTransfer);
    }

    /// Writes the other bytes of the command and waits for its interrupt. The
    /// record number of a format holds the fill byte.
    pub(super) fn continue_floppy_transfer(&mut self, call: &mut FloppyCall) {
        let FloppyCallFrame {
            command,
            device,
            record,
            size_code,
            ..
        } = call.frame;
        let formats =
            FloppyTransfer::of_command(call.fdc_command()).is_some_and(|transfer| transfer.formats);
        let fields = if formats {
            [FORMAT_TABLE_FORMAT_SECTORS, FORMAT_TABLE_FORMAT_GAP3]
        } else {
            [FORMAT_TABLE_END_OF_TRACK, FORMAT_TABLE_GAP3]
        };
        let [sectors, gap3] =
            fields.map(|field| self.fdd_format_table_byte(command, device, size_code, field));
        if formats {
            call.script.parameters(&[sectors, gap3, record]);
        } else {
            call.script
                .parameters(&[record, size_code, sectors, gap3, DATA_LENGTH]);
        }
        call.script
            .wait_interrupt(call.unit_flag(), COMMAND_WAIT_ROUNDS);
        call.next(FloppyStep::EndTransfer);
    }

    /// Takes the result of the command and closes the DMA channel.
    pub(super) fn end_floppy_transfer(&mut self, call: &mut FloppyCall) {
        let result = self.take_floppy_result(call, call.interface.data_results(call.unit));
        Self::stop_floppy_dma(call);
        let writes = FloppyTransfer::of_command(call.fdc_command())
            .is_some_and(|transfer| transfer.dma_mode == DMA_MODE_FROM_MEMORY);
        if writes {
            Self::settle_floppy_write(call, result);
        } else {
            self.finish_floppy_attempt(call, result);
        }
    }

    /// Keeps the result of a write or a format in the input byte and waits
    /// before the attempt ends.
    fn settle_floppy_write(call: &mut FloppyCall, result: u8) {
        call.frame.input = result;
        call.script.delay(DELAY_WRITE);
        call.next(FloppyStep::EndWrite);
    }

    /// Masks the DMA channel and turns off the DMA requests of the 640 KB
    /// interface.
    fn stop_floppy_dma(call: &mut FloppyCall) {
        if call.interface == FloppyInterface::Double {
            call.write_control(CONTROL_MOTOR_ON);
        }
        let channel = FloppyDmaChannel::of_interface(call.interface);
        call.script
            .write_port(FloppyPort::DmaMask, DMA_MASK_CHANNEL | channel.number);
    }

    /// Starts READ ID and the wait for its interrupt.
    pub(super) fn start_floppy_read_id(&mut self, call: &mut FloppyCall) {
        let command = call.fdc_command();
        let head_and_unit = call.head_and_unit();
        self.start_floppy_command(call, command, &[head_and_unit], FloppyStep::EndReadId);
    }

    /// Takes the result of READ ID and gives the C, H, R and N of the FDC to the
    /// caller. The next attempt uses the head number of this ID.
    pub(super) fn end_floppy_read_id(&mut self, call: &mut FloppyCall) {
        let results = call.interface.data_results(call.unit);
        let result = self.take_floppy_result(call, results);
        let identifier = &self.memory.state.ram[results + RESULTS_IDENTIFIER..];
        call.frame.cylinder = identifier[0];
        call.frame.head = identifier[1];
        call.frame.record = identifier[2];
        call.frame.size_code = identifier[3];
        self.finish_floppy_attempt(call, result);
    }

    /// Returns the INT 1Bh result of the status bytes at `results` and clears
    /// the interrupt flag of the unit.
    fn take_floppy_result(&mut self, call: &FloppyCall, results: usize) -> u8 {
        let ram = &self.memory.state.ram;
        let result = floppy_result(ram[results], ram[results + 1], ram[results + 2]);
        self.clear_floppy_interrupt_flag(call);
        result
    }
}

#[cfg(test)]
mod tests {
    use common::{Cpu, CpuMode, MachineModel, NoTrace};
    use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};

    use super::{
        super::{floppy_script::tests::run_int1bh_with, tests::TestCpu},
        *,
    };

    /// Status byte of a sector with a CRC error in its data field.
    const DATA_CRC_ERROR: u8 = 0xB0;

    /// Status byte of a sector with a CRC error in its ID field.
    const ID_CRC_ERROR: u8 = 0xA0;

    /// Status byte of a sector with a deleted data address mark.
    const DELETED_MARK: u8 = 0x10;

    /// Builds a 2HD disk with one track of 1024 byte sectors on cylinder 0. Each
    /// sector has the status of `statuses` and the head number `head`.
    fn disk(head: u8, statuses: &[u8]) -> FloppyImage {
        let sectors = (1u8..)
            .zip(statuses)
            .map(|(record, &status)| D88Sector {
                cylinder: 0,
                head,
                record,
                size_code: 3,
                sector_count: statuses.len() as u16,
                mfm_flag: 0x00,
                deleted: if status == DELETED_MARK { 0x10 } else { 0x00 },
                status,
                reserved: [0; 5],
                data: vec![record; 1024],
                source_offset: None,
            })
            .collect();
        let tracks = vec![Some(sectors)];
        let media_type = D88MediaType::Disk2HD;
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            media_type,
            tracks,
        ))
    }

    /// Runs INT 1Bh and returns the registers and the number of the transfer
    /// commands that it ran.
    fn call(
        bus: &mut Pc9801Bus<NoTrace>,
        ax: u16,
        record: u8,
        bytes: u16,
        segment: u16,
    ) -> (TestCpu, usize) {
        let mut cpu = TestCpu::default();
        cpu.set_ax(ax);
        cpu.set_bx(bytes);
        cpu.set_cx(0x0300);
        cpu.set_dx(u16::from(record));
        cpu.set_es(segment);
        let mut commands = 0;
        run_int1bh_with(bus, &mut cpu, |_, step| {
            commands += usize::from(step == FloppyStep::ContinueTransfer as u8);
        });
        (cpu, commands)
    }

    /// Creates a bus with a disk in drive 0.
    fn bus_with(disk: FloppyImage) -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::Low, 48_000);
        bus.pic.state.chips[1].imr = 0xF3;
        bus.insert_floppy(0, disk, None);
        bus
    }

    #[test]
    fn status_bytes_give_the_results_of_the_bios() {
        for (status, result) in [
            ([0x00, 0x00, 0x00], 0x00),
            ([0x00, 0x20, 0x20], 0x00),
            ([0x00, 0x00, 0x40], 0x10),
            ([0x20, 0x00, 0x40], 0x00),
            ([0x58, 0x80, 0x00], 0x40),
            ([0x48, 0x80, 0x00], 0x60),
            ([0xC8, 0x00, 0x00], 0x60),
            ([0x40, 0xB4, 0x20], 0x30),
            ([0x40, 0x34, 0x00], 0xA0),
            ([0x40, 0x20, 0x20], 0xB0),
            ([0x40, 0x14, 0x00], 0x50),
            ([0x40, 0x06, 0x00], 0xC0),
            ([0x40, 0x04, 0x12], 0xD0),
            ([0x40, 0x02, 0x00], 0x70),
            ([0x40, 0x01, 0x00], 0xE0),
            ([0x40, 0x01, 0x01], 0xF0),
        ] {
            let [st0, st1, st2] = status;
            assert_eq!(floppy_result(st0, st1, st2), result, "{status:02X?}");
        }
    }

    #[test]
    fn transfers_give_the_fdc_command_and_the_dma_mode() {
        for (command, fdc_command, dma_mode, formats) in [
            (0x01, 0x26, DMA_MODE_VERIFY, false),
            (0xF1, 0xE6, DMA_MODE_VERIFY, false),
            (0x76, 0x46, DMA_MODE_TO_MEMORY, false),
            (0xD6, 0xC6, DMA_MODE_TO_MEMORY, false),
            (0x52, 0x42, DMA_MODE_TO_MEMORY, false),
            (0x5C, 0x4C, DMA_MODE_TO_MEMORY, false),
            (0x75, 0x45, DMA_MODE_FROM_MEMORY, false),
            (0xD5, 0xC5, DMA_MODE_FROM_MEMORY, false),
            (0x59, 0x49, DMA_MODE_FROM_MEMORY, false),
            (0x5D, 0x4D, DMA_MODE_FROM_MEMORY, true),
            (0x3D, 0x0D, DMA_MODE_FROM_MEMORY, true),
        ] {
            let transfer = FloppyTransfer {
                command: fdc_command,
                dma_mode,
                formats,
            };
            assert_eq!(FloppyTransfer::of_command(command), Some(transfer));
        }
        assert_eq!(FloppyTransfer::of_command(0x5A), None);
    }

    #[test]
    fn only_results_from_40h_start_eight_attempts() {
        for (ax, record, bytes, segment, result, commands) in [
            (0x5690, 1, 1024, 0x2000, 0x00, 1),
            (0x5690, 9, 1024, 0x2000, 0xC0, 8),
            (0x7690, 9, 1024, 0x2000, 0xC0, 1),
            (0x5690, 2, 1024, 0x2000, DATA_CRC_ERROR, 8),
            (0x7690, 2, 1024, 0x2000, DATA_CRC_ERROR, 1),
            (0x5190, 2, 1024, 0x2000, DATA_CRC_ERROR, 8),
            (0x5690, 3, 1024, 0x2000, ID_CRC_ERROR, 8),
            (0x5690, 4, 1024, 0x2000, DELETED_MARK, 1),
            (0x5190, 4, 1024, 0x2000, DELETED_MARK, 1),
            (0x5690, 8, 2048, 0x2000, 0x30, 1),
            (0x1690, 1, 1024, 0x2000, 0xE0, 8),
            (0x5610, 1, 1024, 0x2000, 0xE0, 8),
            (0x5690, 1, 1024, 0x1FF0, 0x20, 0),
        ] {
            let statuses = [0, DATA_CRC_ERROR, ID_CRC_ERROR, DELETED_MARK, 0, 0, 0, 0];
            let mut bus = bus_with(disk(0, &statuses));
            let (cpu, ran) = call(&mut bus, ax, record, bytes, segment);
            let name = format!("{ax:04X}h record {record}");
            assert_eq!((cpu.ah(), ran), (result, commands), "{name}");
            assert_eq!(bus.memory.state.ram[0x055E], 0x00, "{name}");
            assert!(!bus.dma.channel_unmasked(2), "{name}");
        }
    }

    #[test]
    fn a_verify_leaves_the_buffer_unchanged() {
        let mut bus = bus_with(disk(0, &[0; 8]));
        let (cpu, _) = call(&mut bus, 0x5190, 1, 4096, 0x2000);
        assert_eq!(cpu.ah(), 0x00);
        assert!(
            bus.memory.state.ram[0x2_0000..0x2_1000]
                .iter()
                .all(|&byte| byte == 0)
        );
        assert_eq!(bus.memory.state.ram[0x0569], 5, "R after the last sector");
    }

    #[test]
    fn a_verify_of_the_640k_interface_reads_the_disk() {
        let mut double = disk(0, &[0, DATA_CRC_ERROR]);
        double.media_type = D88MediaType::Disk2DD;
        let mut bus = bus_with(double);
        bus.select_floppy_interface_mode(false);
        for (record, result) in [(1, 0x00), (2, DATA_CRC_ERROR)] {
            let (cpu, _) = call(&mut bus, 0x7170, record, 1024, 0x2000);
            assert_eq!(cpu.ah(), result);
            assert!(!bus.dma.channel_unmasked(3));
        }
    }

    #[test]
    fn a_read_id_returns_the_id_also_with_an_error() {
        let mut bus = bus_with(disk(0, &[0; 8]));
        let (cpu, _) = call(&mut bus, 0x5A90, 0, 0, 0);
        assert_eq!(cpu.ah(), 0x00);
        assert_eq!((cpu.cx(), cpu.dh()), (0x0300, 0x00));
        assert!((1..=8).contains(&cpu.dl()));

        for ax in [0x5A90, 0x7A90] {
            let mut bus = bus_with(disk(2, &[ID_CRC_ERROR; 8]));
            let (cpu, _) = call(&mut bus, ax, 0, 0, 0);
            assert_eq!(cpu.ah(), ID_CRC_ERROR);
            assert_eq!((cpu.cx(), cpu.dh()), (0x0300, 0x02));
            assert!((1..=8).contains(&cpu.dl()));
        }
    }

    #[test]
    fn an_empty_drive_ends_the_reads_with_not_ready() {
        for command in [0x5100, 0x5200, 0x5600, 0x5A00, 0x4600] {
            let mut bus = bus_with(disk(0, &[0; 8]));
            let (cpu, _) = call(&mut bus, command | 0x91, 1, 1024, 0x2000);
            assert_eq!(cpu.ah(), FDD_RESULT_NOT_READY, "{command:04X}h");
        }
    }
}
