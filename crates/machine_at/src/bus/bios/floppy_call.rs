//! Steps of the INT 13h diskette calls that run on the floppy controller.
//!
//! Each step decides the next port accesses and writes them as a script into the
//! frame of the call. The ROM stub executes the script. A reset pulses the reset
//! line and takes the interrupt of the controller. A read and a verify start the
//! motor, check the disk change line, select the data rate, set the drive timing
//! and the DMA channel, position the head and run READ DATA. The diskette
//! parameter table behind INT 1Eh gives the times and the command parameters.
//! The INT 0Eh handler reports the end of each command in BDA 40:3E.

use common::{Cpu, TraceCallInterface, TraceCallPhase, TraceSink, trace_id};
use device::upd765a_fdc::{CMD_READ_DATA, CMD_RECALIBRATE, CMD_SEEK, CMD_SPECIFY};

use super::{
    AtBus,
    floppy::{
        BDA_FLOPPY_FDC_RESULT, BDA_FLOPPY_MEDIA_STATE_0, BDA_FLOPPY_MOTOR, BDA_FLOPPY_MOTOR_COUNT,
        BDA_FLOPPY_RECALIBRATE, BDA_FLOPPY_STATUS, BDA_FLOPPY_TRACK_0, DMA_MODE_DEVICE_TO_MEMORY,
        DMA_MODE_VERIFY, DOR_IRQ_DMA_ENABLE, DOR_NOT_RESET, DisketteParameters,
        FIRST_HARD_DISK_DRIVE, FLOPPY_INTERRUPT_FLAG, FUNCTION_RESET, FUNCTION_VERIFY,
        MEDIA_STATE_ESTABLISHED, RECALIBRATED_MASK, STATUS_CONTROLLER_FAILURE, STATUS_DMA_BOUNDARY,
        STATUS_MEDIA_CHANGE, STATUS_OK, STATUS_TIMEOUT, dma_boundary_violated, transfer_status,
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

/// Command byte of SENSE INTERRUPT STATUS.
const COMMAND_SENSE_INTERRUPT_STATUS: u8 = 0x08;

/// Digital input register bit of the disk change line.
const DIGITAL_INPUT_DISK_CHANGE: u8 = 0x80;

/// BDA 40:3F bits 3:0: motors that run.
const MOTOR_STATUS_RUNNING: u8 = 0x0F;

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
    /// Starts the call: a reset, or the motor of a transfer.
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
    /// Starts READ DATA.
    StartTransfer,
    /// Writes the last parameter of READ DATA and waits for its end.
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

    /// Returns the drive index of a transfer.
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
    fn seek(&mut self, cylinder: u8) {
        self.script
            .write_data(&[CMD_SEEK, self.head_and_drive(), cylinder]);
        self.sense_interrupt();
        self.script
            .wait_milliseconds(self.parameters.head_settle_milliseconds);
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
            FloppyStep::CheckDiskChange => {
                call.frame.disk_changed = call.frame.input & DIGITAL_INPUT_DISK_CHANGE != 0;
                call.next(if call.frame.disk_changed {
                    FloppyStep::ResetController
                } else {
                    FloppyStep::PrepareTransfer
                });
            }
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
            FloppyStep::StartTransfer => {
                call.script.write_data(&[
                    COMMAND_READ_BOTH_SIDES,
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
                call.seek(DISK_CHANGE_CYLINDER);
                call.next(FloppyStep::StepOut);
            }
            FloppyStep::StepOut => {
                if self.end_floppy_positioning(call, DISK_CHANGE_CYLINDER) {
                    self.forget_floppy_position(call);
                    call.seek(0);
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
    /// motor that starts gets its start time first.
    fn start_floppy_motor(&mut self, call: &mut FloppyCall) {
        let recalibrate = self.read_mem_byte(BDA_FLOPPY_RECALIBRATE);
        self.write_mem_byte(BDA_FLOPPY_RECALIBRATE, recalibrate & !FLOPPY_INTERRUPT_FLAG);

        let running = self.read_mem_byte(BDA_FLOPPY_MOTOR) & MOTOR_STATUS_RUNNING;
        let motors = running | call.drive_bit();
        self.write_mem_byte(
            BDA_FLOPPY_MOTOR,
            motors | (call.frame.drive << MOTOR_STATUS_DRIVE_SHIFT),
        );
        call.script.write_digital_output(
            (motors << DOR_MOTOR_SHIFT) | DOR_IRQ_DMA_ENABLE | DOR_NOT_RESET | call.frame.drive,
        );
        if running & call.drive_bit() == 0 {
            call.script.wait_eighths(
                call.parameters
                    .motor_start_eighths
                    .max(MINIMUM_MOTOR_START_EIGHTHS),
            );
        }
        call.script.read_digital_input();
        call.next(FloppyStep::CheckDiskChange);
    }

    /// Selects the data rate of the media, sets the drive timing and programs DMA
    /// channel 2 with the linear address of the buffer.
    fn prepare_floppy_transfer(&mut self, call: &mut FloppyCall) {
        let data_rate = self.select_media_data_rate(usize::from(call.frame.drive));
        call.script.write_data_rate(data_rate);
        call.specify();

        let byte_count = usize::from(call.frame.sector_count) * call.parameters.sector_bytes();
        let address =
            (u32::from(call.frame.buffer_segment) << 4) + u32::from(call.frame.buffer_offset);
        if dma_boundary_violated(address, byte_count) {
            self.finish_floppy_call(call, STATUS_DMA_BOUNDARY, 0);
            return;
        }
        let mode = if call.frame.function == FUNCTION_VERIFY {
            DMA_MODE_VERIFY
        } else {
            DMA_MODE_DEVICE_TO_MEMORY
        };
        call.script
            .program_dma(mode, address, (byte_count - 1) as u16);
        call.next(FloppyStep::Recalibrate);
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
        call.seek(call.frame.cylinder);
        call.next(FloppyStep::EndSeek);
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
    /// selection stay.
    fn reset_floppy_controller(&mut self, call: &mut FloppyCall) {
        let recalibrate = self.read_mem_byte(BDA_FLOPPY_RECALIBRATE);
        self.write_mem_byte(
            BDA_FLOPPY_RECALIBRATE,
            recalibrate & !(FLOPPY_INTERRUPT_FLAG | RECALIBRATED_MASK),
        );
        let motor_status = self.read_mem_byte(BDA_FLOPPY_MOTOR);
        let selection = ((motor_status & MOTOR_STATUS_RUNNING) << DOR_MOTOR_SHIFT)
            | DOR_IRQ_DMA_ENABLE
            | ((motor_status >> MOTOR_STATUS_DRIVE_SHIFT) & DOR_DRIVE_MASK);
        call.script.write_digital_output(selection);
        call.script.write_digital_output(selection | DOR_NOT_RESET);
        call.sense_interrupt();
        call.specify();
        call.next(FloppyStep::EndReset);
    }

    /// Ends a read or a verify with the status of its result bytes. The sector
    /// count holds the sectors of the first head that passed.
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
    /// AL and arms the motor shutoff. A reset through a hard disk number reports
    /// the hard disk status.
    fn finish_floppy_call(&mut self, call: &mut FloppyCall, status: u8, sectors: u8) {
        let mut status = status;
        if call.is_reset() && call.frame.drive >= FIRST_HARD_DISK_DRIVE {
            status = STATUS_OK;
            self.write_mem_byte(BDA_HDD_STATUS, status);
        } else {
            self.write_mem_byte(BDA_FLOPPY_STATUS, status);
        }
        if !call.is_reset() {
            self.write_mem_byte(BDA_FLOPPY_MOTOR_COUNT, call.parameters.motor_off_ticks);
            call.frame.sector_count = sectors;
        }
        self.set_floppy_frame_carry(&call.frame, status != STATUS_OK);
        call.frame.function = status;
        call.frame.timed_out = false;
        call.script.finish();
        call.finished = true;
    }
}
