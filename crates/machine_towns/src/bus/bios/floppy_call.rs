//! Steps of the disk BIOS floppy calls.
//!
//! The functions 03h to 07h and 09h use the MB8877, the drive registers and DMA
//! channel 0. The controller interrupt stays off, and the ROM stub polls the
//! controller. A call selects the drive, starts its motor and waits until the
//! drive is ready. The motor stays on and the drive stays selected after the
//! call.
//!
//! A drive reads a disk only in the density, the access mode and the encoding of
//! the recording. The disk BIOS keeps the format that read the disk last. After
//! a disk change, and after a command that found no sector, it reads an ID field
//! in this format and then in the others. It also keeps the cylinder of each
//! head. An ID field with another cylinder number shows that a program stepped
//! the drive. The head then goes back to cylinder 0 and seeks again.

use common::{Cpu, SegmentRegister, TraceCallPhase, TraceSink};

use super::{
    METADATA_FLOPPY_CALL, VECTOR_DISK_BIOS,
    disk::{
        DETAIL_LOST_DATA, DETAIL_MEDIA_ERROR, DETAIL_NOT_READY, DETAIL_RECORD_NOT_FOUND,
        DETAIL_TIME_OUT, DETAIL_WRITE_PROTECTED, DiskStatus, buffer_address,
    },
    floppy_script::{FloppyCallFrame, FloppyPort, FloppyScript, ID_BUFFER_ADDRESS},
};
use crate::bus::{DMA_MAIN, FDC_DMA_CHANNEL, TownsBus};

/// Function 03h: positions the head on cylinder 0.
const FUNCTION_RESTORE: u8 = 0x03;
/// Function 04h: positions the head on a cylinder.
const FUNCTION_SEEK: u8 = 0x04;
/// Function 06h: writes sectors.
const FUNCTION_WRITE: u8 = 0x06;
/// Function 07h: reads sectors without storing the data.
const FUNCTION_VERIFY: u8 = 0x07;
/// Function 09h: reads the ID field of sector 1.
const FUNCTION_READ_ID: u8 = 0x09;

/// MB8877 command RESTORE at the fastest step rate.
const COMMAND_RESTORE: u8 = 0x00;
/// MB8877 command SEEK at the fastest step rate.
const COMMAND_SEEK: u8 = 0x10;
/// MB8877 command READ SECTOR of one sector without a side compare.
const COMMAND_READ_SECTOR: u8 = 0x80;
/// MB8877 command WRITE SECTOR of one sector without a side compare.
const COMMAND_WRITE_SECTOR: u8 = 0xA0;
/// MB8877 command READ ADDRESS.
const COMMAND_READ_ADDRESS: u8 = 0xC0;
/// MB8877 command FORCE INTERRUPT without an interrupt.
const COMMAND_FORCE_INTERRUPT: u8 = 0xD0;

/// MB8877 status bit: the drive is not ready.
const STATUS_NOT_READY: u8 = 0x80;
/// MB8877 status bit: the disk is write protected.
const STATUS_WRITE_PROTECT: u8 = 0x40;
/// MB8877 status bit: no ID field matches.
const STATUS_RECORD_NOT_FOUND: u8 = 0x10;
/// MB8877 status bit: CRC error.
const STATUS_CRC_ERROR: u8 = 0x08;
/// MB8877 status bit: the DMA controller missed a byte.
const STATUS_LOST_DATA: u8 = 0x04;

/// Drive status bit: disk change.
const DRIVE_STATUS_DISK_CHANGED: u8 = 0x01;

/// Drive control bit: MFM.
const CONTROL_MFM: u8 = 0x02;
/// Drive control bit: side 1.
const CONTROL_SIDE_1: u8 = 0x04;
/// Drive control bit: motor.
const CONTROL_MOTOR: u8 = 0x10;
/// Drive control bit: 1 MHz controller clock.
const CONTROL_CLOCK_1_MHZ: u8 = 0x20;
/// Drive control value of the head positioning. The controller steps at its
/// highest rate with the 2 MHz clock.
const CONTROL_POSITIONING: u8 = CONTROL_MOTOR | CONTROL_MFM;

/// Drive select bits of the 1 MB mode at 360 rpm.
const SELECT_HIGH_DENSITY: u8 = 0x40;
/// Drive select bits of the 640 KB mode at 300 rpm.
const SELECT_DOUBLE_DENSITY: u8 = 0x00;
/// Drive select bits of the 1.44 MB mode at 300 rpm.
const SELECT_HIGH_CAPACITY: u8 = 0xC0;

/// uPD71071 mode of a verify in single mode.
const DMA_MODE_VERIFY: u8 = 0x40;
/// uPD71071 mode of a transfer from the disk to the memory in single mode.
const DMA_MODE_READ: u8 = 0x44;
/// uPD71071 mode of a transfer from the memory to the disk in single mode.
const DMA_MODE_WRITE: u8 = 0x48;

/// Limit of the wait for a ready drive in 10 ms. A drive is ready 484 ms after
/// a motor start or a speed change.
const READY_LIMIT: u8 = 60;
/// Limit of the head positioning in 10 ms. 255 steps take 765 ms.
const POSITIONING_LIMIT: u8 = 100;
/// Limit of a sector command in 10 ms. A search takes at most five revolutions.
const SECTOR_LIMIT: u8 = 250;
/// Limit of an ID field read in 10 ms. Each ID field passes the head once in a
/// revolution of 200 ms.
const READ_ID_LIMIT: u8 = 25;
/// Settle time of the head after a positioning in milliseconds.
const SETTLE_MILLISECONDS: u8 = 36;

/// ID field reads for one sector of a transfer.
const ID_READS: u8 = 64;
/// Time of the search for sector 1 in milliseconds. All ID fields of a track pass
/// the head in this time. The search ends with the first ID field after it, within
/// about two revolutions.
const ID_SEARCH_MILLISECONDS: u64 = 320;
/// Innermost cylinder that the drives reach.
const LAST_CYLINDER: u8 = 81;

save_state::runtime_state_enum! {
/// Recording format of a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum FloppyFormat {
    /// 1 MB, MFM.
    #[default]
    HighDensityMfm = 0,
    /// 640 KB or 720 KB, MFM.
    DoubleDensityMfm = 1,
    /// 1.44 MB, MFM.
    HighCapacityMfm = 2,
    /// 1 MB, FM.
    HighDensityFm = 3,
    /// 640 KB or 720 KB, FM.
    DoubleDensityFm = 4,
}}

impl FloppyFormat {
    /// All formats in the order in which the disk BIOS tries them.
    const ALL: [Self; 5] = [
        Self::HighDensityMfm,
        Self::DoubleDensityMfm,
        Self::HighCapacityMfm,
        Self::HighDensityFm,
        Self::DoubleDensityFm,
    ];

    /// Returns the format of a code of the call frame. An unknown code gives the
    /// default format.
    pub(super) fn from_code(code: u8) -> Self {
        Self::ALL
            .into_iter()
            .find(|&format| format as u8 == code)
            .unwrap_or_default()
    }

    /// Returns the bit of the format in the set of the tried formats.
    const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// Returns the drive select bits of the drive mode.
    const fn drive_mode(self) -> u8 {
        match self {
            Self::HighDensityMfm | Self::HighDensityFm => SELECT_HIGH_DENSITY,
            Self::DoubleDensityMfm | Self::DoubleDensityFm => SELECT_DOUBLE_DENSITY,
            Self::HighCapacityMfm => SELECT_HIGH_CAPACITY,
        }
    }

    /// Returns the drive control value of a disk access with `head`.
    const fn access_control(self, head: u8) -> u8 {
        let format = match self {
            Self::HighDensityMfm | Self::HighCapacityMfm => CONTROL_MFM,
            Self::DoubleDensityMfm => CONTROL_MFM | CONTROL_CLOCK_1_MHZ,
            Self::HighDensityFm => 0,
            Self::DoubleDensityFm => CONTROL_CLOCK_1_MHZ,
        };
        let side = if head & 1 != 0 { CONTROL_SIDE_1 } else { 0 };
        CONTROL_MOTOR | format | side
    }
}

/// Step of a floppy call. A step evaluates the script that the step before it
/// wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum FloppyStep {
    /// Selects the drive in the format of the frame and starts its motor.
    SelectDrive = 0,
    /// The drive is ready.
    DriveReady = 1,
    /// The head is on cylinder 0.
    Restored = 2,
    /// The head is on the cylinder of the frame.
    Seeked = 3,
    /// The ID field is in the frame.
    IdRead = 4,
    /// The sector transfer ended.
    Transferred = 5,
    /// The controller stopped after a command that passed its limit.
    Aborted = 6,
}

impl FloppyStep {
    /// All steps.
    const ALL: [Self; 7] = [
        Self::SelectDrive,
        Self::DriveReady,
        Self::Restored,
        Self::Seeked,
        Self::IdRead,
        Self::Transferred,
        Self::Aborted,
    ];

    /// Returns the step of a code of the call frame. An unknown code begins the
    /// call again.
    pub(super) fn from_code(code: u8) -> Self {
        Self::ALL
            .into_iter()
            .find(|&step| step as u8 == code)
            .unwrap_or(Self::SelectDrive)
    }
}

/// A floppy call that runs its next step.
struct FloppyCall {
    frame: FloppyCallFrame,
    script: FloppyScript,
    finished: bool,
}

impl FloppyCall {
    /// Returns the function code.
    const fn function(&self) -> u8 {
        self.frame.ax.to_le_bytes()[1]
    }

    /// Returns the drive number.
    fn drive(&self) -> usize {
        usize::from(self.frame.ax & 0x03)
    }

    /// Selects the drive in the format of the frame, starts its motor and waits
    /// until it is ready. The track register gets a known `cylinder` of its head.
    fn select_drive(&mut self, cylinder: Option<u8>) {
        let mode = self.frame.format.drive_mode();
        let select = 1 << self.drive();
        self.script.write_port(FloppyPort::DriveSelect, mode);
        self.script
            .write_port(FloppyPort::DriveSelect, mode | select);
        if let Some(cylinder) = cylinder {
            self.script.write_port(FloppyPort::Track, cylinder);
        }
        self.script
            .write_port(FloppyPort::DriveControl, CONTROL_POSITIONING);
        self.script.await_ready(READY_LIMIT);
        self.frame.step = FloppyStep::DriveReady;
    }

    /// Stops the running command of the controller and its DMA channel.
    fn stop_command(&mut self) {
        self.script
            .write_port(FloppyPort::Command, COMMAND_FORCE_INTERRUPT);
        self.script.mask_dma();
    }

    /// Stops a command that passed its limit and waits until the drive is ready.
    fn abort(&mut self) {
        self.stop_command();
        self.script.await_ready(READY_LIMIT);
        self.frame.step = FloppyStep::Aborted;
    }

    /// Positions the head on cylinder 0.
    fn restore(&mut self) {
        self.script
            .write_port(FloppyPort::DriveControl, CONTROL_POSITIONING);
        self.script.write_port(FloppyPort::Command, COMMAND_RESTORE);
        self.script.await_idle(POSITIONING_LIMIT);
        self.script.delay(SETTLE_MILLISECONDS);
        self.frame.step = FloppyStep::Restored;
    }

    /// Positions the head from a cylinder on the cylinder of the frame.
    fn seek(&mut self, from: u8) {
        self.script
            .write_port(FloppyPort::DriveControl, CONTROL_POSITIONING);
        self.script.write_port(FloppyPort::Track, from);
        self.script
            .write_port(FloppyPort::Data, self.frame.cylinder);
        self.script.write_port(FloppyPort::Command, COMMAND_SEEK);
        self.script.await_idle(POSITIONING_LIMIT);
        self.script.delay(SETTLE_MILLISECONDS);
        self.frame.step = FloppyStep::Seeked;
    }

    /// Writes the drive control register for a disk access with the head of the
    /// frame.
    fn select_head(&mut self) {
        let control = self.frame.format.access_control(self.frame.head);
        self.script.write_port(FloppyPort::DriveControl, control);
    }

    /// Reads the next ID field for a transfer into the frame. A transfer has a
    /// limited number of these reads for each sector.
    fn read_transfer_id(&mut self) {
        if self.frame.id_reads == 0 {
            self.finish(DiskStatus::HardError(DETAIL_RECORD_NOT_FOUND));
            return;
        }
        self.frame.id_reads -= 1;
        self.read_id();
    }

    /// Reads the next ID field on the track into the frame.
    fn read_id(&mut self) {
        self.frame.dma_address = ID_BUFFER_ADDRESS;
        self.select_head();
        self.script.program_dma(DMA_MODE_READ);
        self.script
            .write_port(FloppyPort::Command, COMMAND_READ_ADDRESS);
        self.script.await_idle(READ_ID_LIMIT);
        self.script.mask_dma();
        self.frame.step = FloppyStep::IdRead;
    }

    /// Transfers the sector of the frame.
    fn transfer_sector(&mut self) {
        let (mode, command) = match self.function() {
            FUNCTION_WRITE => (DMA_MODE_WRITE, COMMAND_WRITE_SECTOR),
            FUNCTION_VERIFY => (DMA_MODE_VERIFY, COMMAND_READ_SECTOR),
            _ => (DMA_MODE_READ, COMMAND_READ_SECTOR),
        };
        self.frame.dma_address = self.frame.buffer_address;
        self.select_head();
        self.script
            .write_port(FloppyPort::Track, self.frame.cylinder);
        self.script
            .write_port(FloppyPort::Sector, self.frame.record);
        self.script.program_dma(mode);
        self.script.write_port(FloppyPort::Command, command);
        self.script.await_idle(SECTOR_LIMIT);
        self.script.mask_dma();
        self.frame.step = FloppyStep::Transferred;
    }

    /// Ends the call with a status.
    fn finish(&mut self, status: DiskStatus) {
        let (code, detail) = status.registers();
        let [device, _] = self.frame.ax.to_le_bytes();
        self.frame.ax = u16::from_le_bytes([device, code]);
        self.frame.cx = detail.unwrap_or(self.frame.cx);
        self.frame.carry = code != 0;
        self.script.finish();
        self.finished = true;
    }
}

impl<T: TraceSink> TownsBus<T> {
    /// Writes the frame of a floppy call that runs in steps. The stub returns
    /// into the script interpreter. `near_return` is the stack pointer at the
    /// near return address of the stub, and `caller_stack` the one at the far
    /// return address of the caller.
    pub(super) fn start_floppy_call(
        &mut self,
        cpu: &impl Cpu,
        near_return: u16,
        caller_stack: u16,
    ) {
        let [record, head] = cpu.dx().to_le_bytes();
        let drive = usize::from(cpu.al() & 0x03);
        let cylinder = if cpu.ah() == FUNCTION_RESTORE {
            0
        } else {
            cpu.cl()
        };
        self.follow_floppy_track_register(drive);
        self.bios_state.floppy_id_search_end = None;
        self.save_floppy_caller(cpu, caller_stack);
        self.store_floppy_frame(&FloppyCallFrame {
            step: FloppyStep::SelectDrive,
            input: 0,
            timed_out: false,
            repositioned: false,
            unreadable: false,
            record_missing: false,
            format: self.bios_state.floppy_formats[drive],
            tried_formats: 0,
            id_reads: ID_READS,
            cylinder,
            head,
            record,
            dma_address: 0,
            buffer_address: buffer_address(cpu),
            ax: cpu.ax(),
            bx: cpu.bx(),
            cx: cpu.cx(),
            carry: false,
        });
        let address = cpu
            .segment_base(SegmentRegister::SS)
            .wrapping_add(u32::from(near_return));
        let interpreter = self.stub_metadata(METADATA_FLOPPY_CALL);
        self.hle_write_word(address, interpreter);
    }

    /// Takes the head position of the drive of the last call from the track
    /// register, which a SEEK of a program updates. The register then belongs to
    /// `drive`. A program that selected another drive leaves all positions unknown.
    fn follow_floppy_track_register(&mut self, drive: usize) {
        let selected = self.fdc.drive_number();
        let track = self.fdc.read_track_register();
        match self.bios_state.floppy_drive {
            Some(last) if usize::from(last) == selected => {
                let cylinder = &mut self.bios_state.floppy_cylinders[selected];
                *cylinder = cylinder.and((track <= LAST_CYLINDER).then_some(track));
            }
            Some(_) => self.bios_state.floppy_cylinders = Default::default(),
            None => {}
        }
        self.bios_state.floppy_drive = Some(drive as u8);
    }

    /// Forgets the format of each disk and the cylinder of each head.
    pub(super) fn forget_floppy_drives(&mut self) {
        self.bios_state.floppy_formats = Default::default();
        self.bios_state.floppy_format_confirmed = Default::default();
        self.bios_state.floppy_cylinders = Default::default();
        self.bios_state.floppy_drive = None;
    }

    /// Runs the next step of the floppy call (vector FAh) and writes the script
    /// for the stub. The last step traces the exit of the disk BIOS.
    pub(super) fn hle_floppy_step(&mut self) {
        let mut call = FloppyCall {
            frame: self.load_floppy_frame(),
            script: FloppyScript::new(),
            finished: false,
        };
        let [device, function] = call.frame.ax.to_le_bytes();
        while call.script.is_empty() {
            self.advance_floppy_call(&mut call);
        }
        call.frame.timed_out = false;
        self.store_floppy_frame(&call.frame);
        self.store_floppy_script(&call.script);
        if call.finished {
            self.trace_bios_call(
                VECTOR_DISK_BIOS,
                Some(u64::from(function)),
                Some(u64::from(device)),
                TraceCallPhase::Exit,
                Some(u64::from(call.frame.ax)),
            );
        }
    }

    /// Evaluates the last script of the call and continues the call.
    fn advance_floppy_call(&mut self, call: &mut FloppyCall) {
        let drive = call.drive();
        match call.frame.step {
            FloppyStep::SelectDrive => {
                call.select_drive(self.bios_state.floppy_cylinders[drive]);
            }
            FloppyStep::DriveReady if call.frame.timed_out => {
                call.finish(DiskStatus::HardError(DETAIL_NOT_READY));
            }
            FloppyStep::DriveReady => self.accept_ready_drive(call),
            FloppyStep::Restored | FloppyStep::Seeked | FloppyStep::Transferred
                if call.frame.timed_out =>
            {
                self.bios_state.floppy_cylinders[drive] = None;
                call.abort();
            }
            FloppyStep::Restored => {
                self.bios_state.floppy_cylinders[drive] = Some(0);
                if call.function() == FUNCTION_RESTORE {
                    call.finish(DiskStatus::Ok);
                } else {
                    self.position_floppy_head(call);
                }
            }
            FloppyStep::Seeked => {
                let cylinder = call.frame.cylinder;
                self.bios_state.floppy_cylinders[drive] =
                    (cylinder <= LAST_CYLINDER).then_some(cylinder);
                self.access_floppy_track(call);
            }
            FloppyStep::IdRead => self.accept_floppy_id(call),
            FloppyStep::Transferred => self.accept_floppy_sector(call),
            FloppyStep::Aborted => {
                let detail = if call.frame.timed_out {
                    DETAIL_NOT_READY
                } else {
                    DETAIL_TIME_OUT
                };
                call.finish(DiskStatus::HardError(detail));
            }
        }
    }

    /// Takes the disk change of a ready drive and positions the head.
    fn accept_ready_drive(&mut self, call: &mut FloppyCall) {
        if call.frame.input & DRIVE_STATUS_DISK_CHANGED != 0 {
            self.bios_state.floppy_format_confirmed[call.drive()] = false;
        }
        match call.function() {
            FUNCTION_RESTORE => call.restore(),
            _ if call.frame.cx > u16::from(u8::MAX) => call.finish(DiskStatus::Device),
            _ => self.position_floppy_head(call),
        }
    }

    /// Positions the head on the cylinder of the frame and continues there.
    /// Function 04h always issues a SEEK, which also takes the disk change.
    fn position_floppy_head(&mut self, call: &mut FloppyCall) {
        match self.bios_state.floppy_cylinders[call.drive()] {
            None => call.restore(),
            Some(cylinder)
                if cylinder == call.frame.cylinder && call.function() != FUNCTION_SEEK =>
            {
                self.access_floppy_track(call);
            }
            Some(cylinder) => call.seek(cylinder),
        }
    }

    /// Runs the function with the head on its cylinder. An ID field confirms the
    /// format of the disk first.
    fn access_floppy_track(&mut self, call: &mut FloppyCall) {
        let confirmed = self.bios_state.floppy_format_confirmed[call.drive()];
        match call.function() {
            FUNCTION_SEEK => call.finish(DiskStatus::Ok),
            FUNCTION_READ_ID if call.frame.head > 1 => {
                call.finish(DiskStatus::HardError(DETAIL_RECORD_NOT_FOUND));
            }
            FUNCTION_READ_ID => self.search_first_sector(call),
            _ if confirmed || call.frame.unreadable => call.transfer_sector(),
            _ => call.read_transfer_id(),
        }
    }

    /// Reads the next ID field for function 09h until the time of the search ends.
    fn search_first_sector(&mut self, call: &mut FloppyCall) {
        let now = self.current_cycle;
        let duration = u64::from(self.clocks.cpu_clock_hz) * ID_SEARCH_MILLISECONDS / 1_000;
        let end = *self
            .bios_state
            .floppy_id_search_end
            .get_or_insert(now + duration);
        if now < end {
            call.read_id();
        } else {
            call.finish(DiskStatus::HardError(DETAIL_RECORD_NOT_FOUND));
        }
    }

    /// Evaluates a read of an ID field.
    fn accept_floppy_id(&mut self, call: &mut FloppyCall) {
        let drive = call.drive();
        if !call.frame.timed_out && call.frame.input & STATUS_NOT_READY != 0 {
            call.finish(DiskStatus::HardError(DETAIL_NOT_READY));
            return;
        }
        if call.frame.timed_out || call.frame.input & STATUS_RECORD_NOT_FOUND != 0 {
            self.try_next_floppy_format(call);
            return;
        }
        self.bios_state.floppy_formats[drive] = call.frame.format;
        self.bios_state.floppy_format_confirmed[drive] = true;
        if call.frame.tried_formats != 0 {
            call.frame.tried_formats = 0;
            call.frame.record_missing = false;
        }
        let id = self.read_buffer(ID_BUFFER_ADDRESS, 4);
        let [cylinder, head, record, size_code] = [id[0], id[1], id[2], id[3]];
        if cylinder != call.frame.cylinder && !call.frame.repositioned {
            call.frame.repositioned = true;
            call.frame.record_missing = false;
            self.bios_state.floppy_cylinders[drive] = None;
            self.bios_state.floppy_id_search_end = None;
            self.position_floppy_head(call);
        } else if call.function() == FUNCTION_READ_ID
            && [cylinder, head, record] == [call.frame.cylinder, call.frame.head, 1]
        {
            let id = [cylinder, head, record, size_code, 0, 0];
            self.write_buffer(call.frame.buffer_address, &id);
            call.finish(DiskStatus::Ok);
        } else if call.frame.record_missing {
            call.finish(DiskStatus::HardError(DETAIL_RECORD_NOT_FOUND));
        } else {
            self.access_floppy_track(call);
        }
    }

    /// Selects the next format after a format without an answer. A write without
    /// a format left runs once and reports the write protection of the disk.
    fn try_next_floppy_format(&mut self, call: &mut FloppyCall) {
        let drive = call.drive();
        if call.frame.timed_out {
            call.stop_command();
        }
        self.bios_state.floppy_id_search_end = None;
        call.frame.tried_formats |= call.frame.format.bit();
        self.bios_state.floppy_format_confirmed[drive] = false;
        let cylinder = self.bios_state.floppy_cylinders[drive];
        let next = FloppyFormat::ALL.into_iter().find(|&format| {
            call.frame.tried_formats & format.bit() == 0
                && (format != FloppyFormat::HighCapacityMfm
                    || self.model.three_mode_floppy_drives())
        });
        match next {
            Some(format) => {
                call.frame.format = format;
                call.select_drive(cylinder);
            }
            None if call.function() == FUNCTION_WRITE && !call.frame.record_missing => {
                call.frame.unreadable = true;
                call.frame.format = self.bios_state.floppy_formats[drive];
                call.select_drive(cylinder);
            }
            None => call.finish(DiskStatus::HardError(DETAIL_RECORD_NOT_FOUND)),
        }
    }

    /// Evaluates a sector transfer and continues with the next sector.
    fn accept_floppy_sector(&mut self, call: &mut FloppyCall) {
        let status = call.frame.input;
        let detail = if status & STATUS_NOT_READY != 0 {
            Some(DETAIL_NOT_READY)
        } else if call.function() == FUNCTION_WRITE && status & STATUS_WRITE_PROTECT != 0 {
            Some(DETAIL_WRITE_PROTECTED)
        } else if status & STATUS_CRC_ERROR != 0 {
            Some(DETAIL_MEDIA_ERROR)
        } else if status & STATUS_LOST_DATA != 0 {
            Some(DETAIL_LOST_DATA)
        } else if status & STATUS_RECORD_NOT_FOUND != 0 && call.frame.unreadable {
            Some(DETAIL_RECORD_NOT_FOUND)
        } else {
            None
        };
        if let Some(detail) = detail {
            call.finish(DiskStatus::HardError(detail));
            return;
        }
        if status & STATUS_RECORD_NOT_FOUND != 0 {
            call.frame.record_missing = true;
            call.frame.tried_formats = 0;
            call.read_transfer_id();
            return;
        }
        call.frame.bx -= 1;
        if call.frame.bx == 0 {
            call.finish(DiskStatus::Ok);
            return;
        }
        call.frame.buffer_address = self.dmac[DMA_MAIN].address(FDC_DMA_CHANNEL);
        call.frame.id_reads = ID_READS;
        self.advance_floppy_record(call);
        self.position_floppy_head(call);
    }

    /// Advances the frame to the next sector: the sector number up to the end of
    /// the track, then the head, then the cylinder.
    fn advance_floppy_record(&mut self, call: &mut FloppyCall) {
        let frame = &mut call.frame;
        let sectors =
            self.floppy_sectors_per_track(usize::from(frame.ax & 0x03), frame.cylinder, frame.head);
        frame.record = frame.record.wrapping_add(1);
        if usize::from(frame.record) > sectors {
            frame.record = 1;
            frame.head += 1;
            if frame.head > 1 {
                frame.head = 0;
                frame.cylinder = frame.cylinder.wrapping_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, Cpu, MediaBacking};
    use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};

    use super::{
        super::{
            disk::tests::{BUFFER, call},
            floppy_script::tests::{run_disk_bios, run_disk_bios_with},
            tests::{hle_bus, hle_bus_of, real_mode_cpu},
        },
        *,
    };
    use crate::{TownsModel, bus::IRQ_FDC};

    /// Layout of a disk.
    #[derive(Clone, Copy)]
    struct DiskFormat {
        media_type: D88MediaType,
        sectors: u8,
        size_code: u8,
        mfm_flag: u8,
    }

    impl DiskFormat {
        /// Returns the bytes of a sector.
        fn sector_bytes(&self) -> usize {
            128 << self.size_code
        }

        /// Builds the sectors of a track. The bytes of a sector hold
        /// [`fill`].
        fn track(&self, cylinder: u8, head: u8) -> Vec<D88Sector> {
            (1..=self.sectors)
                .map(|record| D88Sector {
                    cylinder,
                    head,
                    record,
                    size_code: self.size_code,
                    sector_count: u16::from(self.sectors),
                    mfm_flag: self.mfm_flag,
                    deleted: 0x00,
                    status: 0x00,
                    reserved: [0; 5],
                    data: vec![fill(cylinder, head, record); self.sector_bytes()],
                    source_offset: None,
                })
                .collect()
        }

        /// Builds a disk of [`CYLINDERS`] cylinders. `change` adapts the sectors.
        fn disk(&self, change: impl Fn(&mut D88Sector)) -> FloppyImage {
            let mut tracks: Vec<_> = (0..CYLINDERS)
                .flat_map(|cylinder| [(cylinder, 0), (cylinder, 1)])
                .map(|(cylinder, head)| Some(self.track(cylinder, head)))
                .collect();
            tracks.iter_mut().flatten().flatten().for_each(change);
            self.image(tracks)
        }

        /// Builds a disk of the given tracks.
        fn image(&self, tracks: Vec<Option<Vec<D88Sector>>>) -> FloppyImage {
            let disk = D88Disk::from_tracks(String::new(), false, self.media_type, tracks);
            FloppyImage::from_d88(disk)
        }
    }

    /// Cylinders of the test disks.
    const CYLINDERS: u8 = 12;

    /// 1.23 MB format.
    const FORMAT_2HD: DiskFormat = DiskFormat {
        media_type: D88MediaType::Disk2HD,
        sectors: 8,
        size_code: 3,
        mfm_flag: 0x00,
    };

    /// 720 KB format.
    const FORMAT_2DD: DiskFormat = DiskFormat {
        media_type: D88MediaType::Disk2DD,
        sectors: 9,
        size_code: 2,
        mfm_flag: 0x00,
    };

    /// 1.44 MB format.
    const FORMAT_HIGH_CAPACITY: DiskFormat = DiskFormat {
        media_type: D88MediaType::Disk2HD,
        sectors: 18,
        size_code: 2,
        mfm_flag: 0x00,
    };

    /// 1 MB format in FM.
    const FORMAT_2HD_FM: DiskFormat = DiskFormat {
        media_type: D88MediaType::Disk2HD,
        sectors: 26,
        size_code: 0,
        mfm_flag: 0x40,
    };

    /// Every machine with a floppy drive.
    const MODELS: [TownsModel; 3] = [
        TownsModel::FmTowns,
        TownsModel::FmTownsIICx,
        TownsModel::FmTownsIIMx,
    ];

    /// Returns the data byte of a sector.
    fn fill(cylinder: u8, head: u8, record: u8) -> u8 {
        cylinder << 4 ^ head << 7 ^ record
    }

    /// Builds an FM Towns II MX with a disk in drive 0.
    fn bus_with(image: FloppyImage) -> TownsBus {
        let mut bus = hle_bus();
        bus.insert_floppy_backed(0, image, MediaBacking::Ram);
        bus
    }

    /// Calls the disk BIOS and returns AH, BX and CX. CF matches AH.
    fn result(bus: &mut TownsBus, registers: [u16; 4]) -> (u8, u16, u16) {
        let [ax, bx, cx, dx] = registers;
        let cpu = call(bus, ax, bx, cx, dx);
        assert_eq!(cpu.al(), ax as u8);
        assert_eq!(cpu.dx(), dx);
        assert_eq!(cpu.flags() & 1, u16::from(cpu.ah() != 0));
        (cpu.ah(), cpu.bx(), cpu.cx())
    }

    /// Fills the transfer buffer.
    fn fill_buffer(bus: &mut TownsBus, length: usize, value: u8) {
        for address in BUFFER..BUFFER + length as u32 {
            bus.poke_byte(address, value);
        }
    }

    /// Returns the bytes of the transfer buffer.
    fn buffer(bus: &mut TownsBus, length: usize) -> Vec<u8> {
        (BUFFER..BUFFER + length as u32)
            .map(|address| bus.peek_byte(address))
            .collect()
    }

    /// Returns the time since `start` in milliseconds.
    fn milliseconds_since(bus: &TownsBus, start: u64) -> u64 {
        (bus.current_cycle - start) * 1_000 / u64::from(bus.clocks.cpu_clock_hz)
    }

    #[test]
    fn each_model_transfers_its_formats_without_a_drive_mode_from_the_caller() {
        for model in MODELS {
            let mut formats = vec![FORMAT_2HD, FORMAT_2DD, FORMAT_2HD_FM];
            if model == TownsModel::FmTownsIIMx {
                formats.push(FORMAT_HIGH_CAPACITY);
            }
            for format in formats {
                let mut bus = hle_bus_of(model);
                bus.insert_floppy_backed(0, format.disk(|_| {}), MediaBacking::Ram);
                let length = format.sector_bytes();
                let last = u16::from(format.sectors);
                assert_eq!(
                    result(&mut bus, [0x0520, 3, 2, 0x0100 | last]),
                    (0, 0, 2),
                    "{model} {last}"
                );
                let expected = [
                    vec![fill(2, 1, format.sectors); length],
                    vec![fill(3, 0, 1); length],
                    vec![fill(3, 0, 2); length],
                ]
                .concat();
                assert_eq!(buffer(&mut bus, 3 * length), expected);

                fill_buffer(&mut bus, length, 0x77);
                assert_eq!(result(&mut bus, [0x0620, 1, 5, 0x0002]), (0, 0, 5));
                let (data, _) = bus.fdc.read_sector_direct(0, 5, 0, 2).expect("sector");
                assert_eq!(data, vec![0x77; length]);
                assert_eq!(bus.pic.chips[0].irr & (1 << IRQ_FDC), 0);
            }
        }
    }

    #[test]
    fn only_the_mx_reads_a_high_capacity_disk() {
        for model in MODELS {
            let mut bus = hle_bus_of(model);
            bus.insert_floppy_backed(0, FORMAT_HIGH_CAPACITY.disk(|_| {}), MediaBacking::Ram);
            let expected = match model {
                TownsModel::FmTowns | TownsModel::FmTownsIICx => (0x80, 1, DETAIL_RECORD_NOT_FOUND),
                TownsModel::FmTownsIIMx => (0, 0, 0),
            };
            assert_eq!(result(&mut bus, [0x0520, 1, 0, 1]), expected, "{model}");
        }
    }

    #[test]
    fn the_drive_mode_of_the_caller_has_no_effect_on_a_readable_disk() {
        let mut bus = bus_with(FORMAT_2DD.disk(|_| {}));
        assert_eq!(result(&mut bus, [0x0020, 0x0208, 0, 0x0003]).0, 0);
        assert_eq!(result(&mut bus, [0x0520, 2, 1, 0x0009]), (0, 0, 1));
        assert_eq!(bus.peek_byte(BUFFER + 512), fill(1, 1, 1));
    }

    #[test]
    fn a_new_disk_of_another_format_is_read_after_the_change() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        assert_eq!(result(&mut bus, [0x0520, 1, 0, 1]), (0, 0, 0));
        for format in [FORMAT_2DD, FORMAT_HIGH_CAPACITY, FORMAT_2HD] {
            bus.insert_floppy_backed(0, format.disk(|_| {}), MediaBacking::Ram);
            let arrival = bus.fdc.arrival_cycle().expect("the disk arrives");
            crate::bus::floppy::tests::advance_to(&mut bus, arrival);
            assert_eq!(result(&mut bus, [0x0520, 1, 1, 2]), (0, 0, 1));
            assert_eq!(bus.peek_byte(BUFFER), fill(1, 0, 2));
        }
    }

    #[test]
    fn the_sectors_of_a_track_pass_in_one_revolution() {
        for (format, revolution) in [
            (FORMAT_2HD, 167),
            (FORMAT_2DD, 200),
            (FORMAT_HIGH_CAPACITY, 200),
        ] {
            let mut bus = bus_with(format.disk(|_| {}));
            assert_eq!(result(&mut bus, [0x0520, 1, 0, 1]).0, 0);
            let start = bus.current_cycle;
            let left = u16::from(format.sectors) - 1;
            assert_eq!(result(&mut bus, [0x0520, left, 0, 2]), (0, 0, 0));
            assert!(milliseconds_since(&bus, start) < revolution);
        }
    }

    #[test]
    fn an_empty_drive_ends_with_the_ready_limit() {
        for function in [0x03, 0x04, 0x05, 0x06, 0x07, 0x09] {
            let mut bus = hle_bus();
            let start = bus.current_cycle;
            let registers = [function << 8 | 0x21, 3, 0, 1];
            assert_eq!(result(&mut bus, registers), (0x80, 3, DETAIL_NOT_READY));
            assert_eq!(milliseconds_since(&bus, start), 600);
        }
    }

    #[test]
    fn invalid_parameters_report_their_status() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        for function in [0x05, 0x06, 0x07] {
            let ax = function << 8 | 0x20;
            assert_eq!(result(&mut bus, [ax, 0, 0x100, 0x0201]), (0, 0, 0x100));
            assert_eq!(result(&mut bus, [ax, 1, 0x100, 1]), (2, 1, 0x100));
            assert_eq!(result(&mut bus, [ax, 1, 0, 0x0201]), (2, 1, 0));
        }
        for function in [0x04, 0x09] {
            let ax = function << 8 | 0x20;
            assert_eq!(result(&mut bus, [ax, 1, 0x100, 1]), (2, 1, 0x100));
        }
        assert_eq!(result(&mut bus, [0x0320, 1, 0x100, 1]), (0, 1, 0x100));
        assert_eq!(result(&mut bus, [0x0A20, 1, 0, 1]), (1, 1, 0));
    }

    #[test]
    fn a_missing_sector_reports_the_sectors_that_are_left() {
        let mut bus = bus_with(FORMAT_2HD.disk(|sector| {
            if (sector.cylinder, sector.head, sector.record) == (0, 0, 4) {
                sector.record = 0x44;
            }
        }));
        for function in [0x05, 0x06, 0x07] {
            let registers = [function << 8 | 0x20, 5, 0, 2];
            let expected = (0x80, 3, DETAIL_RECORD_NOT_FOUND);
            assert_eq!(result(&mut bus, registers), expected);
        }
    }

    #[test]
    fn a_defective_sector_reports_a_crc_error_after_its_data() {
        const DATA_CRC_ERROR: u8 = 0xB0;
        let mut bus = bus_with(FORMAT_2HD.disk(|sector| {
            if (sector.cylinder, sector.record) == (0, 2) {
                sector.status = DATA_CRC_ERROR;
            }
        }));
        let expected = (0x80, 2, DETAIL_MEDIA_ERROR);
        assert_eq!(result(&mut bus, [0x0520, 3, 0, 1]), expected);
        assert_eq!(bus.peek_byte(BUFFER + 1024), fill(0, 0, 2));
        assert_eq!(result(&mut bus, [0x0720, 3, 0, 1]), expected);
    }

    #[test]
    fn a_protected_disk_rejects_a_write() {
        for tracks in [vec![Some(FORMAT_2DD.track(0, 0))], vec![None]] {
            let mut image = FORMAT_2DD.image(tracks);
            image.write_protected = true;
            let mut bus = bus_with(image);
            let expected = (0x80, 2, DETAIL_WRITE_PROTECTED);
            assert_eq!(result(&mut bus, [0x0620, 2, 0, 1]), expected);
        }
    }

    #[test]
    fn an_unformatted_disk_has_no_sector() {
        let mut bus = bus_with(FORMAT_2HD.image(vec![None]));
        for function in [0x05, 0x06, 0x07, 0x09] {
            let registers = [function << 8 | 0x20, 1, 0, 1];
            let expected = (0x80, 1, DETAIL_RECORD_NOT_FOUND);
            assert_eq!(result(&mut bus, registers), expected);
        }
        assert_eq!(result(&mut bus, [0x0420, 1, 5, 1]), (0, 1, 5));
    }

    #[test]
    fn a_wrong_head_number_reads_and_has_no_id_of_the_head() {
        let mut bus = bus_with(FORMAT_2HD.disk(|sector| sector.head = 0));
        assert_eq!(result(&mut bus, [0x0520, 1, 1, 0x0103]), (0, 0, 1));
        assert_eq!(bus.peek_byte(BUFFER), fill(1, 1, 3));
        let expected = (0x80, 1, DETAIL_RECORD_NOT_FOUND);
        assert_eq!(result(&mut bus, [0x0920, 1, 1, 0x0100]), expected);
    }

    #[test]
    fn a_verify_keeps_the_memory() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        fill_buffer(&mut bus, 2048, 0x99);
        assert_eq!(result(&mut bus, [0x0720, 2, 0, 1]), (0, 0, 0));
        assert_eq!(buffer(&mut bus, 2048), vec![0x99; 2048]);
    }

    #[test]
    fn the_id_function_returns_the_id_of_sector_1() {
        for (format, size_code) in [(FORMAT_2HD, 3), (FORMAT_2DD, 2), (FORMAT_2HD_FM, 0)] {
            let mut bus = bus_with(format.disk(|_| {}));
            fill_buffer(&mut bus, 7, 0x99);
            assert_eq!(result(&mut bus, [0x0920, 5, 7, 0x0105]), (0, 5, 7));
            assert_eq!(buffer(&mut bus, 7), [7, 1, 1, size_code, 0, 0, 0x99]);

            fill_buffer(&mut bus, 7, 0x99);
            for dx in [0x0200, 0xFF00] {
                let expected = (0x80, 5, DETAIL_RECORD_NOT_FOUND);
                assert_eq!(result(&mut bus, [0x0920, 5, 7, dx]), expected);
            }
            assert_eq!(buffer(&mut bus, 7), [0x99; 7]);
        }
    }

    /// Runs a command of a program on the controller for at most a revolution.
    fn run_command(bus: &mut TownsBus, command: u8) {
        bus.io_write_byte(0x0200, command);
        let end = bus.current_cycle + u64::from(bus.clocks.cpu_clock_hz) / 5;
        crate::bus::floppy::tests::advance_to(bus, end);
        assert_eq!(bus.io_read_byte(0x0200) & 0x01, 0, "the controller is idle");
    }

    /// Runs a SEEK of a program.
    fn seek(bus: &mut TownsBus, cylinder: u8) {
        bus.io_write_byte(0x0206, cylinder);
        run_command(bus, COMMAND_SEEK);
    }

    /// Returns the cylinder in the next ID field under the head of the selected
    /// drive.
    fn head_cylinder(bus: &mut TownsBus) -> u8 {
        let id_field = BUFFER + 0x4000;
        bus.io_write_byte(0x00A1, 0);
        for (port, value) in (0x00A2..).zip([0xFF, 0xFF]) {
            bus.io_write_byte(port, value);
        }
        for (port, value) in (0x00A4..).zip(id_field.to_le_bytes()) {
            bus.io_write_byte(port, value);
        }
        bus.io_write_byte(0x00AA, DMA_MODE_READ);
        bus.io_write_byte(0x00AF, 0x0E);
        bus.poke_byte(id_field, 0xFF);
        run_command(bus, COMMAND_READ_ADDRESS);
        bus.io_write_byte(0x00AF, 0x0F);
        bus.peek_byte(id_field)
    }

    /// Runs function 04h and checks the head and the track register.
    fn assert_seek(bus: &mut TownsBus, drive: u16, cylinder: u8) {
        let registers = [0x0420 | drive, 1, u16::from(cylinder), 0];
        assert_eq!(result(bus, registers), (0, 1, u16::from(cylinder)));
        assert_eq!(bus.io_read_byte(0x0202), cylinder, "track register");
        assert_eq!(head_cylinder(bus), cylinder, "head");
    }

    /// Builds an FM Towns II MX with a 2HD disk in the drives 0 and 1.
    fn bus_with_two_disks() -> TownsBus {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        bus.insert_floppy_backed(1, FORMAT_2HD.disk(|_| {}), MediaBacking::Ram);
        bus
    }

    #[test]
    fn a_seek_reaches_its_cylinder_after_a_seek_of_a_program() {
        for target in [0, 5, 10] {
            let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
            assert_seek(&mut bus, 0, 0);
            seek(&mut bus, 10);
            assert_eq!(head_cylinder(&mut bus), 10);
            assert_seek(&mut bus, 0, target);
        }
    }

    #[test]
    fn a_seek_reaches_its_cylinder_after_a_call_on_another_drive() {
        let mut bus = bus_with_two_disks();
        assert_seek(&mut bus, 0, 5);
        assert_seek(&mut bus, 1, 9);
        assert_seek(&mut bus, 0, 5);
        assert_seek(&mut bus, 1, 2);
        seek(&mut bus, 7);
        assert_seek(&mut bus, 0, 6);
        assert_seek(&mut bus, 1, 2);
    }

    #[test]
    fn a_seek_reaches_its_cylinder_after_a_call_on_an_empty_drive() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        assert_seek(&mut bus, 0, 5);
        let expected = (0x80, 1, DETAIL_NOT_READY);
        assert_eq!(result(&mut bus, [0x0421, 1, 3, 0]), expected);
        assert_seek(&mut bus, 0, 5);
    }

    #[test]
    fn a_seek_reaches_its_cylinder_after_a_program_selected_another_drive() {
        let mut bus = bus_with_two_disks();
        assert_seek(&mut bus, 1, 4);
        assert_seek(&mut bus, 0, 5);
        bus.io_write_byte(0x020C, SELECT_HIGH_DENSITY);
        bus.io_write_byte(0x020C, SELECT_HIGH_DENSITY | 0x02);
        seek(&mut bus, 10);
        assert_seek(&mut bus, 0, 6);
        assert_seek(&mut bus, 1, 4);
    }

    #[test]
    fn a_seek_to_the_next_cylinder_runs_without_a_restore() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        assert_eq!(result(&mut bus, [0x0420, 1, 10, 0]), (0, 1, 10));
        let start = bus.current_cycle;
        assert_eq!(result(&mut bus, [0x0420, 1, 11, 0]), (0, 1, 11));
        assert!(milliseconds_since(&bus, start) < 2 * u64::from(SETTLE_MILLISECONDS));
    }

    #[test]
    fn a_seek_to_the_present_cylinder_takes_the_disk_change() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        assert_seek(&mut bus, 0, 5);
        bus.insert_floppy_backed(0, FORMAT_2HD.disk(|_| {}), MediaBacking::Ram);
        let arrival = bus.fdc.arrival_cycle().expect("the disk arrives");
        crate::bus::floppy::tests::advance_to(&mut bus, arrival);
        assert_eq!(bus.io_read_byte(0x0208) & DRIVE_STATUS_DISK_CHANGED, 1);
        assert_eq!(result(&mut bus, [0x0420, 1, 5, 0]), (0, 1, 5));
        assert_eq!(bus.io_read_byte(0x0208) & DRIVE_STATUS_DISK_CHANGED, 0);
    }

    #[test]
    fn a_head_that_a_program_stepped_is_positioned_again() {
        const COMMAND_STEP_IN: u8 = 0x40;
        const COMMAND_STEP_IN_WITH_UPDATE: u8 = 0x50;
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        for (function, command) in [
            (0x05, COMMAND_STEP_IN_WITH_UPDATE),
            (0x09, COMMAND_STEP_IN_WITH_UPDATE),
            (0x09, COMMAND_STEP_IN),
        ] {
            assert_seek(&mut bus, 0, 3);
            run_command(&mut bus, command);
            assert_eq!(head_cylinder(&mut bus), 4);
            let (status, _, _) = result(&mut bus, [function << 8 | 0x20, 1, 3, 1]);
            assert_eq!(status, 0);
            assert_eq!(head_cylinder(&mut bus), 3);
        }
        assert_eq!(buffer(&mut bus, 4), [3, 0, 1, 3]);
    }

    #[test]
    fn the_search_for_sector_1_ends_after_two_revolutions() {
        const REVOLUTION_MILLISECONDS: u64 = 167;
        for sectors in [1, 2, 8] {
            let format = DiskFormat {
                sectors,
                ..FORMAT_2HD
            };
            let mut bus = bus_with(format.disk(|sector| sector.record += 1));
            assert_eq!(result(&mut bus, [0x0520, 1, 2, 2]), (0, 0, 2));
            let start = bus.current_cycle;
            let expected = (0x80, 1, DETAIL_RECORD_NOT_FOUND);
            assert_eq!(result(&mut bus, [0x0920, 1, 2, 1]), expected);
            let time = milliseconds_since(&bus, start);
            assert!(time >= REVOLUTION_MILLISECONDS, "{sectors}: {time} ms");
            assert!(time <= 3 * REVOLUTION_MILLISECONDS, "{sectors}: {time} ms");
        }
    }

    #[test]
    fn a_buffer_crosses_the_64_kib_and_the_1_mib_boundary() {
        let mut bus = bus_with(FORMAT_2HD.disk(|_| {}));
        for (segment, offset) in [(0x1FF0_u16, 0x00FE_u16), (0xFFF0, 0x0100)] {
            let mut cpu = real_mode_cpu();
            cpu.load_segment_real_mode(SegmentRegister::DS, segment);
            cpu.set_di(offset);
            cpu.set_ax(0x0520);
            cpu.set_bx(2);
            cpu.set_cx(4);
            cpu.set_dx(6);
            run_disk_bios(&mut bus, &mut cpu);
            assert_eq!(cpu.ah(), 0);
            let start = (u32::from(segment) << 4) + u32::from(offset);
            assert_eq!(bus.peek_byte(start), fill(4, 0, 6));
            assert_eq!(bus.peek_byte(start + 2047), fill(4, 0, 7));
        }
    }

    #[test]
    fn a_disk_that_leaves_during_a_command_reports_not_ready() {
        const FIRST_SEARCH_MILLISECONDS: u64 = 2;
        let mut bus = bus_with(FORMAT_2HD.disk(|sector| {
            if sector.record == 8 {
                sector.record = 0x88;
            }
        }));
        assert_eq!(result(&mut bus, [0x0520, 1, 0, 1]), (0, 0, 0));
        let mut cpu = real_mode_cpu();
        cpu.set_ax(0x0520);
        cpu.set_bx(1);
        cpu.set_cx(0);
        cpu.set_dx(8);
        let start = bus.current_cycle;
        run_disk_bios_with(&mut bus, &mut cpu, |bus| {
            if milliseconds_since(bus, start) == FIRST_SEARCH_MILLISECONDS {
                bus.eject_floppy(0);
            }
        });
        assert_eq!((cpu.ah(), cpu.bx(), cpu.cx()), (0x80, 1, DETAIL_NOT_READY));
        assert_eq!(bus.io_read_byte(0x0200) & 0x01, 0, "the controller is idle");
    }
}
