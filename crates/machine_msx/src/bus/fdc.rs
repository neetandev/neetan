//! Sony WD2793 disk-system glue.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. The
//! drive reads not ready while it holds no present disk, and the disk change
//! latch of `0x3FFD` bit 2 records each removal and runtime arrival until the
//! guest reads it.

use std::path::PathBuf;

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive,
    wd17xx_fdc::{FixedDelayTiming, FixedSeek, Wd17xxTiming},
};

use super::{MsxBus, OPEN_BUS};
use crate::{FirmwareRegion, scheduler::EventMsx};

/// Status and command register offset in the disk ROM window.
const FDC_STATUS_COMMAND: u16 = 0x3FF8;
/// Track register offset in the disk ROM window.
const FDC_TRACK: u16 = 0x3FF9;
/// Sector register offset in the disk ROM window.
const FDC_SECTOR: u16 = 0x3FFA;
/// Data register offset in the disk ROM window.
const FDC_DATA: u16 = 0x3FFB;
/// Side-select latch offset in the disk ROM window.
const FDC_SIDE: u16 = 0x3FFC;
/// Drive-select and motor latch offset in the disk ROM window.
const FDC_DRIVE_CONTROL: u16 = 0x3FFD;
/// WD2793 line-status offset in the disk ROM window.
const FDC_LINE_STATUS: u16 = 0x3FFF;
/// Drive-control motor bit.
const DRIVE_CONTROL_MOTOR: u8 = 0x80;
/// Drive-control drive-selection mask.
const DRIVE_CONTROL_SELECT_MASK: u8 = 0x03;
/// Drive-control readback bit that reads one while no disk change is latched.
const DRIVE_CONTROL_NO_DISK_CHANGE: u8 = 0x04;

/// Spindle speed of the Sony 3.5-inch 2DD drive in revolutions per minute.
/// The 2DD drive spins at 300 rpm.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Timing of the WD2793 and its drives. The step periods belong to the rates 0
/// to 3. The sector delay covers the wait for the addressed record.
pub(super) const FDC_TIMING: Wd17xxTiming = Wd17xxTiming::FixedDelay(FixedDelayTiming {
    seek: FixedSeek::EachStep([6_000_000, 12_000_000, 20_000_000, 30_000_000]),
    sector_delay_nanoseconds: 15_000_000,
    revolution_nanoseconds: 200_000_000,
});

/// Time the drive motor keeps running after the motor latch clears.
const MOTOR_OFF_DELAY_NANOSECONDS: u64 = 4_000_000_000;

impl<T: TraceSink> MsxBus<T> {
    /// Returns whether the disk ROM exposes an FDC register at this address.
    pub(super) fn fdc_is_selected(&self, address: u16) -> bool {
        (FDC_STATUS_COMMAND..=FDC_LINE_STATUS).contains(&(address & 0x3FFF))
            && self.memory.selected_firmware_region(address) == Some(FirmwareRegion::DiskRom)
    }

    /// Reads a selected disk-system register.
    pub(super) fn fdc_read(&mut self, address: u16) -> u8 {
        let offset = address & 0x3FFF;
        let now = self.current_cycle;
        let Some(controller) = self.fdc.as_mut() else {
            return OPEN_BUS;
        };
        let value = match offset {
            FDC_STATUS_COMMAND => controller.read_status(now),
            FDC_TRACK => controller.read_track_register(),
            FDC_SECTOR => controller.read_sector_register(),
            FDC_DATA => controller.read_data_pio(now),
            FDC_SIDE => 0xFE | controller.side(),
            FDC_DRIVE_CONTROL => {
                let mut value = self.fdc_drive_control & !DRIVE_CONTROL_NO_DISK_CHANGE;
                if !controller.take_disk_changed() {
                    value |= DRIVE_CONTROL_NO_DISK_CHANGE;
                }
                value
            }
            FDC_LINE_STATUS => {
                0x3F | u8::from(!controller.irq_line()) << 6 | u8::from(!controller.drq()) << 7
            }
            _ => OPEN_BUS,
        };
        self.sync_fdc_schedule();
        value
    }

    /// Emits an FDC read device trace event for a read-sector command.
    fn trace_fdc_read(&mut self, cylinder: u8, record: u8) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::MSX_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::MSX_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(cylinder)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(record)),
                    },
                ],
            }),
        );
    }

    /// Writes a selected disk-system register.
    pub(super) fn fdc_write(&mut self, address: u16, value: u8) {
        let offset = address & 0x3FFF;
        let now = self.current_cycle;
        let mut fdc_read = None;
        let Some(controller) = self.fdc.as_mut() else {
            return;
        };
        match offset {
            FDC_STATUS_COMMAND => {
                controller.write_command(value, now);
                // WD17xx Type II Read Sector opcodes are 0x80..0x9F.
                if value & 0xE0 == 0x80 {
                    fdc_read = Some((
                        controller.read_track_register(),
                        controller.read_sector_register(),
                    ));
                }
            }
            FDC_TRACK => controller.write_track_register(value, now),
            FDC_SECTOR => controller.write_sector_register(value, now),
            FDC_DATA => controller.write_data_pio(value, now),
            FDC_SIDE => controller.set_side(value, now),
            FDC_DRIVE_CONTROL => {
                self.fdc_drive_control = value;
                let selected_drive = match value & DRIVE_CONTROL_SELECT_MASK {
                    0 | 2 => 0,
                    1 => 1,
                    _ => 3,
                };
                controller.select_drive(selected_drive, now);
                if value & DRIVE_CONTROL_MOTOR != 0 {
                    controller.set_motor(true, now);
                } else {
                    controller.stop_motor_after(MOTOR_OFF_DELAY_NANOSECONDS, now);
                }
            }
            _ => {}
        }
        if let Some((cylinder, record)) = fdc_read {
            self.trace_fdc_read(cylinder, record);
        }
        self.sync_fdc_schedule();
    }

    /// Synchronizes WD2793 task and PIO scheduler slots.
    pub(super) fn sync_fdc_schedule(&mut self) {
        let Some(controller) = self.fdc.as_ref() else {
            self.scheduler.cancel(EventMsx::FdcTask);
            self.scheduler.cancel(EventMsx::FdcPio);
            return;
        };
        match controller.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventMsx::FdcTask, cycle),
            None => self.scheduler.cancel(EventMsx::FdcTask),
        }
        match controller.next_pio_event_cycle() {
            Some(cycle) => self.scheduler.schedule(EventMsx::FdcPio, cycle),
            None => self.scheduler.cancel(EventMsx::FdcPio),
        }
    }

    /// Runs a scheduled WD2793 command task.
    pub(super) fn run_fdc_task(&mut self, now: u64) {
        if let Some(controller) = self.fdc.as_mut() {
            let outcome = controller.run_task(now);
            debug_assert!(outcome.dma_read.is_none() && outcome.dma_write_len.is_none());
        }
        self.sync_fdc_schedule();
    }

    /// Runs a scheduled WD2793 PIO event.
    pub(super) fn run_fdc_pio(&mut self, now: u64) {
        if let Some(controller) = self.fdc.as_mut() {
            controller.run_pio_event(now);
        }
        self.sync_fdc_schedule();
    }

    /// Mounts a floppy image in a built-in drive.
    pub fn insert_floppy(&mut self, drive: usize, image: FloppyImage, path: PathBuf) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Mounts a floppy image in a built-in drive with the requested backing.
    /// A disk that replaces another one empties the drive first. A disk
    /// inserted while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A disk mounted at
    /// power-on is present at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy in a built-in drive, with the arrival and the
    /// automatic sound cartridge of [`Self::insert_floppy_backed`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let digest = rom_loader::blake3_hex(&mounted.image_bytes());
        if let Some(mapper) = crate::sound_cartridge_for_disk_blake3(&digest)
            && !self.memory.cartridge_present(1)
        {
            self.memory
                .insert_cartridge_with_mapper(1, &[], mapper, None)
                .expect("automatic SCC+ cartridge has a valid slot and mapper");
        }
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.cpu_clock_hz()),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        let now = self.current_cycle;
        if let Some(controller) = self.fdc.as_mut() {
            controller.insert(drive, mounted, now, delay_cycles);
        }
        self.sync_floppy_arrival_event();
    }

    /// Returns the floppy image mounted in a built-in drive, present or on
    /// its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.fdc
            .as_ref()
            .and_then(|controller| controller.mounted_image(drive))
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.fdc
            .as_ref()
            .and_then(|controller| controller.drive_image_bytes(drive))
    }

    /// Ejects and flushes a built-in floppy. A disk on its way never arrives.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes a built-in floppy out of its drive without a flush. A disk on
    /// its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let mounted = self
            .fdc
            .as_mut()
            .and_then(|controller| controller.take(drive).0);
        self.sync_floppy_arrival_event();
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(super) fn on_floppy_arrival(&mut self) {
        let now = self.current_cycle;
        if let Some(controller) = self.fdc.as_mut() {
            controller.complete_arrivals(now);
        }
        self.sync_floppy_arrival_event();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self
            .fdc
            .as_ref()
            .and_then(|controller| controller.arrival_cycle())
        {
            Some(cycle) => self.scheduler.schedule(EventMsx::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventMsx::FloppyArrival),
        }
    }

    /// Flushes every mounted floppy.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        match self.fdc.as_mut() {
            Some(controller) => controller.flush_all(),
            None => Ok(()),
        }
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        common::DriveActivity {
            floppy: self
                .fdc
                .as_ref()
                .is_some_and(|controller| controller.take_drive_access()),
            ..common::DriveActivity::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use device::floppy::{
        FloppyImage,
        d88::{D88Disk, D88MediaType, D88Sector},
    };

    use super::*;
    use crate::MsxModel;

    /// Builds a double-density disk with one 512-byte sector on track 0.
    fn single_sector_image() -> FloppyImage {
        filled_image(0xA5)
    }

    /// Builds a double-density disk whose single 512-byte sector on track 0
    /// holds `fill`.
    fn filled_image(fill: u8) -> FloppyImage {
        track_image(&[vec![fill; 512]])
    }

    /// Builds a double-density disk whose track 0 holds the given 512-byte
    /// sectors with the records from 1 on.
    fn track_image(contents: &[Vec<u8>]) -> FloppyImage {
        let sectors = (1..)
            .zip(contents)
            .map(|(record, data)| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code: 2,
                sector_count: contents.len() as u16,
                mfm_flag: 0x00,
                deleted: 0x00,
                status: 0x00,
                reserved: [0; 5],
                data: data.clone(),
                source_offset: None,
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2DD,
            vec![Some(sectors)],
        ))
    }

    #[test]
    fn guest_sector_read_records_floppy_activity_until_taken() {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(0, single_sector_image(), common::MediaBacking::Ram);
        bus.fdc_write(FDC_DRIVE_CONTROL, DRIVE_CONTROL_MOTOR);
        bus.fdc_write(FDC_SECTOR, 1);
        bus.fdc_write(FDC_STATUS_COMMAND, 0x80);
        assert!(bus.take_drive_activity().is_idle());

        let task_cycle = bus
            .fdc
            .as_ref()
            .and_then(|controller| controller.next_task_cycle())
            .expect("the read sector task is scheduled");
        bus.set_current_cycle(task_cycle);
        bus.run_fdc_task(task_cycle);
        assert_eq!(
            bus.take_drive_activity(),
            common::DriveActivity {
                floppy: true,
                ..common::DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());
    }

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// WD2793 status bit of a drive without a present disk.
    const STATUS_NOT_READY: u8 = 0x80;

    /// WD2793 status bit of a running command.
    const STATUS_BUSY: u8 = 0x01;

    /// Line status bit that reads one while no data request is active.
    const LINE_STATUS_NO_DATA_REQUEST: u8 = 0x80;

    /// WD2793 command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// WD2793 command byte of RESTORE at the fastest step rate.
    const COMMAND_RESTORE: u8 = 0x00;

    /// WD2793 command byte of WRITE SECTOR.
    const COMMAND_WRITE_SECTOR: u8 = 0xA0;

    /// Drive control value that selects drive 0 with the motor on.
    const SELECT_DRIVE_0: u8 = DRIVE_CONTROL_MOTOR;

    /// Drive control value that selects drive 1 with the motor on.
    const SELECT_DRIVE_1: u8 = DRIVE_CONTROL_MOTOR | 0x01;

    /// Mounts a disk at power-on, starts the motor and swaps the disk in place
    /// at [`SWAP_CYCLE`]. Returns the bus and the arrival cycle.
    fn swap_disk() -> (MsxBus, u64) {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.fdc_write(FDC_DRIVE_CONTROL, DRIVE_CONTROL_MOTOR);
        assert_ne!(
            bus.fdc_read(FDC_DRIVE_CONTROL) & DRIVE_CONTROL_NO_DISK_CHANGE,
            0
        );
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy_backed(0, filled_image(0xAA), common::MediaBacking::Ram);
        let arrival = SWAP_CYCLE
            + floppy_drive::insert_delay_cycles(
                u64::from(bus.cpu_clock_hz()),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Returns the armed cycle of the floppy arrival event.
    fn arrival_event_cycle(bus: &MsxBus) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[EventMsx::FloppyArrival as usize]
    }

    /// Reads sector 1 of the selected drive and returns its first byte, or `None` when
    /// the command transfers no data.
    fn read_first_byte(bus: &mut MsxBus) -> Option<u8> {
        bus.fdc_write(FDC_SECTOR, 1);
        bus.fdc_write(FDC_STATUS_COMMAND, COMMAND_READ_SECTOR);
        let task_cycle = bus
            .fdc
            .as_ref()
            .and_then(|controller| controller.next_task_cycle())
            .expect("the read sector task is scheduled");
        bus.set_current_cycle(task_cycle);
        bus.process_events();
        let first_byte_cycle = bus
            .fdc
            .as_ref()
            .and_then(|controller| controller.next_drq_cycle())?;
        bus.set_current_cycle(first_byte_cycle);
        Some(bus.fdc_read(FDC_DATA))
    }

    /// Asserts that the selected drive reports no present disk.
    fn assert_drive_empty(bus: &mut MsxBus) {
        assert_ne!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_first_byte(bus), None);
        assert_ne!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut MsxBus, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        bus.process_events();
        assert_ne!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);

        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_eq!(arrival_event_cycle(bus), None);
        assert_eq!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_first_byte(bus), Some(0xAA));
    }

    /// Selects a drive and returns whether the selected drive is ready.
    fn select_reads_ready(bus: &mut MsxBus, drive_control: u8) -> bool {
        bus.fdc_write(FDC_DRIVE_CONTROL, drive_control);
        bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY == 0
    }

    /// Selects a drive and takes its disk change latch.
    fn select_and_take_disk_change(bus: &mut MsxBus, drive_control: u8) -> bool {
        bus.fdc_write(FDC_DRIVE_CONTROL, drive_control);
        bus.fdc_read(FDC_DRIVE_CONTROL) & DRIVE_CONTROL_NO_DISK_CHANGE == 0
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_drive_empty(&mut bus);
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(filled_image(0xAA).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn disk_change_latch_clears_on_a_read_of_the_drive_control() {
        let (mut bus, arrival) = swap_disk();
        bus.set_current_cycle(arrival);
        bus.process_events();
        bus.fdc_write(FDC_STATUS_COMMAND, COMMAND_RESTORE);
        assert_eq!(
            bus.fdc_read(FDC_DRIVE_CONTROL) & DRIVE_CONTROL_NO_DISK_CHANGE,
            0,
            "a command leaves the disk change latched"
        );
        assert_ne!(
            bus.fdc_read(FDC_DRIVE_CONTROL) & DRIVE_CONTROL_NO_DISK_CHANGE,
            0,
            "the read clears the disk change"
        );
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert_eq!(arrival_event_cycle(&bus), None);

        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_drive_empty(&mut bus);
        assert_eq!(bus.floppy_image_bytes(0), None);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventMsx::FloppyArrival as usize] = None;
        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_eq!(arrival_event_cycle(&bus), None);

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn guest_reads_the_disk_of_drive_1_while_drive_0_is_empty() {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(1, filled_image(0xAA), common::MediaBacking::Ram);
        bus.fdc_write(FDC_DRIVE_CONTROL, SELECT_DRIVE_0);
        assert_drive_empty(&mut bus);
        assert!(bus.take_drive_activity().is_idle());

        assert!(select_reads_ready(&mut bus, SELECT_DRIVE_1));
        let mut data = vec![read_first_byte(&mut bus).expect("drive 1 transfers the sector")];
        while let Some(byte_cycle) = bus
            .fdc
            .as_ref()
            .and_then(|controller| controller.next_drq_cycle())
        {
            bus.set_current_cycle(byte_cycle);
            data.push(bus.fdc_read(FDC_DATA));
        }
        assert_eq!(data, vec![0xAA; 512]);
        assert_eq!(
            bus.take_drive_activity(),
            common::DriveActivity {
                floppy: true,
                ..common::DriveActivity::default()
            }
        );

        assert!(!select_reads_ready(&mut bus, SELECT_DRIVE_0));
    }

    #[test]
    fn each_drive_reads_its_own_disk() {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.insert_floppy_backed(1, filled_image(0xAA), common::MediaBacking::Ram);
        for (drive_control, fill) in [(SELECT_DRIVE_1, 0xAA), (SELECT_DRIVE_0, 0x55)] {
            assert!(select_reads_ready(&mut bus, drive_control));
            assert_eq!(read_first_byte(&mut bus), Some(fill));
        }
    }

    #[test]
    fn guest_writes_one_sector_of_the_disk_in_drive_1() {
        let original = [vec![0x11; 512], vec![0x22; 512], vec![0x33; 512]];
        let written: Vec<u8> = (0..512u16).map(|index| (index % 251) as u8).collect();
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        for drive in 0..2 {
            bus.insert_floppy_backed(drive, track_image(&original), common::MediaBacking::Ram);
        }
        assert!(select_reads_ready(&mut bus, SELECT_DRIVE_1));
        bus.fdc_write(FDC_SECTOR, 2);
        bus.fdc_write(FDC_STATUS_COMMAND, COMMAND_WRITE_SECTOR);

        let mut remaining = written.iter();
        while bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_BUSY != 0 {
            let cycle = bus
                .next_event_cycle()
                .expect("the write command has a scheduled event");
            bus.set_current_cycle(cycle);
            bus.process_events();
            if bus.fdc_read(FDC_LINE_STATUS) & LINE_STATUS_NO_DATA_REQUEST == 0 {
                let byte = remaining.next().expect("the sector takes 512 bytes");
                bus.fdc_write(FDC_DATA, *byte);
            }
        }
        assert_eq!(remaining.len(), 0);
        assert_eq!(bus.fdc_read(FDC_STATUS_COMMAND), 0);

        let [first, _, third] = original.clone();
        assert_eq!(
            bus.floppy_image_bytes(1),
            Some(track_image(&[first, written, third]).to_bytes())
        );
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(track_image(&original).to_bytes())
        );
    }

    #[test]
    fn disk_change_latches_of_the_drives_are_independent() {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.insert_floppy_backed(1, filled_image(0xAA), common::MediaBacking::Ram);
        bus.set_current_cycle(SWAP_CYCLE);

        bus.eject_floppy(1);
        assert!(!select_and_take_disk_change(&mut bus, SELECT_DRIVE_0));
        assert!(select_and_take_disk_change(&mut bus, SELECT_DRIVE_1));
        assert!(!select_and_take_disk_change(&mut bus, SELECT_DRIVE_1));

        bus.eject_floppy(0);
        assert!(!select_and_take_disk_change(&mut bus, SELECT_DRIVE_1));
        assert!(select_and_take_disk_change(&mut bus, SELECT_DRIVE_0));
    }

    #[test]
    fn drive_0_stays_ready_while_a_disk_arrives_in_drive_1() {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy_backed(1, filled_image(0xAA), common::MediaBacking::Ram);
        let arrival = SWAP_CYCLE
            + floppy_drive::insert_delay_cycles(
                u64::from(bus.cpu_clock_hz()),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert!(select_reads_ready(&mut bus, SELECT_DRIVE_0));
        assert!(!select_reads_ready(&mut bus, SELECT_DRIVE_1));

        assert_new_disk_arrives(&mut bus, arrival);
        assert!(select_and_take_disk_change(&mut bus, SELECT_DRIVE_1));
        assert!(!select_and_take_disk_change(&mut bus, SELECT_DRIVE_0));
        assert!(select_reads_ready(&mut bus, SELECT_DRIVE_0));
    }

    #[test]
    fn eject_of_drive_1_keeps_the_disk_of_drive_0() {
        let mut bus = MsxBus::new(MsxModel::Msx2, 48_000);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.insert_floppy_backed(1, filled_image(0xAA), common::MediaBacking::Ram);
        assert_eq!(
            bus.floppy_image_bytes(1),
            Some(filled_image(0xAA).to_bytes())
        );

        bus.eject_floppy(1);
        assert_eq!(bus.floppy_image_bytes(1), None);
        assert!(!select_reads_ready(&mut bus, SELECT_DRIVE_1));
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(filled_image(0x55).to_bytes())
        );
        assert!(select_reads_ready(&mut bus, SELECT_DRIVE_0));
    }

    #[test]
    fn model_without_disk_controller_stays_idle() {
        let mut bus = MsxBus::new(MsxModel::Msx, 48_000);
        bus.fdc_write(FDC_STATUS_COMMAND, 0x80);
        assert!(bus.take_drive_activity().is_idle());
    }
}
