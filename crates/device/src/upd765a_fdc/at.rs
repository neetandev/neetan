use std::path::PathBuf;

use common::{DriveAccessFlag, warn};

use super::{
    CTRL_RESET, FdcAction, ST0_READY_LINE_CHANGED, Upd765aFdc, Upd765aFdcState,
    sector_outcome::find_sector_slot,
};
use crate::{
    floppy::{
        FloppyImage, MountedFloppy,
        d88::{D88MediaType, D88Sector},
    },
    floppy_presence::{FloppyPresence, PresenceEdges},
};

/// AT DOR bits 0-1 select the drive.
const DOR_DRIVE_SELECT_MASK: u8 = 0x03;
/// AT DOR bit 2 releases controller reset when set.
const DOR_NOT_RESET: u8 = 0x04;
/// AT DOR bit 3 gates IRQ and DRQ onto the bus.
const DOR_IRQ_DMA_ENABLE: u8 = 0x08;
/// AT DOR bit 4 enables the drive 0 motor.
const DOR_MOTOR_0: u8 = 0x10;
/// AT DSR bit 7 triggers a self-clearing soft reset.
const DSR_SOFT_RESET: u8 = 0x80;
/// AT CCR and DSR bits 0-1 select the data rate.
const RATE_SELECT_MASK: u8 = 0x03;
/// Number of drive slots on the AT controller.
const AT_DRIVE_COUNT: usize = 2;
/// Bitmask of the two equipped, permanently ready AT drives.
const AT_DRIVES_READY_MASK: u8 = 0x03;

/// FDC data rate selected through the AT CCR or DSR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdcDataRate {
    /// 500 kbps for 2HD media.
    Rate500Kbps,
    /// 300 kbps for 360 KB media in a 1.2 MB drive.
    Rate300Kbps,
    /// 250 kbps for 2DD and 2D media.
    Rate250Kbps,
    /// 1 Mbps for unsupported 2.88 MB ED media.
    Rate1Mbps,
}

impl FdcDataRate {
    fn from_select_bits(value: u8) -> Self {
        match value & RATE_SELECT_MASK {
            0 => FdcDataRate::Rate500Kbps,
            1 => FdcDataRate::Rate300Kbps,
            2 => FdcDataRate::Rate250Kbps,
            _ => FdcDataRate::Rate1Mbps,
        }
    }
}

/// Bus-visible effects of an AT Digital Output Register write.
#[derive(Debug, Clone, Copy, Default)]
pub struct DorEffect {
    /// Reset was asserted and the controller is held in reset.
    pub reset_started: bool,
    /// Reset was released and reset polling should be scheduled.
    pub reset_released: bool,
    /// The IRQ and DRQ gate was dropped.
    pub irq_gate_dropped: bool,
    /// The IRQ and DRQ gate was raised.
    pub irq_gate_raised: bool,
}

save_state::runtime_state! {
/// Authoritative PC/AT floppy controller state.
#[derive(Clone)]
pub struct AtFloppyControllerState {
    electronics: Upd765aFdcState,
    dor: u8,
    rate: u8,
    disk_change: [bool; AT_DRIVE_COUNT],
    reset_held: bool,
    standby: bool,
    presence: FloppyPresence,
    media: save_state::MediaManifest,
}}

/// PC/AT floppy controller with one uPD765A, the AT registers and the drives.
pub struct AtFloppyController {
    /// uPD765A behind the AT registers.
    chip: Upd765aFdc,
    /// Mounted floppy disks.
    drives: [Option<MountedFloppy>; AT_DRIVE_COUNT],
    /// Digital Output Register.
    dor: u8,
    /// Data rate selected through the CCR or DSR.
    rate: FdcDataRate,
    /// Disk-change latches of the drives.
    disk_change: [bool; AT_DRIVE_COUNT],
    /// Whether the warning for the non-DMA mode was given.
    warned_non_dma: bool,
    /// Presence of the disks in the drives.
    presence: FloppyPresence,
    /// Sticky flag of a sector data transfer on any drive, recorded by the
    /// sector read, write and format accessors.
    access: DriveAccessFlag,
}

impl Default for AtFloppyController {
    fn default() -> Self {
        Self::new()
    }
}

impl AtFloppyController {
    /// Creates a new floppy controller that the DOR holds in reset.
    pub fn new() -> Self {
        let mut chip = Upd765aFdc::new();
        chip.state.drive_has_disk = AT_DRIVES_READY_MASK;
        chip.reset_held = true;
        Self {
            chip,
            drives: [None, None],
            dor: 0,
            rate: FdcDataRate::Rate250Kbps,
            disk_change: [false; AT_DRIVE_COUNT],
            warned_non_dma: false,
            presence: FloppyPresence::new(),
            access: DriveAccessFlag::new(),
        }
    }

    /// Captures controller electronics, AT glue, and mounted media bindings.
    pub fn capture_mounted_state(
        &self,
    ) -> Result<AtFloppyControllerState, save_state::StateValidationError> {
        Ok(AtFloppyControllerState {
            electronics: self.chip.state.clone(),
            dor: self.dor,
            rate: match self.rate {
                FdcDataRate::Rate500Kbps => 0,
                FdcDataRate::Rate300Kbps => 1,
                FdcDataRate::Rate250Kbps => 2,
                FdcDataRate::Rate1Mbps => 3,
            },
            disk_change: self.disk_change,
            reset_held: self.chip.reset_held,
            standby: self.chip.standby,
            presence: self.presence.clone(),
            media: self.mounted_media_manifest()?,
        })
    }

    /// Restores controller electronics and AT glue while retaining media
    /// contents. The presence state must match the mounted media.
    pub fn restore_mounted_state(
        &mut self,
        state: AtFloppyControllerState,
    ) -> Result<(), save_state::StateValidationError> {
        state.electronics.validate_runtime_state()?;
        state
            .media
            .verify_current(&self.mounted_media_manifest()?)?;
        let mounted_mask = self
            .drives
            .iter()
            .enumerate()
            .filter(|(_, mounted)| mounted.is_some())
            .fold(0u8, |mask, (drive, _)| mask | (1u8 << drive));
        state.presence.validate(mounted_mask)?;
        let rate = match state.rate {
            0 => FdcDataRate::Rate500Kbps,
            1 => FdcDataRate::Rate300Kbps,
            2 => FdcDataRate::Rate250Kbps,
            3 => FdcDataRate::Rate1Mbps,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "floppy data rate is invalid",
                ));
            }
        };
        self.chip.state = state.electronics;
        self.dor = state.dor;
        self.rate = rate;
        self.disk_change = state.disk_change;
        self.chip.reset_held = state.reset_held;
        self.chip.standby = state.standby;
        self.presence = state.presence;
        Ok(())
    }

    /// Returns stable identities for mounted floppy slots.
    pub fn mounted_media_manifest(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        for (drive_index, mounted) in self.drives.iter().enumerate() {
            let Some(mounted) = mounted else {
                continue;
            };
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new(format!("floppy-{drive_index}"))?,
                slot: save_state::MediaSlot::new(save_state::MediaKind::Floppy, drive_index as u32),
                source_path: mounted.source_path().cloned(),
                media_type: mounted.image().format_name().to_owned(),
                identity: mounted.identity(),
                geometry: None,
                write_protected: mounted.image().write_protected,
                backend_generation: None,
            });
        }
        save_state::MediaManifest::new(bindings)
    }

    /// Returns a reference to the uPD765A.
    pub fn chip(&self) -> &Upd765aFdc {
        &self.chip
    }

    /// Returns a mutable reference to the uPD765A.
    pub fn chip_mut(&mut self) -> &mut Upd765aFdc {
        &mut self.chip
    }

    /// Writes the data register (command/parameter bytes).
    /// Returns an [`FdcAction`] indicating what the bus should do.
    pub fn write_data(&mut self, value: u8) -> FdcAction {
        let action = self.chip.write_data(value);
        if action != FdcAction::None && self.chip.state.nd && !self.warned_non_dma {
            warn!("AT FDC: non-DMA mode requested; only the DMA path is implemented");
            self.warned_non_dma = true;
        }
        action
    }

    /// Returns whether a sector data transfer happened since the last call
    /// and clears the record.
    pub fn take_drive_access(&self) -> bool {
        self.access.take()
    }

    /// Records a sector data transfer.
    pub fn record_drive_access(&self) {
        self.access.record();
    }

    /// Reads the AT Digital Output Register.
    pub fn read_dor(&self) -> u8 {
        self.dor
    }

    /// Writes the AT Digital Output Register.
    pub fn write_dor(&mut self, value: u8) -> DorEffect {
        let previous = self.dor;
        self.dor = value;
        let mut effect = DorEffect::default();

        if previous & DOR_NOT_RESET != 0 && value & DOR_NOT_RESET == 0 {
            self.perform_at_reset();
            self.chip.reset_held = true;
            effect.reset_started = true;
        }
        if previous & DOR_NOT_RESET == 0 && value & DOR_NOT_RESET != 0 {
            self.chip.reset_held = false;
            effect.reset_released = true;
        }
        if previous & DOR_IRQ_DMA_ENABLE != 0 && value & DOR_IRQ_DMA_ENABLE == 0 {
            self.chip.state.tc = true;
            self.chip.state.interrupt_pending = false;
            effect.irq_gate_dropped = true;
        }
        if previous & DOR_IRQ_DMA_ENABLE == 0 && value & DOR_IRQ_DMA_ENABLE != 0 {
            effect.irq_gate_raised = true;
        }

        effect
    }

    /// Reads the AT main status register.
    pub fn read_main_status(&self) -> u8 {
        if self.chip.reset_held {
            0
        } else {
            self.chip.read_status()
        }
    }

    /// Reads the AT Digital Input Register. Bit 7 (DSKCHG) reports the
    /// disk-change latch or a drive without a present disk while the motor
    /// of the selected drive runs.
    pub fn read_dir(&self) -> u8 {
        let drive = (self.dor & DOR_DRIVE_SELECT_MASK) as usize;
        if self.disk_changed(drive) && self.motor_on(drive) {
            0xFF
        } else {
            0x7F
        }
    }

    /// Writes the AT Configuration Control Register.
    pub fn write_ccr(&mut self, value: u8) {
        self.rate = FdcDataRate::from_select_bits(value);
    }

    /// Writes the AT Data Rate Select Register.
    pub fn write_dsr(&mut self, value: u8) -> bool {
        self.rate = FdcDataRate::from_select_bits(value);
        if value & DSR_SOFT_RESET != 0 && !self.chip.reset_held {
            self.perform_at_reset();
            return true;
        }
        false
    }

    /// Returns the AT data rate.
    pub fn data_rate(&self) -> FdcDataRate {
        self.rate
    }

    /// Returns whether the AT data rate can read the present media.
    pub fn data_rate_matches(&self, drive: usize) -> bool {
        let Some(mounted) = self.reachable(drive) else {
            return true;
        };
        match mounted.image().media_type {
            D88MediaType::Disk2HD => self.rate == FdcDataRate::Rate500Kbps,
            D88MediaType::Disk1DD | D88MediaType::Disk2DD => self.rate == FdcDataRate::Rate250Kbps,
            D88MediaType::Disk1D | D88MediaType::Disk2D => matches!(
                self.rate,
                FdcDataRate::Rate250Kbps | FdcDataRate::Rate300Kbps
            ),
        }
    }

    /// Loads the four AT ready-change statuses raised after reset.
    pub fn raise_reset_polling_status(&mut self) {
        for drive in 0..self.chip.state.drive_st0.len() {
            self.chip.state.drive_st0[drive] = ST0_READY_LINE_CHANGED | drive as u8;
        }
        self.chip.state.interrupt_pending = true;
    }

    /// Returns whether the AT IRQ and DRQ outputs are enabled.
    pub fn irq_enabled(&self) -> bool {
        self.dor & DOR_NOT_RESET != 0 && self.dor & DOR_IRQ_DMA_ENABLE != 0
    }

    /// Returns whether an AT drive motor is enabled.
    pub fn motor_on(&self, drive: usize) -> bool {
        self.dor & (DOR_MOTOR_0 << drive) != 0
    }

    /// Returns the AT drive selected in the DOR.
    pub fn selected_drive(&self) -> usize {
        (self.dor & DOR_DRIVE_SELECT_MASK) as usize
    }

    /// Returns whether the AT disk-change latch is set for the drive. Also
    /// true when the drive holds no present disk.
    pub fn disk_changed(&self, drive: usize) -> bool {
        if drive >= AT_DRIVE_COUNT {
            return true;
        }
        self.disk_change[drive] || self.reachable(drive).is_none()
    }

    /// Clears an AT disk-change latch after a head step. A step without a
    /// present disk keeps the latch.
    pub fn clear_disk_change_on_step(&mut self, drive: usize) {
        if drive < AT_DRIVE_COUNT && self.reachable(drive).is_some() {
            self.disk_change[drive] = false;
        }
    }

    /// Returns the mounted disk of an AT drive when it is present. A disk on
    /// its way stays hidden.
    fn reachable(&self, drive: usize) -> Option<&MountedFloppy> {
        if !self.presence.present(drive) {
            return None;
        }
        self.drives.get(drive)?.as_ref()
    }

    /// Returns the writable mounted disk of an AT drive when it is present.
    fn reachable_mut(&mut self, drive: usize) -> Option<&mut MountedFloppy> {
        if !self.presence.present(drive) {
            return None;
        }
        self.drives.get_mut(drive)?.as_mut()
    }

    /// Updates the disk-change latches and the write protect lines for the
    /// presence changes of an operation. A removal and an arrival both latch
    /// DSKCHG.
    fn apply_presence_edges(&mut self, edges: PresenceEdges) {
        for drive in 0..AT_DRIVE_COUNT {
            let mask = 1u8 << drive;
            if edges.removed(drive) {
                self.disk_change[drive] = true;
                self.chip.state.drive_write_protected &= !mask;
            }
            if edges.arrived(drive) {
                self.disk_change[drive] = true;
                let write_protected = self.drives[drive].as_ref().is_some_and(|mounted| {
                    mounted.image().write_protected || mounted.is_read_only()
                });
                if write_protected {
                    self.chip.state.drive_write_protected |= mask;
                } else {
                    self.chip.state.drive_write_protected &= !mask;
                }
            }
        }
    }

    /// Inserts an AT floppy disk image at machine cycle `now`. Returns the
    /// presence changes, see [`Self::insert_drive_backed`].
    pub fn insert_drive(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<PathBuf>,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert_drive_backed(drive, image, path.into(), now, delay_cycles)
    }

    /// Inserts an AT floppy disk image with the requested backing at machine
    /// cycle `now`. The disk in the drive leaves first. The new disk is
    /// present at once at power-on or with a zero `delay_cycles`, and arrives
    /// after `delay_cycles` otherwise. Returns the presence changes.
    pub fn insert_drive_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert_mounted(
            drive,
            crate::floppy::mounted_from_backing(image, backing),
            now,
            delay_cycles,
        )
    }

    /// Inserts a mounted AT floppy at machine cycle `now`. The disk in the
    /// drive leaves first. The new disk is present at once at power-on or
    /// with a zero `delay_cycles`, and arrives after `delay_cycles` otherwise.
    /// Returns the presence changes.
    pub fn insert_mounted(
        &mut self,
        drive: usize,
        mounted: MountedFloppy,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        if drive >= AT_DRIVE_COUNT {
            return PresenceEdges::default();
        }
        if let Some(previous) = self.drives[drive].take() {
            previous.eject();
        }
        self.drives[drive] = Some(mounted);
        let edges = self.presence.insert(drive, now, delay_cycles);
        self.apply_presence_edges(edges);
        edges
    }

    /// Makes the AT disks on their way present once machine cycle `now`
    /// reached their arrival cycle. Returns the presence changes.
    pub fn complete_arrivals(&mut self, now: u64) -> PresenceEdges {
        let edges = self.presence.complete_arrivals(now);
        self.apply_presence_edges(edges);
        edges
    }

    /// Returns the machine cycle at which the AT disks on their way arrive.
    pub fn arrival_cycle(&self) -> Option<u64> {
        self.presence.arrival_cycle()
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn drive_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.drives
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image_bytes)
    }

    /// Ejects an AT floppy disk image. A disk on its way never arrives.
    /// Returns the presence changes.
    pub fn eject_drive(&mut self, drive: usize) -> PresenceEdges {
        let (mounted, edges) = self.take_drive(drive);
        if let Some(mounted) = mounted {
            mounted.eject();
        }
        edges
    }

    /// Takes the mounted AT floppy out of a drive without a flush. The drive
    /// becomes empty and a disk on its way never arrives. Returns the mount
    /// and the presence changes.
    pub fn take_drive(&mut self, drive: usize) -> (Option<MountedFloppy>, PresenceEdges) {
        if drive >= AT_DRIVE_COUNT {
            return (None, PresenceEdges::default());
        }
        let mounted = self.drives[drive].take();
        let edges = self.presence.eject(drive);
        self.apply_presence_edges(edges);
        (mounted, edges)
    }

    /// Flushes all dirty AT floppy images. Returns the errors of the failed
    /// writes.
    pub fn flush_all_drives(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine(self.drives.iter_mut().flatten().map(|drive| drive.flush()))
    }

    /// Returns the present AT floppy image of a drive.
    pub fn drive(&self, drive: usize) -> Option<&FloppyImage> {
        self.reachable(drive).map(MountedFloppy::image)
    }

    /// Returns the mounted AT floppy image of a drive, present or on its way.
    pub fn mounted_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.drives.get(drive)?.as_ref().map(MountedFloppy::image)
    }

    /// Returns whether an AT drive holds a present disk.
    pub fn has_drive(&self, drive: usize) -> bool {
        self.reachable(drive).is_some()
    }

    /// Returns whether the present AT floppy of a drive is write-protected.
    pub fn is_write_protected(&self, drive: usize) -> bool {
        self.reachable(drive)
            .is_some_and(|mounted| mounted.image().write_protected)
    }

    /// Reads the data of an MFM sector by C/H/R/N near a track index. A found
    /// sector records a drive access.
    pub fn read_sector_data(
        &self,
        drive: usize,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&[u8]> {
        let data = self
            .reachable(drive)
            .and_then(|mounted| {
                let image = mounted.image();
                let target = (cylinder, head, record, size_code);
                let (found_track, slot) = find_sector_slot(image, track_index, target, true)?;
                image.sector_at_index(found_track, slot)
            })
            .map(|sector| sector.data.as_slice())?;
        self.access.record();
        Some(data)
    }

    /// Returns an AT sector at a rotational track index.
    pub fn sector_at_index(
        &self,
        drive: usize,
        track_index: usize,
        sector_index: usize,
    ) -> Option<&D88Sector> {
        self.reachable(drive)
            .and_then(|mounted| mounted.image().sector_at_index(track_index, sector_index))
    }

    /// Writes AT sector data and its data address mark, deleted or normal, to
    /// the sector in a slot of a track. A successful write records a drive access.
    pub fn write_sector_at(
        &mut self,
        drive: usize,
        track_index: usize,
        slot: usize,
        data: &[u8],
        deleted_mark: bool,
    ) -> bool {
        let written = match self.reachable_mut(drive) {
            Some(mounted) => mounted.write_sector_at(track_index, slot, data, deleted_mark),
            None => false,
        };
        if written {
            self.access.record();
        }
        written
    }

    /// Formats an AT floppy track in the recording mode `mfm` names. Formatting
    /// a mounted disk records a drive access.
    pub fn format_track(
        &mut self,
        drive: usize,
        track_index: usize,
        identifiers: &[(u8, u8, u8, u8)],
        data_size_code: u8,
        fill_byte: u8,
        mfm: bool,
    ) {
        if let Some(mounted) = self.reachable_mut(drive) {
            mounted.format_track(
                track_index,
                identifiers,
                data_size_code,
                fill_byte,
                mfm,
                &[],
            );
            self.access.record();
        }
    }

    fn perform_at_reset(&mut self) {
        self.chip.write_control(CTRL_RESET);
        self.chip.write_control(0);
        self.chip.state.drive_has_disk = AT_DRIVES_READY_MASK;
    }
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFile;

    use super::*;
    use crate::floppy::test_support::{build_mode_track, build_single_sided_d88};

    /// Machine cycle of the power-on.
    const POWER_ON_CYCLE: u64 = 0;

    /// Machine cycle of the runtime inserts of the presence tests.
    const RUNTIME_CYCLE: u64 = 1_000;

    /// Insert delay of the tests in machine cycles.
    const INSERT_DELAY_CYCLES: u64 = 500;

    /// Arrival cycle of a runtime insert.
    const ARRIVAL_CYCLE: u64 = RUNTIME_CYCLE + INSERT_DELAY_CYCLES;

    /// DOR value with the drive 0 motor on, drive 0 selected and the
    /// controller out of reset.
    const DOR_DRIVE_0_MOTOR_ON: u8 = DOR_MOTOR_0 | DOR_NOT_RESET | DOR_IRQ_DMA_ENABLE;

    /// DIR bit 7: the disk-change line.
    const DIR_DISK_CHANGE: u8 = 0x80;

    /// Drive mask of drive 0 in the drive line bit fields.
    const DRIVE_0_MASK: u8 = 0x01;

    /// Size of a 1.44 MB image in bytes.
    const IMAGE_1440K_SIZE: usize = 1_474_560;

    fn image_1440k() -> FloppyImage {
        FloppyImage::from_img_bytes(&vec![0u8; IMAGE_1440K_SIZE]).unwrap()
    }

    /// Builds a 1.44 MB image whose bytes all hold `fill`.
    fn filled_1440k(fill: u8) -> FloppyImage {
        FloppyImage::from_img_bytes(&vec![fill; IMAGE_1440K_SIZE]).unwrap()
    }

    /// Builds a controller with a power-on disk filled with 0x11 in drive 0,
    /// the drive 0 motor on and its disk-change latch cleared by a step.
    fn controller_with_settled_disk() -> AtFloppyController {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(
            0,
            filled_1440k(0x11),
            None,
            POWER_ON_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        fdc.write_dor(DOR_DRIVE_0_MOTOR_ON);
        fdc.clear_disk_change_on_step(0);
        assert_eq!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
        fdc
    }

    /// Asserts that drive 0 reports no present disk to the guest.
    fn assert_drive_hidden(fdc: &AtFloppyController) {
        assert!(!fdc.has_drive(0));
        assert!(fdc.drive(0).is_none());
        assert!(fdc.read_sector_data(0, 0, 0, 0, 1, 2).is_none());
        assert!(fdc.disk_changed(0));
        assert_ne!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
    }

    #[test]
    fn power_on_insert_is_present_and_latches_disk_change() {
        let mut fdc = AtFloppyController::new();
        let edges = fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
        assert!(edges.arrived(0));
        assert!(fdc.has_drive(0));
        assert!(fdc.disk_changed(0));
        assert_eq!(fdc.arrival_cycle(), None);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let mut fdc = controller_with_settled_disk();
        let edges = fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        assert!(edges.removed(0));
        assert!(!edges.arrived(0));
        assert_eq!(fdc.arrival_cycle(), Some(ARRIVAL_CYCLE));
        assert_drive_hidden(&fdc);
        assert!(fdc.mounted_image(0).is_some());
        assert_eq!(fdc.drive_image_bytes(0).unwrap()[0], 0x22);

        assert!(fdc.complete_arrivals(ARRIVAL_CYCLE - 1).is_empty());
        assert_drive_hidden(&fdc);

        let edges = fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(edges.arrived(0));
        assert_eq!(fdc.arrival_cycle(), None);
        assert_eq!(fdc.read_sector_data(0, 0, 0, 0, 1, 2).unwrap()[0], 0x22);
        assert_ne!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
        fdc.clear_disk_change_on_step(0);
        assert_eq!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
    }

    #[test]
    fn step_during_the_arrival_keeps_the_disk_change_latch() {
        let mut fdc = controller_with_settled_disk();
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        fdc.clear_disk_change_on_step(0);
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(fdc.disk_changed(0));
    }

    #[test]
    fn arrival_into_an_empty_drive_latches_disk_change() {
        let mut fdc = AtFloppyController::new();
        fdc.write_dor(DOR_DRIVE_0_MOTOR_ON);
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        assert_drive_hidden(&fdc);

        let edges = fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(edges.arrived(0));
        assert!(fdc.has_drive(0));
        assert!(fdc.disk_changed(0), "the arrival latches DSKCHG");
        assert_ne!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
        fdc.clear_disk_change_on_step(0);
        assert!(!fdc.disk_changed(0));
    }

    #[test]
    fn eject_during_the_arrival_cancels_it() {
        let mut fdc = controller_with_settled_disk();
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        let edges = fdc.eject_drive(0);
        assert!(edges.is_empty());
        assert_eq!(fdc.arrival_cycle(), None);
        assert!(fdc.complete_arrivals(ARRIVAL_CYCLE).is_empty());
        assert_drive_hidden(&fdc);
        assert!(fdc.mounted_image(0).is_none());
    }

    #[test]
    fn write_protect_line_follows_the_present_disk() {
        let mut fdc = AtFloppyController::new();
        let mut image = image_1440k();
        image.write_protected = true;
        fdc.insert_drive(0, image, None, RUNTIME_CYCLE, INSERT_DELAY_CYCLES);
        assert_eq!(fdc.chip.state.drive_write_protected & DRIVE_0_MASK, 0);
        assert!(!fdc.is_write_protected(0));
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert_ne!(fdc.chip.state.drive_write_protected & DRIVE_0_MASK, 0);
        assert!(fdc.is_write_protected(0));
        fdc.eject_drive(0);
        assert_eq!(fdc.chip.state.drive_write_protected & DRIVE_0_MASK, 0);
    }

    #[test]
    fn state_restore_keeps_the_disk_on_its_way() {
        let mut fdc = controller_with_settled_disk();
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        let state = fdc.capture_mounted_state().unwrap();
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(fdc.has_drive(0));

        fdc.restore_mounted_state(state).unwrap();
        assert_eq!(fdc.arrival_cycle(), Some(ARRIVAL_CYCLE));
        assert_drive_hidden(&fdc);
    }

    #[test]
    fn state_restore_rejects_presence_without_mounted_media() {
        let mut fdc = controller_with_settled_disk();
        let mut state = fdc.capture_mounted_state().unwrap();
        fdc.eject_drive(0);
        state.media = fdc.mounted_media_manifest().unwrap();
        assert!(fdc.restore_mounted_state(state).is_err());
    }

    #[test]
    fn sector_read_records_drive_access_until_taken() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
        assert!(!fdc.take_drive_access());

        assert!(fdc.read_sector_data(0, 0, 0, 0, 1, 2).is_some());
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn sector_read_finds_only_mfm_sectors() {
        for (mfm, expected) in [(false, None), (true, Some(0x31))] {
            let image = build_mode_track(&[(mfm, 1, 2, 0x31)]);
            let mut fdc = AtFloppyController::new();
            fdc.insert_drive(0, image, None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
            let data = fdc.read_sector_data(0, 0, 0, 0, 1, 2);
            assert_eq!(data.map(|data| data[0]), expected);
        }
    }

    #[test]
    fn sector_write_and_format_record_drive_access() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);

        assert!(fdc.write_sector_at(0, 0, 0, &[0x22; 512], false));
        assert!(fdc.take_drive_access());
        fdc.format_track(0, 0, &[(0, 0, 1, 2)], 2, 0xF6, true);
        assert!(fdc.take_drive_access());
    }

    #[test]
    fn data_rate_of_single_sided_media_follows_their_density() {
        for (media_byte, accepted) in [
            (
                0x30,
                &[FdcDataRate::Rate250Kbps, FdcDataRate::Rate300Kbps][..],
            ),
            (0x40, &[FdcDataRate::Rate250Kbps][..]),
        ] {
            let image =
                FloppyImage::from_d88_bytes(&build_single_sided_d88(media_byte, 40, 1)).unwrap();
            let mut fdc = AtFloppyController::new();
            fdc.insert_drive(0, image, None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
            for select_bits in 0..4 {
                fdc.write_ccr(select_bits);
                assert_eq!(
                    fdc.data_rate_matches(0),
                    accepted.contains(&fdc.data_rate())
                );
            }
        }
    }

    #[test]
    fn metadata_queries_and_missing_sectors_record_no_drive_access() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
        fdc.write_ccr(0);

        assert!(fdc.drive(0).is_some());
        assert!(fdc.has_drive(0));
        assert!(!fdc.is_write_protected(0));
        assert!(fdc.data_rate_matches(0));
        assert!(fdc.sector_at_index(0, 0, 0).is_some());
        assert!(fdc.read_sector_data(0, 0, 0, 0, 30, 2).is_none());
        assert!(!fdc.write_sector_at(1, 0, 0, &[0; 512], false));
        fdc.format_track(1, 0, &[(0, 0, 1, 2)], 2, 0xF6, true);
        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn media_handling_and_state_record_no_drive_access() {
        let image = image_1440k();
        let file = TemporaryFile::new("at_fdc_access", "image.img", &vec![0u8; 1_474_560]);
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(
            0,
            image,
            Some(file.path().to_path_buf()),
            POWER_ON_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        assert!(fdc.write_sector_at(0, 0, 0, &[0x22; 512], false));
        assert!(fdc.take_drive_access());
        fdc.flush_all_drives().expect("flush succeeds");
        let state = fdc.capture_mounted_state().unwrap();
        fdc.restore_mounted_state(state).unwrap();
        assert!(fdc.drive_image_bytes(0).is_some());
        fdc.eject_drive(0);

        assert!(!fdc.take_drive_access());
    }
}
