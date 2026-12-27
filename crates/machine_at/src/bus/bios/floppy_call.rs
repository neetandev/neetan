//! Steps of the INT 13h diskette calls that run on the floppy controller.
//!
//! Each step decides the next port accesses and writes them as a script into the
//! frame of the call. The ROM stub executes the script. A reset pulses the reset
//! line and takes the interrupt of the controller. Every other call starts the
//! motor and reads the disk change line. An active line resets the controller and
//! steps the head in and out. A read, a write, a verify and a format then select
//! the data rate, set the drive timing and the DMA channel, position the head and
//! run their command. The diskette parameter table behind INT 1Eh gives the times
//! and the command parameters. The INT 0Eh handler reports the end of each command
//! in BDA 40:3E.

use common::{Cpu, TraceCallInterface, TraceCallPhase, TraceSink, trace_id};
use device::upd765a_fdc::{
    CMD_READ_DATA, CMD_RECALIBRATE, CMD_SEEK, CMD_SPECIFY, CMD_WRITE_DATA, CMD_WRITE_ID,
    sequencer::FORMAT_ID_BYTES,
};

use super::{
    AtBus,
    floppy::{
        BDA_FLOPPY_FDC_RESULT, BDA_FLOPPY_MEDIA_STATE_0, BDA_FLOPPY_MOTOR, BDA_FLOPPY_MOTOR_COUNT,
        BDA_FLOPPY_RECALIBRATE, BDA_FLOPPY_STATUS, BDA_FLOPPY_TRACK_0, DMA_MODE_DEVICE_TO_MEMORY,
        DMA_MODE_MEMORY_TO_DEVICE, DMA_MODE_VERIFY, DOR_IRQ_DMA_ENABLE, DOR_NOT_RESET,
        DisketteParameters, FIRST_HARD_DISK_DRIVE, FLOPPY_INTERRUPT_FLAG, FUNCTION_DISK_CHANGE,
        FUNCTION_FORMAT, FUNCTION_READ, FUNCTION_RESET, FUNCTION_SET_DASD_TYPE, FUNCTION_VERIFY,
        FUNCTION_WRITE, MEDIA_STATE_ESTABLISHED, MEDIA_STATE_UNKNOWN, RECALIBRATED_MASK,
        STATUS_CONTROLLER_FAILURE, STATUS_DMA_BOUNDARY, STATUS_MEDIA_CHANGE, STATUS_OK,
        STATUS_TIMEOUT, dasd_media_state, dma_boundary_violated, transfer_status,
        write_settle_milliseconds,
    },
    floppy_script::{FloppyCallFrame, FloppyScript, SCRIPT_BYTES},
    hdd::BDA_HDD_STATUS,
    iret_stack_base,
};

/// Diskette status: the head did not reach the cylinder.
const STATUS_SEEK_FAILURE: u8 = 0x40;

/// Interrupt code bits of ST0. They are clear after a command without an error
/// and set after a controller reset.
const ST0_INTERRUPT_CODE: u8 = 0xC0;

/// READ DATA for MFM sectors on both sides that skips the deleted ones.
const COMMAND_READ_BOTH_SIDES: u8 = 0xE0 | CMD_READ_DATA;

/// WRITE DATA for MFM sectors on both sides.
const COMMAND_WRITE_BOTH_SIDES: u8 = 0xC0 | CMD_WRITE_DATA;

/// FORMAT TRACK for MFM sectors.
const COMMAND_FORMAT_TRACK: u8 = 0x40 | CMD_WRITE_ID;

/// Command byte of SENSE INTERRUPT STATUS.
const COMMAND_SENSE_INTERRUPT_STATUS: u8 = 0x08;

/// Digital input register bit of the disk change line.
const DIGITAL_INPUT_DISK_CHANGE: u8 = 0x80;

/// BDA 40:3F bits 3:0: motors that run.
const MOTOR_STATUS_RUNNING: u8 = 0x0F;

/// BDA 40:3F bit 7: the operation is a write or a format.
const MOTOR_STATUS_WRITE: u8 = 0x80;

/// Position of the selected drive in BDA 40:3F.
const MOTOR_STATUS_DRIVE_SHIFT: u32 = 4;

/// Drive number bits of the digital output register.
const DOR_DRIVE_MASK: u8 = 0x03;

/// Position of the motor bits in the digital output register.
const DOR_MOTOR_SHIFT: u32 = 4;

/// BDA 40:40 value during a call. The motor keeps running for 14 seconds.
const MOTOR_TICKS_DURING_CALL: u8 = 0xFF;

/// Shortest motor start time of a read or a verify in eighths of a second.
const MINIMUM_MOTOR_START_EIGHTHS: u8 = 5;

/// Shortest motor start time of a write or a format in eighths of a second.
const MINIMUM_WRITE_MOTOR_START_EIGHTHS: u8 = 8;

/// Longest wait for a diskette interrupt in eighths of a second.
const INTERRUPT_WAIT_EIGHTHS: u8 = 16;

/// Head settle time after a recalibration in milliseconds.
const RECALIBRATION_SETTLE_MILLISECONDS: u8 = 1;

/// Recalibrations of a call. One recalibration gives at most 77 step pulses, and
/// the head can be on a cylinder above 77.
const RECALIBRATION_ATTEMPTS: u8 = 2;

/// Result bytes of SENSE INTERRUPT STATUS.
const SENSE_INTERRUPT_RESULTS: u8 = 2;

/// Result bytes of a data command.
const DATA_COMMAND_RESULTS: u8 = 7;

/// Cylinder of the first seek that clears the disk change line.
const DISK_CHANGE_CYLINDER: u8 = 1;

/// Steps of a diskette call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FloppyStep {
    /// Starts the call: a reset, or the motor of the drive.
    Begin,
    /// Checks the disk change line.
    CheckDiskChange,
    /// Selects the data rate, sets the drive timing and programs the DMA channel.
    PrepareTransfer,
    /// Recalibrates a drive whose position is unknown.
    Recalibrate,
    /// Takes the result of a recalibration.
    EndRecalibrate,
    /// Seeks the cylinder of the transfer.
    Seek,
    /// Takes the result of a seek.
    EndSeek,
    /// Starts the command of the transfer.
    StartTransfer,
    /// Writes the last parameter of a read or a write and waits for its end.
    AwaitTransfer,
    /// Takes the result of the transfer.
    EndTransfer,
    /// Resets the controller and sets the drive timing.
    ResetController,
    /// Takes the result of a controller reset.
    EndReset,
    /// Steps the head in to clear the disk change line.
    StepIn,
    /// Steps the head out to cylinder 0 and reads the disk change line.
    StepOut,
    /// Reports a changed disk or an empty drive.
    EndDiskChange,
}

impl FloppyStep {
    /// All steps in the order of their codes.
    const ALL: [Self; 15] = [
        Self::Begin,
        Self::CheckDiskChange,
        Self::PrepareTransfer,
        Self::Recalibrate,
        Self::EndRecalibrate,
        Self::Seek,
        Self::EndSeek,
        Self::StartTransfer,
        Self::AwaitTransfer,
        Self::EndTransfer,
        Self::ResetController,
        Self::EndReset,
        Self::StepIn,
        Self::StepOut,
        Self::EndDiskChange,
    ];

    /// Returns the step of a code in a frame.
    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }
}

/// Diskette call during one step.
struct FloppyCall {
    /// State and registers in the frame.
    frame: FloppyCallFrame,
    /// Active diskette parameter table.
    parameters: DisketteParameters,
    /// Script for the ROM stub.
    script: FloppyScript,
    /// Whether the call ends with the step.
    finished: bool,
}

impl FloppyCall {
    /// Selects the next step.
    fn next(&mut self, step: FloppyStep) {
        self.frame.step = step as u8;
    }

    /// Returns whether the call only resets the controller.
    fn is_reset(&self) -> bool {
        self.frame.function == FUNCTION_RESET
    }

    /// Returns whether the call moves sectors. It returns their count in AL.
    fn transfers_sectors(&self) -> bool {
        matches!(
            self.frame.function,
            FUNCTION_READ | FUNCTION_WRITE | FUNCTION_VERIFY
        )
    }

    /// Returns the drive index of the call.
    fn drive(&self) -> u32 {
        u32::from(self.frame.drive)
    }

    /// Returns the bit of the drive in BDA 40:3E and 40:3F.
    fn drive_bit(&self) -> u8 {
        1 << self.frame.drive
    }

    /// Returns the head and drive parameter of the controller commands.
    fn head_and_drive(&self) -> u8 {
        ((self.frame.head & 1) << 2) | self.frame.drive
    }

    /// Sets the drive timing of the diskette parameter table.
    fn specify(&mut self) {
        self.script.write_data(&[
            CMD_SPECIFY,
            self.parameters.step_rate_and_unload,
            self.parameters.load_and_dma_mode,
        ]);
    }

    /// Waits for the end of a command without a result phase and takes its
    /// interrupt status.
    fn sense_interrupt(&mut self) {
        self.script.wait_interrupt(INTERRUPT_WAIT_EIGHTHS);
        self.script.write_data(&[COMMAND_SENSE_INTERRUPT_STATUS]);
        self.script.read_results(SENSE_INTERRUPT_RESULTS);
    }

    /// Seeks a cylinder and lets the head settle.
    fn seek(&mut self, cylinder: u8, settle_milliseconds: u8) {
        self.script
            .write_data(&[CMD_SEEK, self.head_and_drive(), cylinder]);
        self.sense_interrupt();
        self.script.wait_milliseconds(settle_milliseconds);
    }
}

impl<T: TraceSink> AtBus<T> {
    /// Runs the next step of the diskette call whose frame is on the stack. The
    /// stack pointer addresses the script area. The last step traces the exit of
    /// the interrupt.
    pub(super) fn hle_floppy_step(&mut self, cpu: &impl Cpu) {
        let address = iret_stack_base(cpu).wrapping_add(SCRIPT_BYTES);
        let FloppyCallFrame {
            vector,
            function,
            sector_count,
            ..
        } = self.load_floppy_frame(address);
        let Some(result) = self.run_floppy_step(address) else {
            return;
        };
        self.trace_call(
            trace_id::provider::AT_BIOS,
            TraceCallInterface::Interrupt(u32::from(vector)),
            Some(u64::from(function)),
            Some(u64::from(sector_count)),
            TraceCallPhase::Exit,
            Some(u64::from(result)),
        );
    }

    /// Runs the next step of the diskette call whose state is at the linear
    /// address `address` and stores the script for the ROM stub. Returns the AX
    /// register of a call that ends with the step.
    fn run_floppy_step(&mut self, address: u32) -> Option<u16> {
        let mut call = FloppyCall {
            frame: self.load_floppy_frame(address),
            parameters: self.diskette_parameters(),
            script: FloppyScript::new(),
            finished: false,
        };
        if !call.is_reset() {
            self.write_mem_byte(BDA_FLOPPY_MOTOR_COUNT, MOTOR_TICKS_DURING_CALL);
        }
        if call.frame.timed_out {
            self.finish_floppy_call(&mut call, STATUS_TIMEOUT, 0);
        }
        while call.script.is_empty() {
            match FloppyStep::from_code(call.frame.step) {
                Some(step) => self.apply_floppy_step(&mut call, step),
                None => self.finish_floppy_call(&mut call, STATUS_CONTROLLER_FAILURE, 0),
            }
        }
        self.store_floppy_frame(&call.frame);
        self.store_floppy_script(&call.frame, &call.script);
        call.finished
            .then(|| u16::from_le_bytes([call.frame.sector_count, call.frame.function]))
    }

    /// Runs one step. It writes a script or selects the step that follows at once.
    fn apply_floppy_step(&mut self, call: &mut FloppyCall, step: FloppyStep) {
        match step {
            FloppyStep::Begin => {
                if call.is_reset() {
                    call.next(FloppyStep::ResetController);
                } else {
                    self.start_floppy_motor(call);
                }
            }
            FloppyStep::CheckDiskChange => self.check_floppy_disk_change(call),
            FloppyStep::PrepareTransfer => self.prepare_floppy_transfer(call),
            FloppyStep::Recalibrate => self.recalibrate_floppy(call),
            FloppyStep::EndRecalibrate => self.end_floppy_recalibration(call),
            FloppyStep::Seek => self.seek_floppy_cylinder(call),
            FloppyStep::EndSeek => {
                let cylinder = call.frame.cylinder;
                if self.end_floppy_positioning(call, cylinder) {
                    call.next(FloppyStep::StartTransfer);
                }
            }
            FloppyStep::StartTransfer => Self::start_floppy_command(call),
            FloppyStep::AwaitTransfer => {
                call.script.write_data(&[call.parameters.data_length]);
                call.script.wait_interrupt(INTERRUPT_WAIT_EIGHTHS);
                call.script.read_results(DATA_COMMAND_RESULTS);
                call.next(FloppyStep::EndTransfer);
            }
            FloppyStep::EndTransfer => self.end_floppy_transfer(call),
            FloppyStep::ResetController => self.reset_floppy_controller(call),
            FloppyStep::EndReset => {
                let st0 = self.read_mem_byte(BDA_FLOPPY_FDC_RESULT);
                if st0 & ST0_INTERRUPT_CODE != ST0_INTERRUPT_CODE {
                    self.finish_floppy_call(call, STATUS_CONTROLLER_FAILURE, 0);
                } else if call.is_reset() {
                    self.finish_floppy_call(call, STATUS_OK, 0);
                } else {
                    call.next(FloppyStep::Recalibrate);
                }
            }
            FloppyStep::StepIn => {
                self.forget_floppy_position(call);
                self.seek_floppy_head(call, DISK_CHANGE_CYLINDER);
                call.next(FloppyStep::StepOut);
            }
            FloppyStep::StepOut => {
                if self.end_floppy_positioning(call, DISK_CHANGE_CYLINDER) {
                    self.forget_floppy_position(call);
                    self.seek_floppy_head(call, 0);
                    call.script.read_digital_input();
                    call.next(FloppyStep::EndDiskChange);
                }
            }
            FloppyStep::EndDiskChange => {
                if self.end_floppy_positioning(call, 0) {
                    let address = BDA_FLOPPY_MEDIA_STATE_0 + call.drive();
                    let media_state = self.read_mem_byte(address);
                    self.write_mem_byte(address, media_state & !MEDIA_STATE_ESTABLISHED);
                    let drive_is_empty = call.frame.input & DIGITAL_INPUT_DISK_CHANGE != 0;
                    let status = if drive_is_empty {
                        STATUS_TIMEOUT
                    } else {
                        STATUS_MEDIA_CHANGE
                    };
                    self.finish_floppy_call(call, status, 0);
                }
            }
        }
    }

    /// Selects the drive with its motor on and reads the disk change line. A
    /// motor that starts gets its start time first. BDA 40:3F bit 7 tells a write
    /// from a read. A call without a transfer keeps the bit.
    fn start_floppy_motor(&mut self, call: &mut FloppyCall) {
        let recalibrate = self.read_mem_byte(BDA_FLOPPY_RECALIBRATE);
        self.write_mem_byte(BDA_FLOPPY_RECALIBRATE, recalibrate & !FLOPPY_INTERRUPT_FLAG);

        let motor_status = self.read_mem_byte(BDA_FLOPPY_MOTOR);
        let operation = match call.frame.function {
            FUNCTION_READ | FUNCTION_VERIFY => 0,
            FUNCTION_WRITE | FUNCTION_FORMAT => MOTOR_STATUS_WRITE,
            _ => motor_status & MOTOR_STATUS_WRITE,
        };
        let running = motor_status & MOTOR_STATUS_RUNNING;
        let motors = running | call.drive_bit();
        self.write_mem_byte(
            BDA_FLOPPY_MOTOR,
            operation | motors | (call.frame.drive << MOTOR_STATUS_DRIVE_SHIFT),
        );
        call.script.write_digital_output(
            (motors << DOR_MOTOR_SHIFT) | DOR_IRQ_DMA_ENABLE | DOR_NOT_RESET | call.frame.drive,
        );
        if running & call.drive_bit() == 0 {
            let minimum = if operation == MOTOR_STATUS_WRITE {
                MINIMUM_WRITE_MOTOR_START_EIGHTHS
            } else {
                MINIMUM_MOTOR_START_EIGHTHS
            };
            call.script
                .wait_eighths(call.parameters.motor_start_eighths.max(minimum));
        }
        call.script.read_digital_input();
        call.next(FloppyStep::CheckDiskChange);
    }

    /// Checks the disk change line. The disk change check and the selection of a
    /// DASD type end here when no reset of the line follows.
    fn check_floppy_disk_change(&mut self, call: &mut FloppyCall) {
        let changed = call.frame.input & DIGITAL_INPUT_DISK_CHANGE != 0;
        if call.frame.function == FUNCTION_DISK_CHANGE {
            let status = if changed {
                STATUS_MEDIA_CHANGE
            } else {
                STATUS_OK
            };
            self.finish_floppy_call(call, status, 0);
            return;
        }
        call.frame.disk_changed = changed;
        if changed {
            call.next(FloppyStep::ResetController);
        } else if call.frame.function == FUNCTION_SET_DASD_TYPE {
            self.finish_floppy_call(call, STATUS_OK, 0);
        } else {
            call.next(FloppyStep::PrepareTransfer);
        }
    }

    /// Selects the data rate of the media, sets the drive timing and programs DMA
    /// channel 2 with the linear address of the buffer. A format keeps the media
    /// state that the caller selected and transfers the sector IDs of the track.
    fn prepare_floppy_transfer(&mut self, call: &mut FloppyCall) {
        let drive = usize::from(call.frame.drive);
        let data_rate = if call.frame.function == FUNCTION_FORMAT {
            self.select_format_data_rate(drive)
        } else {
            self.select_media_data_rate(drive)
        };
        call.script.write_data_rate(data_rate);
        call.specify();

        let byte_count = if call.frame.function == FUNCTION_FORMAT {
            usize::from(call.parameters.last_sector) * FORMAT_ID_BYTES
        } else {
            usize::from(call.frame.sector_count) * call.parameters.sector_bytes()
        };
        let address =
            (u32::from(call.frame.buffer_segment) << 4) + u32::from(call.frame.buffer_offset);
        if dma_boundary_violated(address, byte_count) {
            self.finish_floppy_call(call, STATUS_DMA_BOUNDARY, 0);
            return;
        }
        let mode = match call.frame.function {
            FUNCTION_WRITE | FUNCTION_FORMAT => DMA_MODE_MEMORY_TO_DEVICE,
            FUNCTION_VERIFY => DMA_MODE_VERIFY,
            _ => DMA_MODE_DEVICE_TO_MEMORY,
        };
        call.script
            .program_dma(mode, address, (byte_count as u16).wrapping_sub(1));
        call.next(FloppyStep::Recalibrate);
    }

    /// Starts the command of the transfer. The parameters of a format fit into one
    /// script with the wait for its end.
    fn start_floppy_command(call: &mut FloppyCall) {
        if call.frame.function == FUNCTION_FORMAT {
            call.script.write_data(&[
                COMMAND_FORMAT_TRACK,
                call.head_and_drive(),
                call.parameters.sector_size_code,
                call.parameters.last_sector,
                call.parameters.format_gap_length,
                call.parameters.format_fill_byte,
            ]);
            call.script.wait_interrupt(INTERRUPT_WAIT_EIGHTHS);
            call.script.read_results(DATA_COMMAND_RESULTS);
            call.next(FloppyStep::EndTransfer);
            return;
        }
        let command = if call.frame.function == FUNCTION_WRITE {
            COMMAND_WRITE_BOTH_SIDES
        } else {
            COMMAND_READ_BOTH_SIDES
        };
        call.script.write_data(&[
            command,
            call.head_and_drive(),
            call.frame.cylinder,
            call.frame.head,
            call.frame.sector,
            call.parameters.sector_size_code,
            call.parameters.last_sector,
            call.parameters.gap_length,
        ]);
        call.next(FloppyStep::AwaitTransfer);
    }

    /// Recalibrates the drive when BDA 40:3E has no known position for it.
    fn recalibrate_floppy(&mut self, call: &mut FloppyCall) {
        if self.read_mem_byte(BDA_FLOPPY_RECALIBRATE) & call.drive_bit() != 0 {
            call.next(FloppyStep::Seek);
            return;
        }
        call.script.write_data(&[CMD_RECALIBRATE, call.frame.drive]);
        call.sense_interrupt();
        call.script
            .wait_milliseconds(RECALIBRATION_SETTLE_MILLISECONDS);
        call.next(FloppyStep::EndRecalibrate);
    }

    /// Takes the result of a recalibration. A failed one runs again until the
    /// attempts are used up.
    fn end_floppy_recalibration(&mut self, call: &mut FloppyCall) {
        let st0 = self.read_mem_byte(BDA_FLOPPY_FDC_RESULT);
        if st0 & ST0_INTERRUPT_CODE != 0 {
            call.frame.failed_recalibrations += 1;
            if call.frame.failed_recalibrations < RECALIBRATION_ATTEMPTS {
                call.next(FloppyStep::Recalibrate);
                return;
            }
        }
        if self.end_floppy_positioning(call, 0) {
            call.next(if call.frame.disk_changed {
                FloppyStep::StepIn
            } else {
                FloppyStep::Seek
            });
        }
    }

    /// Seeks the cylinder of the transfer unless the head is on it.
    fn seek_floppy_cylinder(&mut self, call: &mut FloppyCall) {
        if self.read_mem_byte(BDA_FLOPPY_TRACK_0 + call.drive()) == call.frame.cylinder {
            call.next(FloppyStep::StartTransfer);
            return;
        }
        self.forget_floppy_position(call);
        self.seek_floppy_head(call, call.frame.cylinder);
        call.next(FloppyStep::EndSeek);
    }

    /// Seeks a cylinder and waits the head settle time of the parameter table. A
    /// write with a time of zero waits the shortest time of the drive type.
    fn seek_floppy_head(&mut self, call: &mut FloppyCall, cylinder: u8) {
        let mut settle_milliseconds = call.parameters.head_settle_milliseconds;
        let writes = self.read_mem_byte(BDA_FLOPPY_MOTOR) & MOTOR_STATUS_WRITE != 0;
        if writes && settle_milliseconds == 0 {
            let drive_type = self.floppy_cmos_drive_type(usize::from(call.frame.drive));
            settle_milliseconds = write_settle_milliseconds(drive_type);
        }
        call.seek(cylinder, settle_milliseconds);
    }

    /// Marks the position of the drive as unknown.
    fn forget_floppy_position(&mut self, call: &FloppyCall) {
        let recalibrate = self.read_mem_byte(BDA_FLOPPY_RECALIBRATE);
        self.write_mem_byte(BDA_FLOPPY_RECALIBRATE, recalibrate & !call.drive_bit());
    }

    /// Stores the position after a recalibration or a seek to `cylinder`. A failed
    /// one ends the call. Returns whether the head reached the cylinder.
    fn end_floppy_positioning(&mut self, call: &mut FloppyCall, cylinder: u8) -> bool {
        let st0 = self.read_mem_byte(BDA_FLOPPY_FDC_RESULT);
        if st0 & ST0_INTERRUPT_CODE != 0 {
            self.finish_floppy_call(call, STATUS_SEEK_FAILURE, 0);
            return false;
        }
        let recalibrate = self.read_mem_byte(BDA_FLOPPY_RECALIBRATE);
        self.write_mem_byte(BDA_FLOPPY_RECALIBRATE, recalibrate | call.drive_bit());
        self.write_mem_byte(BDA_FLOPPY_TRACK_0 + call.drive(), cylinder);
        true
    }

    /// Resets the controller through the digital output register, takes the
    /// interrupt of the reset and sets the drive timing. The motors and the drive
    /// selection stay. The write bit of BDA 40:3F is clear afterwards.
    fn reset_floppy_controller(&mut self, call: &mut FloppyCall) {
        let recalibrate = self.read_mem_byte(BDA_FLOPPY_RECALIBRATE);
        self.write_mem_byte(
            BDA_FLOPPY_RECALIBRATE,
            recalibrate & !(FLOPPY_INTERRUPT_FLAG | RECALIBRATED_MASK),
        );
        let motor_status = self.read_mem_byte(BDA_FLOPPY_MOTOR) & !MOTOR_STATUS_WRITE;
        self.write_mem_byte(BDA_FLOPPY_MOTOR, motor_status);
        let selection = ((motor_status & MOTOR_STATUS_RUNNING) << DOR_MOTOR_SHIFT)
            | DOR_IRQ_DMA_ENABLE
            | ((motor_status >> MOTOR_STATUS_DRIVE_SHIFT) & DOR_DRIVE_MASK);
        call.script.write_digital_output(selection);
        call.script.write_digital_output(selection | DOR_NOT_RESET);
        call.sense_interrupt();
        call.specify();
        call.next(FloppyStep::EndReset);
    }

    /// Ends a transfer with the status of its result bytes. The sector count holds
    /// the sectors of the first head that passed.
    fn end_floppy_transfer(&mut self, call: &mut FloppyCall) {
        let [st0, st1, _, cylinder, head, sector, _] =
            std::array::from_fn(|index| self.read_mem_byte(BDA_FLOPPY_FDC_RESULT + index as u32));
        let on_first_head = cylinder == call.frame.cylinder && head == call.frame.head;
        let end = if on_first_head {
            sector
        } else {
            call.parameters.last_sector.wrapping_add(1)
        };
        let status = if st0 & ST0_INTERRUPT_CODE == 0 {
            STATUS_OK
        } else {
            transfer_status(st1)
        };
        self.finish_floppy_call(call, status, end.wrapping_sub(call.frame.sector));
    }

    /// Ends the call with a status in AH. A transfer returns the passed sectors in
    /// AL. The selection of a DASD type sets the media state and leaves the motor
    /// shutoff at the time of a call. Every other call on a drive arms the shutoff
    /// with the time of the parameter table. A reset through a hard disk number
    /// reports the hard disk status.
    fn finish_floppy_call(&mut self, call: &mut FloppyCall, status: u8, sectors: u8) {
        let mut status = status;
        if call.is_reset() && call.frame.drive >= FIRST_HARD_DISK_DRIVE {
            status = STATUS_OK;
            self.write_mem_byte(BDA_HDD_STATUS, status);
        } else {
            self.write_mem_byte(BDA_FLOPPY_STATUS, status);
        }
        if call.frame.function == FUNCTION_SET_DASD_TYPE {
            let media_state = dasd_media_state(call.frame.sector_count)
                .filter(|_| status != STATUS_TIMEOUT)
                .unwrap_or(MEDIA_STATE_UNKNOWN);
            self.write_mem_byte(BDA_FLOPPY_MEDIA_STATE_0 + call.drive(), media_state);
        } else if !call.is_reset() {
            self.write_mem_byte(BDA_FLOPPY_MOTOR_COUNT, call.parameters.motor_off_ticks);
        }
        if call.transfers_sectors() {
            call.frame.sector_count = sectors;
        }
        self.set_floppy_frame_carry(&call.frame, status != STATUS_OK);
        call.frame.function = status;
        call.frame.timed_out = false;
        call.script.finish();
        call.finished = true;
    }
}
