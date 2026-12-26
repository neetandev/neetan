//! Floppy drives of the FM Towns: the drive registers, inserts, ejects and the
//! arrival of a disk inserted while the machine runs.
//!
//! The drives follow the physical model of a 3.5-inch 3-mode drive. They turn
//! 2HD disks at 360 rpm and 2DD disks at 300 rpm. The FM Towns II MX also has
//! the 1.44 MB mode at 300 rpm. After a motor start and after a speed change
//! the drive withholds the index and the read data. FREADY of port `0x208` and
//! NOT READY of the MB8877 report the drive ready at the end of this time.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. The
//! MB8877 status and the drive status port `0x208` report no disk until the
//! arrival. A removal and a runtime arrival latch DSKCHG. Each presence change
//! drops the DOS caches of the drive.

use common::TraceSink;
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive,
    floppy_presence::PresenceEdges,
};

use super::TownsBus;
use crate::scheduler::EventTowns;

/// Number of drive selects of the MB8877 drive-select register.
const FDC_DRIVE_COUNT: usize = 4;

/// Spindle speed of the 3-mode drive in revolutions per minute. The drive
/// spins at 360 rpm in its 1.2 MB 2HD mode, the mode of the FM Towns system
/// disks.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 360;

/// Drive status bits FDDV2 to FDDV0 of a 3-mode drive.
const DRIVE_TYPE_THREE_MODE: u8 = 0x0C;

/// Drive status bits FDDV2 to FDDV0 without an external drive. The inputs are
/// assumed to read one.
const DRIVE_TYPE_NO_EXTERNAL_DRIVE: u8 = 0x1C;

/// Drive status bit FD2 of a machine with two internal drives.
const DRIVE_STATUS_TWO_DRIVES: u8 = 0x80;

/// Number of internal floppy drives.
const INTERNAL_DRIVE_COUNT: usize = 2;

/// Drive identification register of a machine that identifies its internal
/// drives: FDDVEXT is zero.
const DRIVE_IDENTIFICATION_INTERNAL: u8 = 0x7F;

/// Drive identification register of a machine that identifies only external
/// drives.
const DRIVE_IDENTIFICATION_EXTERNAL: u8 = 0xFF;

/// Drive select bit MODE-B, which exists with the 1.44 MB mode only.
const DRIVE_SELECT_MODE_B: u8 = 0x80;

impl<T: TraceSink> TownsBus<T> {
    /// Reads the drive status register at port `0x208`.
    pub(super) fn read_drive_status(&self) -> u8 {
        let identifies_drive =
            self.model.three_mode_floppy_drives() && self.fdc.drive_number() < INTERNAL_DRIVE_COUNT;
        let drive_type = if identifies_drive {
            DRIVE_TYPE_THREE_MODE
        } else {
            DRIVE_TYPE_NO_EXTERNAL_DRIVE
        };
        self.fdc.read_drive_status(self.current_cycle) | drive_type | DRIVE_STATUS_TWO_DRIVES
    }

    /// Reads the drive identification register at port `0x20D`.
    pub(super) fn read_drive_identification(&self) -> u8 {
        if self.model.three_mode_floppy_drives() {
            DRIVE_IDENTIFICATION_INTERNAL
        } else {
            DRIVE_IDENTIFICATION_EXTERNAL
        }
    }

    /// Writes the drive select register at port `0x20C`.
    pub(super) fn write_drive_select(&mut self, value: u8) {
        let value = if self.model.three_mode_floppy_drives() {
            value
        } else {
            value & !DRIVE_SELECT_MODE_B
        };
        self.fdc.write_drive_select(value, self.current_cycle);
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first. A disk inserted
    /// while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A disk mounted at
    /// power-on is present at once.
    pub(crate) fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy into `drive`, with the arrival of
    /// [`Self::insert_floppy_backed`].
    pub(crate) fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.clocks.cpu_clock_hz),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        let edges = self
            .fdc
            .insert(drive, mounted, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub(crate) fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.fdc.mounted_image(drive)
    }

    /// Returns whether the disk in `drive` is present. A disk on its way is
    /// absent.
    pub fn floppy_present(&self, drive: usize) -> bool {
        self.fdc.drive_has_media(drive)
    }

    /// Ejects a drive's floppy, flushing it. A disk on its way never arrives.
    pub(crate) fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes a drive's floppy out without a flush. A disk on its way never
    /// arrives.
    pub(crate) fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let (mounted, edges) = self.fdc.take(drive);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(super) fn on_floppy_arrival(&mut self) {
        let edges = self.fdc.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.fdc.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventTowns::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventTowns::FloppyArrival),
        }
        self.update_next_event_cycle();
    }

    /// Drops the DOS caches of every drive whose disk left or arrived. Takes the
    /// interrupt line and the next task of the FDC, whose running command follows
    /// the disk.
    fn signal_floppy_presence_edges(&mut self, edges: PresenceEdges) {
        for drive in 0..FDC_DRIVE_COUNT {
            if edges.removed(drive) || edges.arrived(drive) {
                self.invalidate_dos_floppy(drive);
            }
        }
        self.refresh_fdc_irq();
        self.reschedule_fdc();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use common::Bus;
    use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};

    use super::{super::IRQ_FDC, FLOPPY_REVOLUTIONS_PER_MINUTE, TownsBus};
    use crate::{
        TownsModel,
        bus::bios::tests::{hle_bus, hle_bus_of},
        scheduler::EventTowns,
    };

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// MB8877 status and command register port.
    const FDC_STATUS_PORT: u16 = 0x0200;

    /// MB8877 track register port.
    const FDC_TRACK_PORT: u16 = 0x0202;

    /// MB8877 sector register port.
    const FDC_SECTOR_PORT: u16 = 0x0204;

    /// MB8877 data register port.
    const FDC_DATA_PORT: u16 = 0x0206;

    /// Drive status and control port.
    const FDC_DRIVE_STATUS_PORT: u16 = 0x0208;

    /// Drive select port.
    const FDC_DRIVE_SELECT_PORT: u16 = 0x020C;

    /// Drive identification port.
    const FDC_DRIVE_IDENTIFICATION_PORT: u16 = 0x020D;

    /// Drive control value with the motor on, MFM and the interrupt enabled.
    const DRIVE_CONTROL_MOTOR: u8 = 0x13;

    /// Drive control bit of the 1 MHz controller clock.
    const DRIVE_CONTROL_CLOCK_1_MHZ: u8 = 0x20;

    /// Drive select value of drive 0.
    const SELECT_DRIVE_0: u8 = 0x01;

    /// Drive select value of drive 1.
    const SELECT_DRIVE_1: u8 = 0x02;

    /// Drive select bit of the 360 rpm mode.
    const SELECT_HISPD: u8 = 0x40;

    /// Drive select bits of the 1.44 MB mode.
    const SELECT_HIGH_CAPACITY: u8 = 0xC0;

    /// MB8877 status bit of a drive that is not ready.
    const STATUS_NOT_READY: u8 = 0x80;

    /// MB8877 status bit of a write to a protected disk.
    const STATUS_WRITE_PROTECT: u8 = 0x40;

    /// MB8877 status bit of an unsuccessful search.
    const STATUS_RECORD_NOT_FOUND: u8 = 0x10;

    /// MB8877 status bit of a running command.
    const STATUS_BUSY: u8 = 0x01;

    /// MB8877 command byte of SEEK at the fastest step rate.
    const COMMAND_SEEK: u8 = 0x10;

    /// MB8877 command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// MB8877 command byte of WRITE SECTOR.
    const COMMAND_WRITE_SECTOR: u8 = 0xA0;

    /// MB8877 command byte of WRITE TRACK.
    const COMMAND_WRITE_TRACK: u8 = 0xF0;

    /// Drive status bit of a latched disk change.
    const DRIVE_STATUS_DISK_CHANGED: u8 = 0x01;

    /// Drive status bit of a ready drive.
    const DRIVE_STATUS_READY: u8 = 0x02;

    /// Memory address of the DMA transfers.
    const DMA_ADDRESS: u32 = 0x1_0000;

    /// uPD71071 mode of a transfer from the disk to the memory.
    const DMA_MODE_DISK_READ: u8 = 0x44;

    /// uPD71071 mode of a transfer from the memory to the disk.
    const DMA_MODE_DISK_WRITE: u8 = 0x48;

    /// Time from a motor start or a speed change to the ready drive in
    /// nanoseconds.
    const READY_NANOSECONDS: u64 = 484_200_000;

    /// Longest time of a command in nanoseconds.
    const COMMAND_LIMIT_NANOSECONDS: u64 = 3_000_000_000;

    /// Every machine with a floppy drive.
    const MODELS: [TownsModel; 3] = [
        TownsModel::FmTowns,
        TownsModel::FmTownsIICx,
        TownsModel::FmTownsIIMx,
    ];

    /// Track format of a disk with the register values that read it.
    struct TrackFormat {
        media_type: D88MediaType,
        sectors: u8,
        size_code: u8,
        gap3: usize,
        select: u8,
        control: u8,
        revolution_nanoseconds: u64,
        byte_nanoseconds: u64,
    }

    impl TrackFormat {
        /// Returns the bytes of a sector.
        fn sector_bytes(&self) -> usize {
            128 << self.size_code
        }

        /// Builds a disk of one track whose sectors hold `fill`.
        fn disk(&self, fill: u8, write_protected: bool) -> FloppyImage {
            let sectors = (1..=self.sectors)
                .map(|record| D88Sector {
                    cylinder: 0,
                    head: 0,
                    record,
                    size_code: self.size_code,
                    sector_count: u16::from(self.sectors),
                    mfm_flag: 0x00,
                    deleted: 0x00,
                    status: 0x00,
                    reserved: [0; 5],
                    data: vec![fill; self.sector_bytes()],
                    source_offset: None,
                })
                .collect();
            FloppyImage::from_d88(D88Disk::from_tracks(
                String::new(),
                write_protected,
                self.media_type,
                vec![Some(sectors)],
            ))
        }

        /// Builds the bytes of a Write Track command. Each sector holds its
        /// record number.
        fn write_track_stream(&self) -> Vec<u8> {
            let mut stream = vec![0x4E; 80];
            for record in 1..=self.sectors {
                stream.extend([0x00; 12]);
                stream.extend([0xF5, 0xF5, 0xF5, 0xFE, 0, 0, record, self.size_code, 0xF7]);
                stream.extend([0x4E; 22]);
                stream.extend([0x00; 12]);
                stream.extend([0xF5, 0xF5, 0xF5, 0xFB]);
                stream.extend(vec![record; self.sector_bytes()]);
                stream.push(0xF7);
                stream.extend(vec![0x4E; self.gap3]);
            }
            stream.resize(13_000, 0x4E);
            stream
        }
    }

    /// 1.23 MB format at 360 rpm.
    const FORMAT_2HD: TrackFormat = TrackFormat {
        media_type: D88MediaType::Disk2HD,
        sectors: 8,
        size_code: 3,
        gap3: 116,
        select: SELECT_HISPD,
        control: DRIVE_CONTROL_MOTOR,
        revolution_nanoseconds: 166_666_000,
        byte_nanoseconds: 16_000,
    };

    /// 720 KB format at 300 rpm.
    const FORMAT_2DD: TrackFormat = TrackFormat {
        media_type: D88MediaType::Disk2DD,
        sectors: 9,
        size_code: 2,
        gap3: 80,
        select: 0,
        control: DRIVE_CONTROL_MOTOR | DRIVE_CONTROL_CLOCK_1_MHZ,
        revolution_nanoseconds: 200_000_000,
        byte_nanoseconds: 32_000,
    };

    /// 1.44 MB format at 300 rpm.
    const FORMAT_HIGH_CAPACITY: TrackFormat = TrackFormat {
        media_type: D88MediaType::Disk2HD,
        sectors: 18,
        size_code: 2,
        gap3: 84,
        select: SELECT_HIGH_CAPACITY,
        control: DRIVE_CONTROL_MOTOR,
        revolution_nanoseconds: 200_000_000,
        byte_nanoseconds: 16_000,
    };

    /// Returns the machine cycles of a time.
    fn cycles(bus: &TownsBus, nanoseconds: u64) -> u64 {
        nanoseconds * u64::from(bus.clocks.cpu_clock_hz) / 1_000_000_000
    }

    /// Runs the scheduled events up to `cycle`.
    pub(in crate::bus) fn advance_to(bus: &mut TownsBus, cycle: u64) {
        while bus.next_event_cycle <= cycle {
            let event_cycle = bus.next_event_cycle.max(bus.current_cycle);
            bus.set_current_cycle(event_cycle);
        }
        bus.set_current_cycle(cycle);
    }

    /// Runs the scheduled events for a time.
    fn advance_by(bus: &mut TownsBus, nanoseconds: u64) {
        let end = bus.current_cycle + cycles(bus, nanoseconds);
        advance_to(bus, end);
    }

    /// Selects drive 0 in the mode of a format and starts its motor.
    fn start_drive(bus: &mut TownsBus, format: &TrackFormat) {
        bus.io_write_byte(FDC_DRIVE_SELECT_PORT, format.select);
        bus.io_write_byte(FDC_DRIVE_SELECT_PORT, format.select | SELECT_DRIVE_0);
        bus.io_write_byte(FDC_DRIVE_STATUS_PORT, format.control);
    }

    /// Builds a bus with a ready disk in drive 0.
    fn bus_with_ready_disk(
        model: TownsModel,
        format: &TrackFormat,
        image: FloppyImage,
    ) -> TownsBus {
        let mut bus = hle_bus_of(model);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        start_drive(&mut bus, format);
        advance_by(&mut bus, READY_NANOSECONDS + 1_000);
        assert!(drive_ready(&mut bus));
        bus
    }

    /// Returns the ready bit of the drive status. The MB8877 status reports the
    /// same.
    fn drive_ready(bus: &mut TownsBus) -> bool {
        let ready = bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_READY != 0;
        let not_ready = bus.io_read_byte(FDC_STATUS_PORT) & STATUS_NOT_READY != 0;
        assert_eq!(ready, !not_ready);
        ready
    }

    /// Programs DMA channel 0 for a floppy transfer.
    fn program_dma(bus: &mut TownsBus, mode: u8, length: usize) {
        let count = (length - 1) as u16;
        bus.io_write_byte(0x00A1, 0);
        for (port, value) in (0x00A2..).zip(count.to_le_bytes()) {
            bus.io_write_byte(port, value);
        }
        for (port, value) in (0x00A4..).zip(DMA_ADDRESS.to_le_bytes()) {
            bus.io_write_byte(port, value);
        }
        bus.io_write_byte(0x00AA, mode);
        bus.io_write_byte(0x00AF, 0x0E);
    }

    /// Returns whether the PIC holds the request of the FDC.
    fn interrupt_requested(bus: &TownsBus) -> bool {
        bus.pic.chips[0].irr & (1 << IRQ_FDC) != 0
    }

    /// Runs the machine to the interrupt of the running command. Returns the
    /// MB8877 status.
    fn finish_command(bus: &mut TownsBus) -> u8 {
        let limit = bus.current_cycle + cycles(bus, COMMAND_LIMIT_NANOSECONDS);
        while !interrupt_requested(bus) {
            assert!(bus.next_event_cycle < limit, "the command never ends");
            let cycle = bus.next_event_cycle.max(bus.current_cycle);
            bus.set_current_cycle(cycle);
        }
        bus.io_read_byte(FDC_STATUS_PORT)
    }

    /// Starts READ SECTOR over DMA.
    fn start_sector_read(bus: &mut TownsBus, format: &TrackFormat, record: u8) {
        for offset in 0..format.sector_bytes() as u32 {
            bus.memory.write_byte(DMA_ADDRESS + offset, 0);
        }
        program_dma(bus, DMA_MODE_DISK_READ, format.sector_bytes());
        bus.io_write_byte(FDC_SECTOR_PORT, record);
        bus.io_write_byte(FDC_STATUS_PORT, COMMAND_READ_SECTOR);
    }

    /// Ends READ SECTOR and returns the MB8877 status and the memory of the
    /// transfer.
    fn finish_sector_read(bus: &mut TownsBus, format: &TrackFormat) -> (u8, Vec<u8>) {
        let status = finish_command(bus);
        let data = (0..format.sector_bytes() as u32)
            .map(|offset| bus.memory.read_byte(DMA_ADDRESS + offset))
            .collect();
        (status, data)
    }

    /// Reads a sector over DMA. Returns the MB8877 status and the memory of the
    /// transfer.
    fn read_sector(bus: &mut TownsBus, format: &TrackFormat, record: u8) -> (u8, Vec<u8>) {
        start_sector_read(bus, format, record);
        finish_sector_read(bus, format)
    }

    /// Runs a write command over DMA and returns the MB8877 status.
    fn write_over_dma(bus: &mut TownsBus, command: u8, data: &[u8]) -> u8 {
        for (address, &byte) in (DMA_ADDRESS..).zip(data) {
            bus.memory.write_byte(address, byte);
        }
        program_dma(bus, DMA_MODE_DISK_WRITE, data.len());
        bus.io_write_byte(FDC_STATUS_PORT, command);
        finish_command(bus)
    }

    /// Mounts a disk at power-on, selects drive 0 with the motor on and swaps
    /// the disk in place at [`SWAP_CYCLE`]. Returns the bus and the arrival
    /// cycle.
    fn swap_disk() -> (TownsBus, u64) {
        let mut bus = hle_bus();
        let image = FORMAT_2HD.disk(0x55, false);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        start_drive(&mut bus, &FORMAT_2HD);
        assert_eq!(
            bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_DISK_CHANGED,
            0
        );
        bus.set_current_cycle(SWAP_CYCLE);
        let image = FORMAT_2HD.disk(0xAA, false);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        let arrival = SWAP_CYCLE
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.clocks.cpu_clock_hz),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Returns the armed cycle of an event.
    fn event_cycle(bus: &TownsBus, event: EventTowns) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[event as usize]
    }

    /// Asserts that drive 0 reports no present disk.
    fn assert_drive_empty(bus: &mut TownsBus) {
        assert!(!drive_ready(bus));
        assert!(!bus.floppy_present(0));
        assert!(bus.fdc.read_sector_direct(0, 0, 0, 1).is_none());
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut TownsBus, arrival: u64) {
        advance_to(bus, arrival - 1);
        assert_drive_empty(bus);

        advance_to(bus, arrival);
        assert_eq!(event_cycle(bus, EventTowns::FloppyArrival), None);
        assert!(drive_ready(bus));
        assert!(bus.floppy_present(0));
        let (status, data) = read_sector(bus, &FORMAT_2HD, 1);
        assert_eq!(status, 0);
        assert_eq!(data, vec![0xAA; 1024]);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(event_cycle(&bus, EventTowns::FloppyArrival), Some(arrival));
        assert_drive_empty(&mut bus);
        assert_ne!(
            bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_DISK_CHANGED,
            0,
            "the removal latches DSKCHG"
        );
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(FORMAT_2HD.disk(0xAA, false).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert_eq!(event_cycle(&bus, EventTowns::FloppyArrival), None);

        advance_to(&mut bus, arrival);
        assert_drive_empty(&mut bus);
        assert_eq!(bus.floppy_image_bytes(0), None);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventTowns::FloppyArrival as usize] = None;
        advance_to(&mut bus, arrival);
        assert!(bus.floppy_present(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(event_cycle(&bus, EventTowns::FloppyArrival), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn each_model_transfers_its_formats_over_dma() {
        for model in MODELS {
            let mut formats = vec![FORMAT_2HD, FORMAT_2DD];
            if model == TownsModel::FmTownsIIMx {
                formats.push(FORMAT_HIGH_CAPACITY);
            }
            for format in &formats {
                let mut bus = bus_with_ready_disk(model, format, format.disk(0xA5, false));
                let expected = vec![0xA5; format.sector_bytes()];
                assert_eq!(read_sector(&mut bus, format, 1), (0, expected.clone()));
                let first = bus.current_cycle;
                assert_eq!(read_sector(&mut bus, format, 1), (0, expected.clone()));
                let revolution = cycles(&bus, format.revolution_nanoseconds);
                assert!((bus.current_cycle - first).abs_diff(revolution) <= 2);

                let written = vec![0x3C; format.sector_bytes()];
                bus.io_write_byte(FDC_SECTOR_PORT, 2);
                assert_eq!(write_over_dma(&mut bus, COMMAND_WRITE_SECTOR, &written), 0);
                assert_eq!(read_sector(&mut bus, format, 2), (0, written));
                assert_eq!(read_sector(&mut bus, format, 3), (0, expected));

                let stream = format.write_track_stream();
                assert_eq!(write_over_dma(&mut bus, COMMAND_WRITE_TRACK, &stream), 0);
                for record in [1, format.sectors] {
                    let formatted = vec![record; format.sector_bytes()];
                    assert_eq!(read_sector(&mut bus, format, record), (0, formatted));
                }
            }
        }
    }

    #[test]
    fn the_data_arrives_at_the_rate_of_the_format() {
        for format in [FORMAT_2HD, FORMAT_2DD, FORMAT_HIGH_CAPACITY] {
            let image = format.disk(0xA5, false);
            let mut bus = bus_with_ready_disk(TownsModel::FmTownsIIMx, &format, image);
            read_sector(&mut bus, &format, 1);
            let first = bus.current_cycle;
            read_sector(&mut bus, &format, 2);
            let distance = bus.current_cycle - first;
            // The CRC, the gap 3 and the fields ahead of the data.
            let overhead = 2 + format.gap3 as u64 + 12 + 4 + 4 + 2 + 22 + 12 + 4;
            let bytes = format.sector_bytes() as u64 + overhead;
            let expected = cycles(&bus, bytes * format.byte_nanoseconds);
            assert!(distance.abs_diff(expected) <= cycles(&bus, 60 * format.byte_nanoseconds));
        }
    }

    #[test]
    fn only_the_mx_reads_the_high_capacity_format() {
        for model in MODELS {
            let format = FORMAT_HIGH_CAPACITY;
            let mut bus = bus_with_ready_disk(model, &format, format.disk(0xA5, false));
            let (status, _) = read_sector(&mut bus, &format, 1);
            let expected = match model {
                TownsModel::FmTowns | TownsModel::FmTownsIICx => STATUS_RECORD_NOT_FOUND,
                TownsModel::FmTownsIIMx => 0,
            };
            assert_eq!(status, expected, "{model}");
        }
    }

    #[test]
    fn the_drive_is_ready_after_a_motor_start_and_a_speed_change() {
        let mut bus = hle_bus();
        let image = FORMAT_2HD.disk(0xA5, false);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        start_drive(&mut bus, &FORMAT_2HD);
        for format in [&FORMAT_2HD, &FORMAT_HIGH_CAPACITY] {
            start_drive(&mut bus, format);
            advance_by(&mut bus, READY_NANOSECONDS - 1_000_000);
            assert!(!drive_ready(&mut bus));
            bus.io_write_byte(FDC_STATUS_PORT, COMMAND_READ_SECTOR);
            assert_ne!(finish_command(&mut bus) & STATUS_NOT_READY, 0);
            advance_by(&mut bus, 2_000_000);
            assert!(drive_ready(&mut bus));
        }

        start_drive(&mut bus, &FORMAT_HIGH_CAPACITY);
        assert!(drive_ready(&mut bus), "the selected speed stays");
        bus.io_write_byte(FDC_DRIVE_STATUS_PORT, 0);
        assert!(!drive_ready(&mut bus));
    }

    #[test]
    fn a_poll_of_another_drive_keeps_the_speed_and_the_signals() {
        let format = &FORMAT_2HD;
        for (model, polled_mode) in [
            (TownsModel::FmTowns, 0),
            (TownsModel::FmTownsIICx, 0),
            (TownsModel::FmTownsIIMx, 0),
            (TownsModel::FmTownsIIMx, SELECT_HIGH_CAPACITY),
        ] {
            let mut bus = bus_with_ready_disk(model, format, format.disk(0xA5, false));
            for value in [polled_mode, polled_mode | SELECT_DRIVE_1] {
                bus.io_write_byte(FDC_DRIVE_SELECT_PORT, value);
            }
            assert!(!drive_ready(&mut bus));
            start_drive(&mut bus, format);
            assert!(drive_ready(&mut bus));
            assert_eq!(read_sector(&mut bus, format, 1), (0, vec![0xA5; 1024]));
        }
    }

    #[test]
    fn the_drive_registers_identify_the_internal_drives_of_the_mx() {
        const DRIVE_TYPE_MASK: u8 = 0x9C;
        for (model, drive, drive_type, identification) in [
            (TownsModel::FmTowns, 0, 0x9C, 0xFF),
            (TownsModel::FmTownsIICx, 0, 0x9C, 0xFF),
            (TownsModel::FmTownsIIMx, 0, 0x8C, 0x7F),
            (TownsModel::FmTownsIIMx, 1, 0x8C, 0x7F),
            (TownsModel::FmTownsIIMx, 2, 0x9C, 0x7F),
        ] {
            let mut bus = hle_bus_of(model);
            bus.io_write_byte(FDC_DRIVE_SELECT_PORT, 1 << drive);
            let status = bus.io_read_byte(FDC_DRIVE_STATUS_PORT);
            assert_eq!(status & DRIVE_TYPE_MASK, drive_type);
            let value = bus.io_read_byte(FDC_DRIVE_IDENTIFICATION_PORT);
            assert_eq!(value, identification);
        }
    }

    #[test]
    fn a_seek_steps_at_the_rate_of_the_controller_clock() {
        for (clock, period) in [(0, 3_000_000), (DRIVE_CONTROL_CLOCK_1_MHZ, 6_000_000)] {
            let image = FORMAT_2DD.disk(0xA5, false);
            let mut bus = bus_with_ready_disk(TownsModel::FmTownsIICx, &FORMAT_2DD, image);
            bus.io_write_byte(FDC_DRIVE_STATUS_PORT, DRIVE_CONTROL_MOTOR | clock);
            let start = bus.current_cycle;
            bus.io_write_byte(FDC_DATA_PORT, 5);
            bus.io_write_byte(FDC_STATUS_PORT, COMMAND_SEEK);
            assert_eq!(finish_command(&mut bus) & STATUS_BUSY, 0);
            assert_eq!(bus.io_read_byte(FDC_TRACK_PORT), 5);
            let steps = cycles(&bus, 5 * period);
            assert!((bus.current_cycle - start).abs_diff(steps) <= cycles(&bus, 30_000));
        }
    }

    #[test]
    fn a_read_needs_the_controller_clock_of_the_disk() {
        let format = &FORMAT_2HD;
        let mut bus = bus_with_ready_disk(TownsModel::FmTowns, format, format.disk(0xA5, false));
        for (clock, expected) in [(DRIVE_CONTROL_CLOCK_1_MHZ, STATUS_RECORD_NOT_FOUND), (0, 0)] {
            bus.io_write_byte(FDC_DRIVE_STATUS_PORT, DRIVE_CONTROL_MOTOR | clock);
            assert_eq!(read_sector(&mut bus, format, 1).0, expected);
        }
    }

    #[test]
    fn a_waiting_sector_read_continues_on_the_swapped_disk() {
        let format = &FORMAT_2HD;
        let mut bus = bus_with_ready_disk(TownsModel::FmTowns, format, format.disk(0x55, false));
        start_sector_read(&mut bus, format, 1);
        advance_by(&mut bus, 100_000);
        bus.eject_floppy(0);
        assert_eq!(event_cycle(&bus, EventTowns::FdcTask), None);
        let image = format.disk(0xAA, false);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        assert_eq!(finish_sector_read(&mut bus, format), (0, vec![0xAA; 1024]));
    }

    #[test]
    fn a_waiting_write_ends_with_an_interrupt_on_a_protected_disk() {
        let format = &FORMAT_2HD;
        let mut bus = bus_with_ready_disk(TownsModel::FmTowns, format, format.disk(0x55, false));
        program_dma(&mut bus, DMA_MODE_DISK_WRITE, format.sector_bytes());
        bus.io_write_byte(FDC_SECTOR_PORT, 9);
        bus.io_write_byte(FDC_STATUS_PORT, COMMAND_WRITE_SECTOR);
        advance_by(&mut bus, 100_000);
        let image = format.disk(0xAA, true);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        let arrival = event_cycle(&bus, EventTowns::FloppyArrival).expect("the disk arrives");
        advance_to(&mut bus, arrival);
        assert!(interrupt_requested(&bus));
        assert_eq!(
            bus.io_read_byte(FDC_STATUS_PORT) & (STATUS_WRITE_PROTECT | STATUS_BUSY),
            STATUS_WRITE_PROTECT
        );
    }

    #[test]
    fn a_restored_state_continues_a_transfer() {
        let format = &FORMAT_HIGH_CAPACITY;
        let image = format.disk(0xA5, false);
        let mut bus = bus_with_ready_disk(TownsModel::FmTownsIIMx, format, image);
        start_sector_read(&mut bus, format, 1);
        advance_by(&mut bus, 100_000);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let expected = (0, vec![0xA5; 512]);
        assert_eq!(finish_sector_read(&mut bus, format), expected);
        let end = bus.current_cycle;

        start_drive(&mut bus, &FORMAT_2HD);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(finish_sector_read(&mut bus, format), expected);
        assert_eq!(bus.current_cycle, end);
    }
}
