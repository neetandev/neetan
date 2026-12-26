//! X68000 floppy drive control block.
//!
//! Models the two drive-control registers that sit next to the uPD72065 in
//! the X68000 FDC window: the drive option control register (guest address
//! 0xE94005, write: eject and LED control per drive mask, read: media
//! status of the last targeted drive) and the drive select register
//! (0xE94007: motor, data rate, and unit select). Media presence changes
//! latch a status-change flag the machine turns into an IOC FDD interrupt.
//!
//! The drives share one motor line. After the line turns off the spindle
//! motors run on for the time the machine gives.
//!
//! A [`FloppyPresence`] holds the media of the drives. Every presence change
//! latches the status-change flag. The guest samples the drive status on the
//! FDD interrupt and sees a swap only through the empty drive.

use crate::{
    floppy_drive::MediaDensity,
    floppy_presence::{FloppyPresence, PresenceEdges},
};

/// Number of drive positions in the control block.
const DRIVE_COUNT: usize = 4;

/// Mask of the drive positions in the control block (bit per drive).
const DRIVE_MASK: u8 = 0x0F;

/// Drive option control bit 7: blink the access LED (no-disk indicator).
const CONTROL_LED_BLINK: u8 = 0x80;

/// Drive option control bit 6: eject-prevent (locks the eject button).
const CONTROL_EJECT_PREVENT: u8 = 0x40;

/// Drive option control bit 5: eject the media.
const CONTROL_EJECT: u8 = 0x20;

/// Drive select bit 7: spindle motor on.
const SELECT_MOTOR_ON: u8 = 0x80;

/// Drive select bit 4: 2DD data rate (300 kbps) instead of 2HD (500 kbps).
const SELECT_DATA_RATE_2DD: u8 = 0x10;

/// Drive status read bit 7: media inserted.
const STATUS_INSERTED: u8 = 0x80;

/// Drive status read bit 6: media mis-inserted.
const STATUS_MIS_INSERTED: u8 = 0x40;

/// Effects of a drive option control register write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FddControlEffects {
    /// Drives whose media must be ejected by the machine.
    pub eject_request_mask: u8,
    /// The write clears the latched IOC FDD interrupt.
    pub clear_fdd_interrupt: bool,
}

/// Effects of a drive select register write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FddSelectEffects {
    /// The write clears the latched IOC FDD interrupt.
    pub clear_fdd_interrupt: bool,
}

save_state::runtime_state! {
/// Per-drive state of the X68000 drive control block.
#[derive(Debug, Clone, Copy, Default)]
struct FddDrive {
    /// Access LED blink mode (no-disk indicator).
    led_blink: bool,
    /// Eject button locked.
    eject_prevented: bool,
}}

save_state::runtime_state! {
/// X68000 floppy drive control block.
#[derive(Debug, Clone, Default)]
pub struct FddX68k {
    drives: [FddDrive; DRIVE_COUNT],
    /// Media present in the drives or on its way into them.
    presence: FloppyPresence,
    /// Drive mask of the last option-control write (status read target).
    control_target_mask: u8,
    /// Spindle motor line shared by the drives.
    motor_on: bool,
    /// Machine cycle at which the running motors stop after the motor line
    /// turned off.
    motor_stop_cycle: Option<u64>,
    /// Data rate selection: true selects the 300 kbps 2DD rate.
    data_rate_2dd: bool,
    /// Unit selected by the drive select register.
    selected_unit: usize,
    /// A media insert or eject happened since the last acknowledge.
    status_changed: bool,
}}

impl FddX68k {
    /// Captures drive control, motor, and media-change latches.
    pub fn capture_state(&self) -> Self {
        self.clone()
    }

    /// Validates drive control state against retained mounted media.
    pub fn validate_state(
        &self,
        mounted: [bool; DRIVE_COUNT],
    ) -> Result<(), save_state::StateValidationError> {
        if self.selected_unit >= DRIVE_COUNT
            || self.control_target_mask & !DRIVE_MASK != 0
            || self.motor_on && self.motor_stop_cycle.is_some()
        {
            return Err(save_state::StateValidationError::new(
                "X68000 floppy drive state is invalid",
            ));
        }
        let mounted_mask = mounted
            .iter()
            .enumerate()
            .filter(|(_, present)| **present)
            .fold(0u8, |mask, (drive, _)| mask | (1 << drive));
        self.presence.validate(mounted_mask)
    }

    /// Restores drive control, motor, and media-change latches.
    pub fn restore_state(&mut self, state: Self) {
        *self = state;
    }
}

impl FddX68k {
    /// Creates a drive control block with no media and the motor off.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the control block at machine cycle `now`. Inserted and arriving
    /// media stay. The reset turns the motor line off, and running motors run
    /// on for `run_on_cycles`.
    pub fn reset(&mut self, now: u64, run_on_cycles: u64) {
        self.set_motor_line(false, now, run_on_cycles);
        *self = Self {
            presence: std::mem::take(&mut self.presence),
            motor_stop_cycle: self.motor_stop_cycle,
            ..Self::default()
        };
    }

    /// Sets the motor line at machine cycle `now`. The motors start with the
    /// line and stop `run_on_cycles` after it turns off.
    fn set_motor_line(&mut self, motor_on: bool, now: u64, run_on_cycles: u64) {
        if motor_on {
            self.motor_stop_cycle = None;
        } else if self.motor_on {
            self.motor_stop_cycle = Some(now.saturating_add(run_on_cycles));
        }
        self.motor_on = motor_on;
    }

    /// Stops the motors once machine cycle `now` reached the end of their run
    /// on.
    pub fn complete_motor_run_on(&mut self, now: u64) {
        if self.motor_stop_cycle.is_some_and(|cycle| now >= cycle) {
            self.motor_stop_cycle = None;
        }
    }

    /// Returns the machine cycle at which the motors stop after the motor line
    /// turned off.
    pub fn motor_stop_cycle(&self) -> Option<u64> {
        self.motor_stop_cycle
    }

    /// Returns whether the spindle motors have power.
    pub fn motors_powered(&self) -> bool {
        self.motor_on || self.motor_stop_cycle.is_some()
    }

    /// Writes the drive option control register (guest 0xE94005).
    pub fn write_control(&mut self, value: u8) -> FddControlEffects {
        let mask = value & 0x0F;
        self.control_target_mask = mask;
        let mut eject_request_mask = 0u8;
        for (index, drive) in self.drives.iter_mut().enumerate() {
            if mask & (1 << index) == 0 {
                continue;
            }
            drive.led_blink = value & CONTROL_LED_BLINK != 0;
            drive.eject_prevented = value & CONTROL_EJECT_PREVENT != 0;
            // The eject fires only when this write asserts EJT with PRV clear.
            let eject = value & (CONTROL_EJECT | CONTROL_EJECT_PREVENT) == CONTROL_EJECT;
            if eject && self.presence.present(index) {
                eject_request_mask |= 1 << index;
            }
        }
        FddControlEffects {
            eject_request_mask,
            clear_fdd_interrupt: true,
        }
    }

    /// Reads the drive status register (guest 0xE94005).
    pub fn read_status(&self) -> u8 {
        let target = (0..DRIVE_COUNT).find(|&index| self.control_target_mask & (1 << index) != 0);
        let Some(index) = target else {
            return 0;
        };
        let mut status = 0;
        if self.presence.present(index) {
            status |= STATUS_INSERTED;
        }
        status & !STATUS_MIS_INSERTED
    }

    /// Writes the drive select register (guest 0xE94007) at machine cycle
    /// `now`. The motors run on for `run_on_cycles` after the motor bit clears.
    pub fn write_select(&mut self, value: u8, now: u64, run_on_cycles: u64) -> FddSelectEffects {
        self.set_motor_line(value & SELECT_MOTOR_ON != 0, now, run_on_cycles);
        self.data_rate_2dd = value & SELECT_DATA_RATE_2DD != 0;
        self.selected_unit = usize::from(value & 0x03);
        FddSelectEffects {
            clear_fdd_interrupt: true,
        }
    }

    /// Inserts media into `drive` at machine cycle `now`. Media that replaces
    /// other media first leaves the drive. Media inserted while the machine
    /// runs stays on its way for `delay_cycles`, and the drive reports no
    /// media until [`Self::complete_arrivals`].
    pub fn insert(&mut self, drive: usize, now: u64, delay_cycles: u64) {
        if drive >= DRIVE_COUNT {
            return;
        }
        let edges = self.presence.insert(drive, now, delay_cycles);
        self.latch_edges(edges);
    }

    /// Removes the media of `drive`, inserted or on its way.
    pub fn eject(&mut self, drive: usize) {
        if drive >= DRIVE_COUNT {
            return;
        }
        let edges = self.presence.eject(drive);
        self.latch_edges(edges);
    }

    /// Completes the insert of every disk on its way once machine cycle `now`
    /// reached the arrival cycle.
    pub fn complete_arrivals(&mut self, now: u64) {
        let edges = self.presence.complete_arrivals(now);
        self.latch_edges(edges);
    }

    /// Latches the status-change flag for any presence change.
    fn latch_edges(&mut self, edges: PresenceEdges) {
        if !edges.is_empty() {
            self.status_changed = true;
        }
    }

    /// Returns the machine cycle at which the media on its way arrives.
    pub fn arrival_cycle(&self) -> Option<u64> {
        self.presence.arrival_cycle()
    }

    /// Returns whether media is inserted in `drive`.
    pub fn inserted(&self, drive: usize) -> bool {
        drive < DRIVE_COUNT && self.presence.present(drive)
    }

    /// Returns whether media is on its way into `drive`.
    pub fn arriving(&self, drive: usize) -> bool {
        drive < DRIVE_COUNT && self.presence.arriving(drive)
    }

    /// Returns whether the eject button of `drive` is locked.
    pub fn eject_prevented(&self, drive: usize) -> bool {
        drive < DRIVE_COUNT && self.drives[drive].eject_prevented
    }

    /// Returns whether the access LED of `drive` blinks.
    pub fn led_blink(&self, drive: usize) -> bool {
        drive < DRIVE_COUNT && self.drives[drive].led_blink
    }

    /// Returns whether the motor line is on.
    pub fn motor_on(&self) -> bool {
        self.motor_on
    }

    /// Returns the unit selected by the drive select register.
    pub fn selected_drive(&self) -> usize {
        self.selected_unit
    }

    /// Returns the density of the media that the selected data rate reads.
    #[must_use]
    pub fn media_density(&self) -> MediaDensity {
        if self.data_rate_2dd {
            MediaDensity::Double
        } else {
            MediaDensity::High
        }
    }

    /// Consumes the latched media status-change flag (IOC FDD edge).
    pub fn take_status_changed(&mut self) -> bool {
        std::mem::replace(&mut self.status_changed, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Machine cycle of the inserts while the machine runs.
    const RUNTIME_CYCLE: u64 = 1_000;

    /// Insert delay of the tests in machine cycles.
    const DELAY_CYCLES: u64 = 500;

    /// Run on of the motors of the tests in machine cycles.
    const RUN_ON_CYCLES: u64 = 3_000;

    #[test]
    fn control_write_updates_led_and_prevent_state_per_mask() {
        let mut fdd = FddX68k::new();
        let effects = fdd.write_control(0x03);
        assert!(effects.clear_fdd_interrupt);
        assert_eq!(effects.eject_request_mask, 0);
        let effects = fdd.write_control(0xC3);
        assert!(effects.clear_fdd_interrupt);
        assert!(fdd.led_blink(0));
        assert!(fdd.led_blink(1));
        assert!(!fdd.led_blink(2));
        assert!(fdd.eject_prevented(0));

        let effects = fdd.write_control(0x01);
        assert!(effects.clear_fdd_interrupt);
        fdd.write_control(0x00);
        assert!(!fdd.led_blink(0), "cleared for masked drive");
        assert!(fdd.led_blink(1), "unmasked drive keeps its state");
        assert!(!fdd.eject_prevented(0));
    }

    #[test]
    fn eject_requests_only_inserted_unlocked_drives() {
        let mut fdd = FddX68k::new();
        fdd.insert(0, 0, DELAY_CYCLES);
        fdd.insert(1, 0, DELAY_CYCLES);
        fdd.take_status_changed();

        // Drive 2 is empty, so only drives 0 and 1 report eject requests.
        fdd.write_control(0x07);
        let effects = fdd.write_control(CONTROL_EJECT | 0x07);
        assert_eq!(effects.eject_request_mask, 0x03);

        let mut fdd = FddX68k::new();
        fdd.insert(0, 0, DELAY_CYCLES);
        fdd.write_control(0x01);
        let effects = fdd.write_control(CONTROL_EJECT | CONTROL_EJECT_PREVENT | 0x01);
        assert_eq!(
            effects.eject_request_mask, 0,
            "eject-prevent in the same write blocks the eject request"
        );
        fdd.write_control(0x01);
        let effects = fdd.write_control(CONTROL_EJECT | 0x01);
        assert_eq!(
            effects.eject_request_mask, 0x01,
            "a later write without eject-prevent ejects"
        );
    }

    #[test]
    fn eject_targets_the_drive_selected_by_the_same_write() {
        let mut fdd = FddX68k::new();
        fdd.insert(0, 0, DELAY_CYCLES);
        fdd.take_status_changed();

        let triggered = fdd.write_control(CONTROL_EJECT | 0x01);
        assert_eq!(triggered.eject_request_mask, 0x01);
        let no_target = fdd.write_control(CONTROL_EJECT);
        assert_eq!(no_target.eject_request_mask, 0);
    }

    #[test]
    fn status_read_reports_the_control_target() {
        let mut fdd = FddX68k::new();
        fdd.insert(1, 0, DELAY_CYCLES);

        fdd.write_control(0x01);
        assert_eq!(fdd.read_status(), 0x00);
        fdd.write_control(0x02);
        assert_eq!(fdd.read_status(), STATUS_INSERTED);

        fdd.write_control(0x00);
        assert_eq!(fdd.read_status(), 0x00, "no target selected");
    }

    #[test]
    fn select_write_sets_motor_rate_and_unit() {
        let mut fdd = FddX68k::new();
        let select = SELECT_MOTOR_ON | SELECT_DATA_RATE_2DD | 0x02;
        let effects = fdd.write_select(select, RUNTIME_CYCLE, RUN_ON_CYCLES);
        assert!(effects.clear_fdd_interrupt);
        assert!(fdd.motor_on());
        assert_eq!(fdd.media_density(), MediaDensity::Double);
        assert_eq!(fdd.selected_drive(), 2);

        fdd.write_select(SELECT_MOTOR_ON | 0x01, RUNTIME_CYCLE, RUN_ON_CYCLES);
        assert!(fdd.motor_on());
        assert_eq!(fdd.media_density(), MediaDensity::High);
        assert_eq!(fdd.selected_drive(), 1);

        fdd.write_select(0x00, RUNTIME_CYCLE, RUN_ON_CYCLES);
        assert!(!fdd.motor_on());
    }

    #[test]
    fn motors_run_on_after_the_motor_line_turns_off() {
        let mut fdd = FddX68k::new();
        fdd.write_select(0x00, RUNTIME_CYCLE, RUN_ON_CYCLES);
        assert!(!fdd.motors_powered(), "stopped motors stay stopped");

        fdd.write_select(SELECT_MOTOR_ON, RUNTIME_CYCLE, RUN_ON_CYCLES);
        fdd.write_select(0x00, RUNTIME_CYCLE, RUN_ON_CYCLES);
        fdd.write_select(0x01, RUNTIME_CYCLE + 1, RUN_ON_CYCLES);
        let stop = RUNTIME_CYCLE + RUN_ON_CYCLES;
        assert_eq!(fdd.motor_stop_cycle(), Some(stop), "one run on per stop");
        fdd.complete_motor_run_on(stop - 1);
        assert!(fdd.motors_powered());
        fdd.complete_motor_run_on(stop);
        assert!(!fdd.motors_powered());

        fdd.write_select(SELECT_MOTOR_ON, stop, RUN_ON_CYCLES);
        fdd.reset(stop, RUN_ON_CYCLES);
        assert_eq!(fdd.motor_stop_cycle(), Some(stop + RUN_ON_CYCLES));
        fdd.write_select(SELECT_MOTOR_ON, stop + 1, RUN_ON_CYCLES);
        assert_eq!(
            fdd.motor_stop_cycle(),
            None,
            "a new start keeps the motors on"
        );
    }

    #[test]
    fn validate_state_rejects_a_run_on_with_the_motor_line_on() {
        let mut fdd = FddX68k::new();
        fdd.write_select(SELECT_MOTOR_ON, RUNTIME_CYCLE, RUN_ON_CYCLES);
        assert!(fdd.validate_state([false; 4]).is_ok());
        fdd.motor_stop_cycle = Some(RUNTIME_CYCLE);
        assert!(fdd.validate_state([false; 4]).is_err());
    }

    #[test]
    fn insert_and_eject_latch_the_status_change() {
        let mut fdd = FddX68k::new();
        assert!(!fdd.take_status_changed());

        fdd.insert(0, 0, DELAY_CYCLES);
        assert!(fdd.inserted(0));
        assert!(fdd.take_status_changed());
        assert!(!fdd.take_status_changed(), "flag is consumed");

        fdd.eject(0);
        assert!(!fdd.inserted(0));
        assert!(fdd.take_status_changed());

        fdd.eject(0);
        assert!(!fdd.take_status_changed(), "an empty drive latches nothing");
    }

    #[test]
    fn delayed_swap_reports_the_empty_drive_until_the_arrival() {
        let mut fdd = FddX68k::new();
        fdd.insert(0, 0, DELAY_CYCLES);
        fdd.write_control(0x01);
        fdd.take_status_changed();

        fdd.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        assert!(fdd.take_status_changed(), "the old media leaves the drive");
        assert!(!fdd.inserted(0));
        assert!(fdd.arriving(0));
        assert_eq!(fdd.read_status(), 0x00);

        fdd.complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES);
        assert!(fdd.take_status_changed(), "the new media arrives");
        assert!(fdd.inserted(0));
        assert!(!fdd.arriving(0));
        assert_eq!(fdd.read_status(), STATUS_INSERTED);
    }

    #[test]
    fn eject_cancels_an_arrival() {
        let mut fdd = FddX68k::new();
        fdd.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        assert!(!fdd.take_status_changed(), "an empty drive stays empty");

        fdd.eject(0);
        assert!(!fdd.arriving(0));
        assert!(!fdd.take_status_changed());
        fdd.complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES);
        assert!(!fdd.inserted(0));
        assert!(!fdd.take_status_changed());
    }

    #[test]
    fn validate_state_accepts_arriving_media_as_mounted() {
        let mut fdd = FddX68k::new();
        fdd.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        assert!(fdd.validate_state([true, false, false, false]).is_ok());
        assert!(fdd.validate_state([false, false, false, false]).is_err());
    }

    #[test]
    fn reset_keeps_media_but_clears_control_state() {
        let mut fdd = FddX68k::new();
        fdd.insert(0, 0, DELAY_CYCLES);
        fdd.write_select(
            SELECT_MOTOR_ON | SELECT_DATA_RATE_2DD | 0x03,
            RUNTIME_CYCLE,
            RUN_ON_CYCLES,
        );
        fdd.write_control(CONTROL_LED_BLINK | 0x01);

        fdd.insert(1, RUNTIME_CYCLE, DELAY_CYCLES);

        fdd.reset(RUNTIME_CYCLE, RUN_ON_CYCLES);
        assert!(fdd.inserted(0));
        assert!(fdd.arriving(1), "media on its way keeps arriving");
        assert!(!fdd.motor_on());
        assert!(!fdd.led_blink(0));
        assert_eq!(fdd.media_density(), MediaDensity::High);
        assert_eq!(fdd.selected_drive(), 0);
    }
}
