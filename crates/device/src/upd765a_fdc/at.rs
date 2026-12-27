//! PC/AT floppy controller: one uPD765A behind the AT registers, with two
//! 3.5-inch 3-mode drives.
//!
//! The Digital Output Register (DOR) selects the drive for every unit select of
//! the uPD765A. The unit bits of a command only name the status and the present
//! cylinder number of the uPD765A. The DOR selects a drive only while its motor
//! bit is set. Without a selected drive a seek sends no step pulse, and Track 0
//! reads inactive. The selects 2 and 3 have no drive. A pull-up holds RDY active
//! on every unit select.
//!
//! DOR bit 2 holds the uPD765A in reset while it is clear. The release starts
//! the ready polling, which reports a status for each unit select. The four
//! statuses share one interrupt. Bit 7 of the Data Rate Select Register gives the
//! same reset and clears itself.
//!
//! DOR bit 3 gates the INT and DRQ outputs and the DACK and TC inputs of the
//! uPD765A. A closed gate leaves the uPD765A running: INT keeps its level behind
//! the gate, and a command in DMA mode ends with Overrun.
//!
//! The data rate selects the controller clock. The drives read high density
//! disks at 500 kbit/s and double density disks at 250 kbit/s. At 300 kbit/s and
//! at 1 Mbit/s they read no disk.
//!
//! The drives take their spindle speed from the format of the disk: 360 rpm for
//! the 1.2 MB and the 1.23 MB format and 300 rpm for every other format. A disk
//! with 40 cylinders has the track pitch of the drives.
//!
//! Time is drive time in nanoseconds. The machine schedules one event at
//! [`AtFloppyController::next_due`]. The due steps run before every change of a
//! register, a disk or a motor.

mod disks;
mod execution;

use common::DriveAccessFlag;

pub use self::{disks::at_disk_revolution_nanoseconds, execution::AtFloppyRequest};
use super::{
    CTRL_RESET, FdcAction, FdcCommand, FdcPhase, ST0_SEEK_END, SeekTarget, Upd765aFdc,
    Upd765aFdcState,
    sequencer::{DRIVE_COUNT, FdcSequencer, FdcSequencerState, SequencerTiming, StepWidth},
};
use crate::{
    floppy::MountedFloppy,
    floppy_drive::{DriveModel, FD235HG_DISK_PITCH, FloppyDrive, FloppyDriveState},
    floppy_presence::FloppyPresence,
};

/// AT DOR bits 0-1 select the drive.
const DOR_DRIVE_SELECT_MASK: u8 = 0x03;
/// AT DOR bit 2 releases controller reset when set.
const DOR_NOT_RESET: u8 = 0x04;
/// AT DOR bit 3 gates INT and DRQ onto the bus.
const DOR_IRQ_DMA_ENABLE: u8 = 0x08;
/// AT DOR bit 4 enables the drive 0 motor.
const DOR_MOTOR_0: u8 = 0x10;
/// AT DSR bit 7 triggers a self-clearing soft reset.
const DSR_SOFT_RESET: u8 = 0x80;
/// AT CCR and DSR bits 0-1 select the data rate.
const RATE_SELECT_MASK: u8 = 0x03;
/// Number of drives on the AT controller.
const AT_DRIVE_COUNT: usize = 2;
/// Unit selects of the uPD765A with a drive: the DOR selects a drive for all of
/// them.
const AT_UNITS_EQUIPPED_MASK: u8 = 0x0F;
/// Model of the drives.
const AT_DRIVE_MODEL: DriveModel = FD235HG_DISK_PITCH;

/// FDC data rate selected through the AT CCR or DSR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdcDataRate {
    /// 500 kbit/s for high density disks.
    Rate500Kbps,
    /// 300 kbit/s for double density disks at 360 rpm.
    Rate300Kbps,
    /// 250 kbit/s for double density disks.
    Rate250Kbps,
    /// 1 Mbit/s for 2.88 MB disks.
    Rate1Mbps,
}

impl FdcDataRate {
    /// Returns the data rate of the rate select bits.
    fn from_select_bits(value: u8) -> Self {
        match value & RATE_SELECT_MASK {
            0 => FdcDataRate::Rate500Kbps,
            1 => FdcDataRate::Rate300Kbps,
            2 => FdcDataRate::Rate250Kbps,
            _ => FdcDataRate::Rate1Mbps,
        }
    }

    /// Returns the rate select bits of the data rate.
    fn select_bits(self) -> u8 {
        match self {
            FdcDataRate::Rate500Kbps => 0,
            FdcDataRate::Rate300Kbps => 1,
            FdcDataRate::Rate250Kbps => 2,
            FdcDataRate::Rate1Mbps => 3,
        }
    }

    /// Returns the MFM bits per second.
    pub const fn bits_per_second(self) -> u32 {
        match self {
            FdcDataRate::Rate500Kbps => 500_000,
            FdcDataRate::Rate300Kbps => 300_000,
            FdcDataRate::Rate250Kbps => 250_000,
            FdcDataRate::Rate1Mbps => 1_000_000,
        }
    }
}

save_state::runtime_state! {
/// Authoritative PC/AT floppy controller state.
#[derive(Clone)]
pub struct AtFloppyControllerState {
    electronics: Upd765aFdcState,
    /// State of the execution phase sequencer.
    pub sequencer: FdcSequencerState,
    /// States of the drives on the four drive selects.
    pub floppy_drives: [FloppyDriveState; DRIVE_COUNT],
    dor: u8,
    rate: u8,
    disk_change: [bool; AT_DRIVE_COUNT],
    reset_held: bool,
    presence: FloppyPresence,
    media: save_state::MediaManifest,
}}

/// PC/AT floppy controller with one uPD765A, the AT registers and the drives.
pub struct AtFloppyController {
    /// uPD765A behind the AT registers.
    chip: Upd765aFdc,
    /// Execution phase sequencer of the uPD765A.
    sequencer: FdcSequencer,
    /// Drives on the four drive selects. The selects 2 and 3 have no drive, and
    /// their entries keep a stopped motor.
    floppy_drives: [FloppyDrive; DRIVE_COUNT],
    /// Mounted floppy disks.
    disks: [Option<MountedFloppy>; AT_DRIVE_COUNT],
    /// Digital Output Register.
    dor: u8,
    /// Data rate selected through the CCR or DSR.
    rate: FdcDataRate,
    /// Disk-change latches of the drives.
    disk_change: [bool; AT_DRIVE_COUNT],
    /// Presence of the disks in the drives.
    presence: FloppyPresence,
    /// Sticky flag of a sector data transfer on any drive.
    access: DriveAccessFlag,
}

impl Default for AtFloppyController {
    fn default() -> Self {
        Self::new()
    }
}

impl AtFloppyController {
    /// Creates a new floppy controller that the DOR holds in reset, with the
    /// motors off and the heads on cylinder 0.
    pub fn new() -> Self {
        let mut chip = Upd765aFdc::with_ready_pulled_up();
        chip.state.drive_equipped = AT_UNITS_EQUIPPED_MASK;
        chip.reset_held = true;
        let mut sequencer = FdcSequencer::new(SequencerTiming::upd765a(&AT_DRIVE_MODEL));
        let mut floppy_drives = std::array::from_fn(|_| FloppyDrive::stopped(AT_DRIVE_MODEL));
        sequencer.assert_reset(0, &mut chip, &mut floppy_drives);
        Self {
            chip,
            sequencer,
            floppy_drives,
            disks: [None, None],
            dor: 0,
            rate: FdcDataRate::Rate250Kbps,
            disk_change: [false; AT_DRIVE_COUNT],
            presence: FloppyPresence::new(),
            access: DriveAccessFlag::new(),
        }
    }

    /// Captures controller electronics, drives, AT glue, and mounted media
    /// bindings.
    pub fn capture_mounted_state(
        &self,
    ) -> Result<AtFloppyControllerState, save_state::StateValidationError> {
        Ok(AtFloppyControllerState {
            electronics: self.chip.state.clone(),
            sequencer: self.sequencer.capture_state(),
            floppy_drives: self
                .floppy_drives
                .each_ref()
                .map(FloppyDrive::capture_state),
            dor: self.dor,
            rate: self.rate.select_bits(),
            disk_change: self.disk_change,
            reset_held: self.chip.reset_held,
            presence: self.presence.clone(),
            media: self.mounted_media_manifest()?,
        })
    }

    /// Restores controller electronics, drives and AT glue while retaining media
    /// contents. The presence state must match the mounted media.
    pub fn restore_mounted_state(
        &mut self,
        state: AtFloppyControllerState,
    ) -> Result<(), save_state::StateValidationError> {
        state.electronics.validate_runtime_state()?;
        FdcSequencer::validate_state(&state.sequencer, &self.chip)?;
        for (floppy_drive, drive_state) in self.floppy_drives.iter().zip(&state.floppy_drives) {
            floppy_drive.validate_state(drive_state)?;
        }
        state
            .media
            .verify_current(&self.mounted_media_manifest()?)?;
        let mounted_mask = self
            .disks
            .iter()
            .enumerate()
            .filter(|(_, mounted)| mounted.is_some())
            .fold(0u8, |mask, (drive, _)| mask | (1u8 << drive));
        state.presence.validate(mounted_mask)?;
        if state.rate > RATE_SELECT_MASK {
            return Err(save_state::StateValidationError::new(
                "floppy data rate is invalid",
            ));
        }
        self.chip.state = state.electronics;
        self.sequencer.restore_state(state.sequencer);
        for (floppy_drive, drive_state) in self.floppy_drives.iter_mut().zip(state.floppy_drives) {
            floppy_drive.restore_state(drive_state);
        }
        self.dor = state.dor;
        self.rate = FdcDataRate::from_select_bits(state.rate);
        self.disk_change = state.disk_change;
        self.chip.reset_held = state.reset_held;
        self.presence = state.presence;
        Ok(())
    }

    /// Returns a reference to the uPD765A.
    pub fn chip(&self) -> &Upd765aFdc {
        &self.chip
    }

    /// Returns the drives on the four drive selects.
    pub fn floppy_drives(&self) -> &[FloppyDrive; DRIVE_COUNT] {
        &self.floppy_drives
    }

    /// Writes the data register at `now`. The Track 0 and the write protect
    /// signal of the selected drive reach the uPD765A first. Returns whether the
    /// byte started a READ DATA command.
    pub fn write_data(&mut self, value: u8, now: u64) -> bool {
        self.update_drive_signals(now);
        let phase_before = self.chip.state.phase;
        let action = self.chip.write_data(value);
        let data_rate = self.controller_data_rate();
        self.sequencer
            .note_data_write(now, phase_before, &self.chip, data_rate);
        let starts_read = match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => false,
            FdcAction::StartSeek { drive, target } => {
                self.start_seek(now, drive, target);
                false
            }
            FdcAction::StartReadData
            | FdcAction::StartWriteData
            | FdcAction::StartReadId
            | FdcAction::StartFormatTrack
            | FdcAction::StartScan => {
                self.sequencer.start(now, data_rate);
                self.chip.state.active_command == FdcCommand::ReadData
            }
        };
        self.release_drive_statuses();
        starts_read
    }

    /// Reads the data register.
    pub fn read_data(&mut self) -> u8 {
        let value = self.chip.read_data();
        self.release_drive_statuses();
        value
    }

    /// Reads the AT Digital Output Register.
    pub fn read_dor(&self) -> u8 {
        self.dor
    }

    /// Writes the AT Digital Output Register at `now`.
    pub fn write_dor(&mut self, value: u8, now: u64) {
        let previous = std::mem::replace(&mut self.dor, value);
        if previous & DOR_NOT_RESET != 0 && value & DOR_NOT_RESET == 0 {
            self.reset_chip();
            self.sequencer
                .assert_reset(now, &mut self.chip, &mut self.floppy_drives);
            self.chip.reset_held = true;
        }
        if previous & DOR_NOT_RESET == 0 && value & DOR_NOT_RESET != 0 {
            self.chip.reset_held = false;
            let data_rate = self.controller_data_rate();
            self.sequencer.release_reset(now, data_rate);
        }
        self.update_motors(now);
        self.follow_drives(now);
    }

    /// Reads the AT main status register at `now`. It reads 0 during a reset.
    pub fn read_main_status(&self, now: u64) -> u8 {
        if self.chip.reset_held {
            0
        } else {
            self.sequencer.filter_status(now, self.chip.read_status())
        }
    }

    /// Reads the AT Digital Input Register. Bit 7 (DSKCHG) reports the
    /// disk-change latch or a drive without a present disk while the motor
    /// of the selected drive runs.
    pub fn read_dir(&self) -> u8 {
        let drive = self.selected_drive();
        if self.disk_changed(drive) && self.motor_on(drive) {
            0xFF
        } else {
            0x7F
        }
    }

    /// Writes the AT Configuration Control Register at `now`.
    pub fn write_ccr(&mut self, value: u8, now: u64) {
        self.rate = FdcDataRate::from_select_bits(value);
        self.follow_drives(now);
    }

    /// Writes the AT Data Rate Select Register at `now`. Bit 7 resets the
    /// uPD765A unless the DOR holds it in reset.
    pub fn write_dsr(&mut self, value: u8, now: u64) {
        self.rate = FdcDataRate::from_select_bits(value);
        if value & DSR_SOFT_RESET != 0 && !self.chip.reset_held {
            self.reset_chip();
            let data_rate = self.controller_data_rate();
            self.sequencer
                .software_reset(now, &mut self.chip, &mut self.floppy_drives, data_rate);
        }
        self.follow_drives(now);
    }

    /// Returns the AT data rate.
    pub fn data_rate(&self) -> FdcDataRate {
        self.rate
    }

    /// Ends the ready polling after a reset at once, as if the host had taken
    /// each of its statuses.
    pub fn finish_reset_polling(&mut self) {
        self.sequencer.finish_reset_polling(&mut self.chip);
    }

    /// Returns whether the DOR passes INT, DRQ, DACK and TC.
    fn gate_open(&self) -> bool {
        self.dor & DOR_NOT_RESET != 0 && self.dor & DOR_IRQ_DMA_ENABLE != 0
    }

    /// Returns the level of the interrupt request on the bus: the INT output of
    /// the uPD765A behind the DOR gate. The first result byte ends the interrupt
    /// of the result phase. The result phase of SENSE INTERRUPT STATUS has none.
    pub fn interrupt_requested(&self) -> bool {
        let interrupt = match self.chip.state.phase {
            FdcPhase::Idle => self.drive_status_interrupt(),
            FdcPhase::Command => false,
            FdcPhase::Execution => self.chip.pio_byte_ready(),
            FdcPhase::Result => {
                self.chip.state.interrupt_pending
                    && !self.chip.state.sense_interrupt_result
                    && self.chip.state.result_index == 0
            }
        };
        interrupt && self.gate_open()
    }

    /// Returns whether a drive status holds INT active on an idle uPD765A. Each
    /// Seek End raises INT. The four statuses of a reset polling share one
    /// interrupt. It ends when the host takes the first of them, the status of
    /// unit select 0.
    fn drive_status_interrupt(&self) -> bool {
        let state = &self.chip.state;
        state.drive_st0[0] != 0
            || state
                .drive_st0
                .iter()
                .chain(&state.drive_st0_waiting)
                .any(|&status| status & ST0_SEEK_END != 0)
    }

    /// Returns whether an AT drive motor is enabled.
    pub fn motor_on(&self, drive: usize) -> bool {
        self.dor & (DOR_MOTOR_0 << drive) != 0
    }

    /// Returns the AT drive selected in the DOR.
    pub fn selected_drive(&self) -> usize {
        usize::from(self.dor & DOR_DRIVE_SELECT_MASK)
    }

    /// Starts SEEK or RECALIBRATE for a unit select.
    fn start_seek(&mut self, now: u64, unit: usize, target: SeekTarget) {
        let data_rate = self.controller_data_rate();
        self.sequencer.start_seek(
            now,
            &mut self.chip,
            unit,
            target,
            data_rate,
            StepWidth::OneCylinder,
        );
    }

    /// Resets the registers of the uPD765A.
    fn reset_chip(&mut self) {
        self.chip.write_control(CTRL_RESET);
        self.chip.write_control(0);
    }

    /// Passes the Seek End statuses that waited for the end of a command to an
    /// idle uPD765A.
    fn release_drive_statuses(&mut self) {
        if self.chip.state.phase == FdcPhase::Idle && self.chip.has_waiting_drive_status() {
            self.chip.release_waiting_drive_statuses();
        }
    }
}
