//! MB8877 floppy controller glue for the FM-7.
//!
//! The MB8877 (WD1793 family) hangs off the main 6809 at `0xFD18-0xFD1F` and moves
//! sector data one byte at a time through the data register: the base FM-7 has no
//! DMA, so software polls the `0xFD1F` DRQ line to transfer each byte and the
//! `0xFD1F` IRQ line / `0xFD18` status for completion.
//!
//! The drives follow the physical model of the 2D drive of the machine. A
//! command waits for the head and for the sectors on the turning disk. The
//! `0xFD1D` motor bit switches the motor of the drives directly.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. The
//! MB8877 status reads not ready while the selected drive holds no present
//! disk and while the disk does not turn.

use std::path::PathBuf;

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive::{self, DriveModel, YD580, YD625},
    wd17xx_fdc::{RotationalTiming, WD17XX_PLATFORM_FM7, Wd17xxFdc, Wd17xxTiming},
};

use super::{Fm7Bus, OPEN_BUS};
use crate::{Fm7Model, scheduler::EventFm7};

/// `0xFD18` MB8877 status (read) and command (write) register.
const PORT_FDC_STATUS_COMMAND: u8 = 0x18;
/// `0xFD19` MB8877 track register.
const PORT_FDC_TRACK: u8 = 0x19;
/// `0xFD1A` MB8877 sector register.
const PORT_FDC_SECTOR: u8 = 0x1A;
/// `0xFD1B` MB8877 data register (PIO transfer).
const PORT_FDC_DATA: u8 = 0x1B;
/// `0xFD1C` side-select register.
const PORT_FDC_SIDE: u8 = 0x1C;
/// `0xFD1D` drive-select and motor register.
const PORT_FDC_DRIVE_MOTOR: u8 = 0x1D;
/// `0xFD1E` register present only on the AV40 (out of scope); reads open bus.
const PORT_FDC_UNUSED: u8 = 0x1E;
/// `0xFD1F` DRQ/IRQ status register (read-only).
const PORT_FDC_DRQ_IRQ: u8 = 0x1F;

/// `0xFD1C` write bit selecting the head/side.
const SIDE_SELECT_MASK: u8 = 0x01;
/// `0xFD1C` read base with only the side bit meaningful; upper bits read as one.
const SIDE_READBACK_BASE: u8 = 0xFE;

/// `0xFD1D` write bits selecting the active drive.
pub(super) const DRIVE_SELECT_MASK: u8 = 0x03;
/// `0xFD1D` write bit switching the motor on.
const MOTOR_ON_BIT: u8 = 0x80;
/// `0xFD1D` read base with the drive-select and motor bits overlaid.
const DRIVE_MOTOR_READBACK_BASE: u8 = 0x3C;
/// `0xFD1D` read bit reporting the motor as switched on for a fitted drive.
const MOTOR_READY_BIT: u8 = 0x80;

/// `0xFD1F` read base; the low six bits always read as one.
const DRQ_IRQ_READBACK_BASE: u8 = 0x3F;
/// `0xFD1F` read bit reporting a pending data request (DRQ).
const DRQ_STATUS_BIT: u8 = 0x80;
/// `0xFD1F` read bit reporting a pending controller interrupt (IRQ).
const IRQ_STATUS_BIT: u8 = 0x40;

/// Spindle speed in revolutions per minute that sets the arrival delay of an
/// inserted disk.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Returns the model of the 2D drives of a machine: the drives of the external
/// 5.25-inch unit of the FM-7 and the built-in 3.5-inch drives of the FM-77AV.
const fn drive_model(model: Fm7Model) -> DriveModel {
    match model {
        Fm7Model::Fm7 => YD580,
        Fm7Model::Fm77Av => YD625,
    }
}

/// Builds the MB8877 controller with the FM-7 wiring. The 1 MHz clock of the
/// controller gives the step periods 6, 12, 20 and 30 ms.
pub(super) fn new_fdc(model: Fm7Model) -> Wd17xxFdc<WD17XX_PLATFORM_FM7> {
    let timing = Wd17xxTiming::Rotational(RotationalTiming::fd179x(drive_model(model)));
    let mut fdc = Wd17xxFdc::new(model.main_clock_hz(), timing);
    // The real WD1793 always asserts its interrupt line on command completion;
    // the FM-7 gates delivery to the CPU with the `0xFD02` bit 4 mask instead. So
    // the chip output stays enabled and `0xFD1F` bit 6 reports the raw line.
    fdc.set_irq_enable(true);
    fdc
}

impl<T: TraceSink> Fm7Bus<T> {
    /// Reads an FDC port (`0xFD18-0xFD1F`).
    pub(crate) fn fdc_read(&mut self, port: u8) -> u8 {
        let now = self.current_cycle();
        match port {
            PORT_FDC_STATUS_COMMAND => {
                let value = self.fdc.read_status(now);
                self.sync_fdc();
                value
            }
            PORT_FDC_TRACK => self.fdc.read_track_register(),
            PORT_FDC_SECTOR => self.fdc.read_sector_register(),
            PORT_FDC_DATA => {
                let value = self.fdc.read_data_pio(now);
                self.sync_fdc();
                value
            }
            PORT_FDC_SIDE => SIDE_READBACK_BASE | self.fdc_side,
            PORT_FDC_DRIVE_MOTOR => self.fdc_drive_motor_readback(),
            PORT_FDC_UNUSED => OPEN_BUS,
            PORT_FDC_DRQ_IRQ => {
                let mut value = DRQ_IRQ_READBACK_BASE;
                if self.fdc.drq_line(now) {
                    value |= DRQ_STATUS_BIT;
                }
                if self.fdc.irq_line() {
                    value |= IRQ_STATUS_BIT;
                }
                value
            }
            _ => OPEN_BUS,
        }
    }

    /// Emits an FDC read device trace event for a read-sector command.
    fn trace_fdc_read_command(&mut self, command: u8) {
        // WD17xx Type II Read Sector opcodes are 0x80..0x9F.
        if command & 0xE0 != 0x80 {
            return;
        }
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::FM7_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let drive = self.fdc_drive_select;
        let head = self.fdc_side;
        let cylinder = self.fdc.read_track_register();
        let record = self.fdc.read_sector_register();
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle(), Some(u64::from(self.cpu_clock_hz()))),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::FM7_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::DRIVE,
                        value: TraceValue::Unsigned(u64::from(drive)),
                    },
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(cylinder)),
                    },
                    TraceField {
                        name: trace_id::field::HEAD,
                        value: TraceValue::Unsigned(u64::from(head)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(record)),
                    },
                ],
            }),
        );
    }

    /// Writes an FDC port (`0xFD18-0xFD1F`).
    pub(crate) fn fdc_write(&mut self, port: u8, value: u8) {
        let now = self.current_cycle();
        match port {
            PORT_FDC_STATUS_COMMAND => {
                self.fdc.write_command(value, now);
                self.trace_fdc_read_command(value);
            }
            PORT_FDC_TRACK => self.fdc.write_track_register(value, now),
            PORT_FDC_SECTOR => self.fdc.write_sector_register(value, now),
            PORT_FDC_DATA => self.fdc.write_data_pio(value, now),
            PORT_FDC_SIDE => {
                self.fdc_side = value & SIDE_SELECT_MASK;
                self.fdc.set_side(self.fdc_side, now);
            }
            PORT_FDC_DRIVE_MOTOR => {
                self.fdc_drive_select = value & DRIVE_SELECT_MASK;
                self.fdc
                    .select_drive(usize::from(self.fdc_drive_select), now);
                self.fdc_motor_on = value & MOTOR_ON_BIT != 0;
                self.fdc.set_motor(self.fdc_motor_on, now);
            }
            PORT_FDC_UNUSED | PORT_FDC_DRQ_IRQ => {}
            _ => {}
        }
        self.sync_fdc();
    }

    /// The `0xFD1D` readback: drive-select bits over the fixed base, plus the motor
    /// bit when the motor is switched on and the selected drive is fitted. The bit
    /// reflects the written control latch immediately; the boot ROM checks it a
    /// few microseconds after switching the motor on and performs the physical
    /// spin-up wait itself.
    fn fdc_drive_motor_readback(&self) -> u8 {
        let mut value = DRIVE_MOTOR_READBACK_BASE | self.fdc_drive_select;
        if self.fdc_motor_on && self.fdc_drive_select < self.model().drive_count() {
            value |= MOTOR_READY_BIT;
        }
        value
    }

    /// Passes the main clock in effect to the controller and arms its events at
    /// the cycles of this clock.
    pub(super) fn follow_main_clock_in_fdc(&mut self) {
        self.fdc
            .set_cpu_clock(self.cpu_clock_hz(), self.current_cycle);
        self.sync_fdc_schedule();
        self.sync_floppy_arrival_event();
    }

    /// Updates the scheduled task and the interrupt line after an access to the
    /// controller or a change of its drives.
    fn sync_fdc(&mut self) {
        self.sync_fdc_schedule();
        self.sync_fdc_interrupt();
    }

    /// Schedules (or cancels) the controller's next command-completion task or
    /// lost-data deadline.
    fn sync_fdc_schedule(&mut self) {
        match self.fdc.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventFm7::FdcSeekComplete, cycle),
            None => self.scheduler.cancel(EventFm7::FdcSeekComplete),
        }
    }

    /// Runs the controller's scheduled command task (seek settle, sector fetch, or
    /// the next record of a multi-sector transfer). Transfer commands stage their
    /// bytes behind the DRQ line for the CPU-polled data register to drain.
    pub(crate) fn on_fdc_seek_complete(&mut self, now: u64) {
        let outcome = self.fdc.run_task(now);
        debug_assert!(outcome.dma_read.is_none() && outcome.dma_write_len.is_none());
        self.sync_fdc();
    }

    /// Mirrors the controller's interrupt line into the main IRQ controller, where
    /// the `0xFD02` bit 4 mask gates delivery to the CPU.
    fn sync_fdc_interrupt(&mut self) {
        let line = self.fdc.irq_line();
        self.interrupts.set_fdc_pending(
            line,
            common::TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.cpu_clock_hz())),
            ),
            &mut self.tracer,
        );
    }

    /// Mounts a floppy image into `drive`, remembering its backing path.
    pub fn insert_floppy(&mut self, drive: usize, image: FloppyImage, path: PathBuf) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first. A disk inserted
    /// while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions at the main clock
    /// in effect. A disk mounted at power-on is present at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy into `drive`, with the arrival of
    /// [`Self::insert_floppy_backed`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.cpu_clock_hz()),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        self.fdc
            .insert(drive, mounted, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
        self.sync_fdc();
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.fdc.mounted_image(drive)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.fdc.drive_image_bytes(drive)
    }

    /// Ejects and flushes the floppy in `drive`. A disk on its way never
    /// arrives.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of `drive` without a flush. A disk on its way
    /// never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let (mounted, _) = self.fdc.take(drive);
        self.sync_floppy_arrival_event();
        self.sync_fdc();
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(crate) fn on_floppy_arrival(&mut self) {
        self.fdc.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
        self.sync_fdc();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    fn sync_floppy_arrival_event(&mut self) {
        match self.fdc.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventFm7::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventFm7::FloppyArrival),
        }
    }

    /// Flushes every mounted floppy to its backing file.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        self.fdc.flush_all()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        common::DriveActivity {
            floppy: self.fdc.take_drive_access(),
            ..common::DriveActivity::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use device::floppy::d88::{D88Disk, D88MediaType, D88Sector};

    use super::*;
    use crate::{BootMode, JoystickPortDevice};

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// Revolution time of the drives in nanoseconds.
    const REVOLUTION_NANOSECONDS: u64 = 200_000_000;

    /// Time of one byte at 250 kbit/s in nanoseconds.
    const BYTE_NANOSECONDS: u64 = 32_000;

    /// Data bytes of each sector of the test disks.
    const SECTOR_BYTES: u64 = 256;

    /// MB8877 status bit of a drive without a present disk.
    const STATUS_NOT_READY: u8 = 0x80;

    /// MB8877 status bit of a running command.
    const STATUS_BUSY: u8 = 0x01;

    /// MB8877 status bit of a write to a protected disk.
    const STATUS_WRITE_PROTECT: u8 = 0x40;

    /// MB8877 command byte of SEEK at the fastest step rate.
    const COMMAND_SEEK: u8 = 0x10;

    /// MB8877 command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// MB8877 command byte of WRITE SECTOR.
    const COMMAND_WRITE_SECTOR: u8 = 0xA0;

    /// MB8877 command byte of WRITE TRACK.
    const COMMAND_WRITE_TRACK: u8 = 0xF0;

    /// `0xFD1D` value that selects drive 0 with the motor on.
    const SELECT_DRIVE_0: u8 = MOTOR_ON_BIT;

    /// `0xFD1D` value that selects drive 1 with the motor on.
    const SELECT_DRIVE_1: u8 = MOTOR_ON_BIT | 0x01;

    /// `0xFD93` value that enables the MMR and slows the main clock.
    const MMR_ENABLE: u8 = 0x80;

    /// Address of the interrupt status register.
    const IRQ_STATUS: u16 = 0xFD03;

    /// `0xFD03` active-low bit of a pending controller interrupt.
    const IRQ_STATUS_EXTERNAL: u8 = 0x08;

    /// Every machine with its drives.
    const MODELS: [Fm7Model; 2] = [Fm7Model::Fm7, Fm7Model::Fm77Av];

    /// Builds a bus without a disk.
    fn new_bus(model: Fm7Model) -> Fm7Bus {
        Fm7Bus::new(model, BootMode::Dos, JoystickPortDevice::Joystick, 48_000)
    }

    /// Builds a 2D disk whose track 0 holds the given 256-byte sectors with the
    /// records from 1 on.
    fn track_image(contents: &[Vec<u8>], write_protected: bool) -> FloppyImage {
        let sectors = (1..)
            .zip(contents)
            .map(|(record, data)| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code: 1,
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
            write_protected,
            D88MediaType::Disk2D,
            vec![Some(sectors)],
        ))
    }

    /// Builds a 2D disk whose single 256-byte sector on track 0 holds `fill`.
    fn filled_image(fill: u8) -> FloppyImage {
        track_image(&[vec![fill; 256]], false)
    }

    /// Builds a bus with a disk in drive 0 that turns at full speed.
    fn bus_with_turning_disk(model: Fm7Model, image: FloppyImage) -> Fm7Bus {
        let mut bus = new_bus(model);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        bus.fdc_write(PORT_FDC_DRIVE_MOTOR, SELECT_DRIVE_0);
        let full_speed = cycles(&bus, drive_model(model).spin_up_nanoseconds);
        advance_to(&mut bus, full_speed);
        bus
    }

    /// Mounts a disk at power-on, starts the motor and swaps the disk in place
    /// at [`SWAP_CYCLE`]. Returns the bus and the arrival cycle.
    fn swap_disk() -> (Fm7Bus, u64) {
        let mut bus = new_bus(Fm7Model::Fm7);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.fdc_write(PORT_FDC_DRIVE_MOTOR, SELECT_DRIVE_0);
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy_backed(0, filled_image(0xAA), common::MediaBacking::Ram);
        let arrival = SWAP_CYCLE
            + floppy_drive::insert_delay_cycles(
                u64::from(bus.cpu_clock_hz()),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Returns the armed cycle of an event.
    fn event_cycle(bus: &Fm7Bus, event: EventFm7) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[event as usize]
    }

    /// Returns the machine cycles of a time at the main clock in effect.
    fn cycles(bus: &Fm7Bus, nanoseconds: u64) -> u64 {
        nanoseconds * u64::from(bus.cpu_clock_hz()) / 1_000_000_000
    }

    /// Runs the scheduled events up to `cycle`.
    fn advance_to(bus: &mut Fm7Bus, cycle: u64) {
        while let Some(event_cycle) = bus.next_event_cycle().filter(|&event| event <= cycle) {
            bus.set_current_cycle(event_cycle.max(bus.current_cycle));
            bus.process_events();
        }
        bus.set_current_cycle(cycle);
    }

    /// Runs the machine to the next data request of the running command.
    /// Returns `false` when the command ends first.
    fn run_to_data_request(bus: &mut Fm7Bus) -> bool {
        let limit = bus.current_cycle + cycles(bus, 3_000_000_000);
        while bus.fdc_read(PORT_FDC_DRQ_IRQ) & DRQ_STATUS_BIT == 0 {
            if bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_BUSY == 0 {
                return false;
            }
            let cycle = [bus.fdc.next_drq_cycle(), bus.next_event_cycle()]
                .into_iter()
                .flatten()
                .min()
                .expect("the scanline is scheduled");
            assert!(cycle < limit, "the command never ends");
            advance_to(bus, cycle);
        }
        true
    }

    /// Reads the bytes of the running command up to its end.
    fn read_transfer(bus: &mut Fm7Bus) -> Vec<u8> {
        let mut data = Vec::new();
        while run_to_data_request(bus) {
            data.push(bus.fdc_read(PORT_FDC_DATA));
        }
        data
    }

    /// Writes the bytes of the running command up to its end. Zeros follow the
    /// last byte of `data`. Returns the count of the requested bytes.
    fn write_transfer(bus: &mut Fm7Bus, data: &[u8]) -> usize {
        let mut count = 0;
        while run_to_data_request(bus) {
            bus.fdc_write(PORT_FDC_DATA, data.get(count).copied().unwrap_or(0));
            count += 1;
        }
        count
    }

    /// Starts READ SECTOR on the selected drive.
    fn start_sector_read(bus: &mut Fm7Bus, record: u8) {
        bus.fdc_write(PORT_FDC_SECTOR, record);
        bus.fdc_write(PORT_FDC_STATUS_COMMAND, COMMAND_READ_SECTOR);
    }

    /// Reads a sector of the selected drive. The data is empty when the command
    /// transfers none.
    fn read_sector(bus: &mut Fm7Bus, record: u8) -> Vec<u8> {
        start_sector_read(bus, record);
        read_transfer(bus)
    }

    /// Asserts that the selected drive reads not ready and transfers no data.
    fn assert_drive_not_ready(bus: &mut Fm7Bus) {
        assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert!(read_sector(bus, 1).is_empty());
        assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut Fm7Bus, arrival: u64) {
        advance_to(bus, arrival - 1);
        assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);

        advance_to(bus, arrival);
        assert_eq!(event_cycle(bus, EventFm7::FloppyArrival), None);
        assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_sector(bus, 1), vec![0xAA; 256]);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(event_cycle(&bus, EventFm7::FloppyArrival), Some(arrival));
        assert_drive_not_ready(&mut bus);
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(filled_image(0xAA).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert_eq!(event_cycle(&bus, EventFm7::FloppyArrival), None);

        advance_to(&mut bus, arrival);
        assert_drive_not_ready(&mut bus);
        assert_eq!(bus.floppy_image_bytes(0), None);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventFm7::FloppyArrival as usize] = None;
        advance_to(&mut bus, arrival);
        assert_eq!(event_cycle(&bus, EventFm7::FloppyArrival), None);

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(event_cycle(&bus, EventFm7::FloppyArrival), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn guest_sector_read_records_floppy_activity_until_taken() {
        let mut bus = bus_with_turning_disk(Fm7Model::Fm7, filled_image(0xA5));
        start_sector_read(&mut bus, 1);
        assert!(bus.take_drive_activity().is_idle());

        assert!(run_to_data_request(&mut bus));
        assert_eq!(
            bus.take_drive_activity(),
            common::DriveActivity {
                floppy: true,
                ..common::DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn a_sector_passes_the_head_once_per_revolution_at_every_main_clock() {
        for (model, mmr_control) in [
            (Fm7Model::Fm7, 0),
            (Fm7Model::Fm77Av, 0),
            (Fm7Model::Fm77Av, MMR_ENABLE),
        ] {
            let mut bus = bus_with_turning_disk(model, filled_image(0xA5));
            bus.write_mmr_control(mmr_control);
            let mut request_cycles = Vec::new();
            for _ in 0..2 {
                start_sector_read(&mut bus, 1);
                while run_to_data_request(&mut bus) {
                    request_cycles.push(bus.current_cycle);
                    bus.fdc_read(PORT_FDC_DATA);
                }
            }
            assert_eq!(request_cycles.len() as u64, 2 * SECTOR_BYTES);
            let sector = request_cycles[255] - request_cycles[0];
            let revolution = request_cycles[256] - request_cycles[0];
            let sector_time = (SECTOR_BYTES - 1) * BYTE_NANOSECONDS;
            assert!(sector.abs_diff(cycles(&bus, sector_time)) <= 1);
            assert!(revolution.abs_diff(cycles(&bus, REVOLUTION_NANOSECONDS)) <= 1);
        }
    }

    #[test]
    fn a_clock_change_during_a_transfer_keeps_the_speed_of_the_disk() {
        let mut bus = bus_with_turning_disk(Fm7Model::Fm77Av, filled_image(0xA5));
        bus.write_mmr_control(MMR_ENABLE);
        start_sector_read(&mut bus, 1);
        assert!(run_to_data_request(&mut bus));
        let slow_start = bus.current_cycle;
        for _ in 0..100 {
            assert!(run_to_data_request(&mut bus));
            bus.fdc_read(PORT_FDC_DATA);
        }
        let slow_cycles = bus.current_cycle - slow_start;
        assert!(slow_cycles.abs_diff(cycles(&bus, 99 * BYTE_NANOSECONDS)) <= 1);

        bus.write_mmr_control(0);
        let next_byte = bus.current_cycle + cycles(&bus, BYTE_NANOSECONDS);
        assert!(run_to_data_request(&mut bus));
        assert!(bus.current_cycle.abs_diff(next_byte) <= 2);
        let lost_data = event_cycle(&bus, EventFm7::FdcSeekComplete).expect("the byte has an end");
        let period = cycles(&bus, BYTE_NANOSECONDS);
        assert!(lost_data.abs_diff(bus.current_cycle + period) <= 1);
        assert_eq!(read_transfer(&mut bus).len(), 156);
        assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND), 0);
    }

    #[test]
    fn a_clock_change_adapts_the_arrival_of_a_disk() {
        let mut bus = bus_with_turning_disk(Fm7Model::Fm77Av, filled_image(0x55));
        bus.insert_floppy_backed(0, filled_image(0xAA), common::MediaBacking::Ram);
        let half = cycles(&bus, REVOLUTION_NANOSECONDS * 3 / 2);
        let change = bus.current_cycle + half;
        advance_to(&mut bus, change);
        bus.write_mmr_control(MMR_ENABLE);
        let arrival = event_cycle(&bus, EventFm7::FloppyArrival).expect("the disk arrives");
        let expected = change + cycles(&bus, REVOLUTION_NANOSECONDS * 3 / 2);
        assert!(arrival.abs_diff(expected) <= 2);
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn a_restored_state_continues_a_transfer_at_the_slow_clock() {
        let mut bus = bus_with_turning_disk(Fm7Model::Fm77Av, filled_image(0xA5));
        bus.write_mmr_control(MMR_ENABLE);
        start_sector_read(&mut bus, 1);
        assert!(run_to_data_request(&mut bus));
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let scheduler = bus.scheduler.capture_state();
        assert_eq!(read_transfer(&mut bus), vec![0xA5; 256]);
        let end = bus.current_cycle;

        bus.write_mmr_control(0);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(
            bus.scheduler.capture_state().fire_cycles,
            scheduler.fire_cycles
        );
        assert_eq!(read_transfer(&mut bus), vec![0xA5; 256]);
        assert_eq!(bus.current_cycle, end);
    }

    #[test]
    fn a_seek_steps_at_the_rates_of_the_1_mhz_clock() {
        for (rate, period) in [(0, 6), (1, 12), (2, 20), (3, 30)] {
            let mut bus = bus_with_turning_disk(Fm7Model::Fm77Av, filled_image(0xA5));
            let start = bus.current_cycle;
            bus.fdc_write(PORT_FDC_DATA, 3);
            bus.fdc_write(PORT_FDC_STATUS_COMMAND, COMMAND_SEEK | rate);
            let steps = cycles(&bus, 3 * period * 1_000_000);
            advance_to(&mut bus, start + steps);
            assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_BUSY, 0);
            let setup = cycles(&bus, 30_000);
            advance_to(&mut bus, start + steps + setup);
            assert_ne!(bus.fdc_read(PORT_FDC_DRQ_IRQ) & IRQ_STATUS_BIT, 0);
            assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_BUSY, 0);
            assert_eq!(bus.fdc_read(PORT_FDC_TRACK), 3);
        }
    }

    #[test]
    fn guest_writes_one_sector_of_the_disk_in_drive_1() {
        let original = [vec![0x11; 256], vec![0x22; 256], vec![0x33; 256]];
        let written: Vec<u8> = (0..=255).collect();
        for model in MODELS {
            let mut bus = bus_with_turning_disk(model, track_image(&original, false));
            bus.insert_floppy_backed(1, track_image(&original, false), common::MediaBacking::Ram);
            let arrival = event_cycle(&bus, EventFm7::FloppyArrival).expect("the disk arrives");
            advance_to(&mut bus, arrival);
            bus.fdc_write(PORT_FDC_DRIVE_MOTOR, SELECT_DRIVE_1);
            bus.fdc_write(PORT_FDC_SECTOR, 2);
            bus.fdc_write(PORT_FDC_STATUS_COMMAND, COMMAND_WRITE_SECTOR);

            assert_eq!(write_transfer(&mut bus, &written), written.len());
            assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND), 0);
            assert_eq!(read_sector(&mut bus, 2), written);
            assert_eq!(read_sector(&mut bus, 3), original[2]);
            assert_eq!(
                bus.floppy_image_bytes(0),
                Some(track_image(&original, false).to_bytes())
            );
        }
    }

    #[test]
    fn guest_formats_a_track_and_reads_its_last_sector() {
        let mut stream = vec![0x4E; 80];
        for record in 1..=16 {
            stream.extend([0x00; 12]);
            stream.extend([0xF5, 0xF5, 0xF5, 0xFE, 0, 0, record, 1, 0xF7]);
            stream.extend([0x4E; 22]);
            stream.extend([0x00; 12]);
            stream.extend([0xF5, 0xF5, 0xF5, 0xFB]);
            stream.extend([record; 256]);
            stream.push(0xF7);
            stream.extend([0x4E; 54]);
        }
        for model in MODELS {
            let mut bus = bus_with_turning_disk(model, filled_image(0xA5));
            bus.fdc_write(PORT_FDC_STATUS_COMMAND, COMMAND_WRITE_TRACK);
            assert_eq!(write_transfer(&mut bus, &stream), 6250);
            assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND), 0);
            assert_eq!(read_sector(&mut bus, 16), vec![16; 256]);
        }
    }

    #[test]
    fn a_waiting_sector_read_continues_on_the_swapped_disk() {
        let mut bus = bus_with_turning_disk(Fm7Model::Fm7, filled_image(0x55));
        start_sector_read(&mut bus, 1);
        let swap = bus.current_cycle + cycles(&bus, 20_000_000);
        advance_to(&mut bus, swap);
        bus.eject_floppy(0);
        assert_eq!(event_cycle(&bus, EventFm7::FdcSeekComplete), None);
        bus.insert_floppy_backed(0, filled_image(0xAA), common::MediaBacking::Ram);
        assert_eq!(read_transfer(&mut bus), vec![0xAA; 256]);
    }

    #[test]
    fn a_waiting_write_ends_with_an_interrupt_on_a_protected_disk() {
        let mut bus = bus_with_turning_disk(Fm7Model::Fm7, filled_image(0x55));
        bus.fdc_write(PORT_FDC_SECTOR, 9);
        bus.fdc_write(PORT_FDC_STATUS_COMMAND, COMMAND_WRITE_SECTOR);
        let swap = bus.current_cycle + cycles(&bus, 20_000_000);
        advance_to(&mut bus, swap);
        let protected = track_image(&[vec![0xAA; 256]], true);
        bus.insert_floppy_backed(0, protected, common::MediaBacking::Ram);
        let arrival = event_cycle(&bus, EventFm7::FloppyArrival).expect("the disk arrives");
        advance_to(&mut bus, arrival);
        assert_eq!(bus.read_byte(IRQ_STATUS).0 & IRQ_STATUS_EXTERNAL, 0);
        let status = bus.fdc_read(PORT_FDC_STATUS_COMMAND);
        assert_eq!(
            status & (STATUS_WRITE_PROTECT | STATUS_BUSY),
            STATUS_WRITE_PROTECT
        );
    }

    #[test]
    fn a_register_write_schedules_the_running_search_again() {
        let contents = [vec![0x11; 256], vec![0x22; 256]];
        let mut bus = bus_with_turning_disk(Fm7Model::Fm7, track_image(&contents, false));
        start_sector_read(&mut bus, 9);
        let searching = bus.current_cycle + cycles(&bus, 20_000_000);
        advance_to(&mut bus, searching);
        let search_end = event_cycle(&bus, EventFm7::FdcSeekComplete);
        bus.fdc_write(PORT_FDC_SECTOR, 2);
        assert!(event_cycle(&bus, EventFm7::FdcSeekComplete) < search_end);
        assert_eq!(read_transfer(&mut bus), contents[1]);
    }

    #[test]
    fn the_drive_reads_ready_until_its_disk_stops() {
        for model in MODELS {
            let mut bus = bus_with_turning_disk(model, filled_image(0xA5));
            bus.fdc_write(PORT_FDC_DRIVE_MOTOR, 0);
            assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
            let coast_down = cycles(&bus, drive_model(model).coast_down_nanoseconds);
            let stopped = bus.current_cycle + coast_down + 1;
            advance_to(&mut bus, stopped);
            assert_drive_not_ready(&mut bus);
            bus.fdc_write(PORT_FDC_DRIVE_MOTOR, SELECT_DRIVE_0);
            assert_eq!(read_sector(&mut bus, 1), vec![0xA5; 256]);
        }
    }
}
