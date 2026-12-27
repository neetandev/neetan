//! Disks in the floppy drives of the PC/AT: inserts, ejects, the arrival of a
//! disk inserted while the machine runs, and the CMOS drive types.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. Until
//! the arrival the FDC, the HLE BIOS and DSKCHG report an empty drive. A
//! removal and an arrival latch DSKCHG. The CMOS drive types follow the
//! mounted media, present or on its way.

use common::TraceSink;
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive,
    upd765a_fdc::at_disk_revolution_nanoseconds,
};

use crate::{
    bus::AtBus,
    cmos::{
        FLOPPY_TYPE_360K, FLOPPY_TYPE_720K, FLOPPY_TYPE_1200K, FLOPPY_TYPE_1440K, FLOPPY_TYPE_NONE,
        set_floppy_drive_types,
    },
    scheduler::EventAt,
};

/// Number of drive slots on the AT controller.
const FDC_DRIVE_COUNT: usize = 2;

/// Nanoseconds of one minute.
const NANOSECONDS_PER_MINUTE: u64 = 60_000_000_000;

impl<T: TraceSink> AtBus<T> {
    /// Mounts a floppy image into `drive` and refreshes the CMOS drive types.
    pub fn insert_floppy(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<std::path::PathBuf>,
    ) -> Result<(), String> {
        self.insert_floppy_backed(drive, image, path.into())
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first. A disk inserted
    /// while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions at the spindle
    /// speed of the disk. A disk mounted at power-on
    /// is present at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) -> Result<(), String> {
        self.check_floppy_drive(drive)?;
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
        Ok(())
    }

    /// Returns an error for a floppy drive the controller lacks.
    pub fn check_floppy_drive(&self, drive: usize) -> Result<(), String> {
        if drive >= FDC_DRIVE_COUNT {
            return Err(format!("AT floppy drive {drive} is not installed"));
        }
        Ok(())
    }

    /// Mounts a mounted floppy into `drive`, with the arrival and the CMOS
    /// drive types of [`Self::insert_floppy_backed`]. The drive passed
    /// [`Self::check_floppy_drive`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.clocks.cpu_clock_hz),
            Self::disk_revolutions_per_minute(mounted.image()),
        );
        let cycle = self.current_cycle;
        self.change_fdc(|fdc, now| {
            let edges = fdc.insert_mounted(drive, mounted, cycle, delay_cycles);
            fdc.follow_presence_edges(edges, now);
        });
        self.update_cmos_floppy_types();
        self.sync_floppy_arrival_event();
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.fdc.mounted_image(drive)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.fdc.drive_image_bytes(drive)
    }

    /// Returns whether the disk in `drive` is present. A disk on its way is
    /// absent.
    pub fn floppy_present(&self, drive: usize) -> bool {
        self.fdc.has_drive(drive)
    }

    /// Ejects and flushes the floppy in `drive`. A disk on its way never
    /// arrives.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of `drive` without a flush and refreshes the CMOS
    /// drive types. A disk on its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let mounted = self.change_fdc(|fdc, now| {
            let (mounted, edges) = fdc.take_drive(drive);
            fdc.follow_presence_edges(edges, now);
            mounted
        });
        self.update_cmos_floppy_types();
        self.sync_floppy_arrival_event();
        mounted
    }

    /// Flushes every mounted floppy to its backing file.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        self.fdc.flush_all_drives()
    }

    /// Makes the floppy disks on their way present.
    pub(super) fn on_floppy_arrival(&mut self) {
        let cycle = self.current_cycle;
        self.change_fdc(|fdc, now| {
            let edges = fdc.complete_arrivals(cycle);
            fdc.follow_presence_edges(edges, now);
        });
        self.sync_floppy_arrival_event();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.fdc.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventAt::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventAt::FloppyArrival),
        }
        self.update_next_event_cycle();
    }

    /// Derives the CMOS floppy drive types from the mounted media. Drive A
    /// defaults to a 1.44 MB drive so the BIOS always reports an A: drive;
    /// drive B only materializes when media is attached.
    fn update_cmos_floppy_types(&mut self) {
        let drive_a = self.floppy_cmos_type(0).unwrap_or(FLOPPY_TYPE_1440K);
        let drive_b = self.floppy_cmos_type(1).unwrap_or(FLOPPY_TYPE_NONE);
        set_floppy_drive_types(&mut self.rtc.cmos, drive_a, drive_b);
    }

    /// Maps the mounted media in `drive`, present or on its way, to its CMOS
    /// drive type nibble.
    fn floppy_cmos_type(&self, drive: usize) -> Option<u8> {
        self.fdc.mounted_image(drive).map(Self::image_cmos_type)
    }

    /// Returns the CMOS drive type nibble of the drive that reads `image`.
    fn image_cmos_type(image: &FloppyImage) -> u8 {
        use device::floppy::d88::D88MediaType;

        match image.media_type {
            D88MediaType::Disk1D | D88MediaType::Disk2D => FLOPPY_TYPE_360K,
            D88MediaType::Disk1DD | D88MediaType::Disk2DD => FLOPPY_TYPE_720K,
            D88MediaType::Disk2HD => {
                if image.sector_count(0) == 15 {
                    FLOPPY_TYPE_1200K
                } else {
                    FLOPPY_TYPE_1440K
                }
            }
        }
    }

    /// Returns the spindle speed of a disk in revolutions per minute.
    fn disk_revolutions_per_minute(image: &FloppyImage) -> u64 {
        NANOSECONDS_PER_MINUTE / at_disk_revolution_nanoseconds(image)
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, NoTrace};
    use device::floppy::FloppyImage;

    use crate::{AtBus, rom::LoadedRoms, scheduler::EventAt};

    /// CPU clock of the test bus in Hz.
    const CPU_CLOCK_HZ: u32 = 50_000_000;

    /// RAM size of the test bus in bytes.
    const RAM_SIZE: u32 = 8 * 1024 * 1024;

    /// Audio sample rate of the test bus in Hz.
    const SAMPLE_RATE: u32 = 48_000;

    /// Spindle speed of a 1.44 MB disk.
    const SLOW_REVOLUTIONS_PER_MINUTE: u64 = 300;

    /// Spindle speed of a 1.2 MB and of a 1.23 MB disk.
    const FAST_REVOLUTIONS_PER_MINUTE: u64 = 360;

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// Size of a 1.44 MB image in bytes.
    const IMAGE_1440K_SIZE: usize = 1_474_560;

    /// Image size and spindle speed of each format.
    const FORMATS: [(usize, u64); 5] = [
        (368_640, SLOW_REVOLUTIONS_PER_MINUTE),
        (737_280, SLOW_REVOLUTIONS_PER_MINUTE),
        (1_228_800, FAST_REVOLUTIONS_PER_MINUTE),
        (1_261_568, FAST_REVOLUTIONS_PER_MINUTE),
        (IMAGE_1440K_SIZE, SLOW_REVOLUTIONS_PER_MINUTE),
    ];

    /// FDC Digital Output Register port.
    const FDC_DOR_PORT: u16 = 0x3F2;

    /// FDC main status register port.
    const FDC_MAIN_STATUS_PORT: u16 = 0x3F4;

    /// FDC data register port.
    const FDC_DATA_PORT: u16 = 0x3F5;

    /// FDC Digital Input Register and Configuration Control Register port.
    const FDC_DIR_PORT: u16 = 0x3F7;

    /// DOR value with the drive 0 motor on, drive 0 selected, the controller
    /// out of reset and the IRQ and DMA gates open.
    const DOR_DRIVE_0_MOTOR_ON: u8 = 0x1C;

    /// CCR value selecting 500 kbps.
    const CCR_500_KBPS: u8 = 0x00;

    /// DIR bit 7: the disk-change line.
    const DIR_DISK_CHANGE: u8 = 0x80;

    /// Main status bits of a pending result byte (RQM and DIO).
    const MSR_RESULT_READY: u8 = 0xC0;

    /// READ DATA command with the MFM flag.
    const COMMAND_READ_DATA: u8 = 0x46;

    /// HD/US parameter byte of head 0 on drive 0.
    const HEAD_DRIVE_SELECT_DRIVE_0: u8 = 0x00;

    /// Cylinder of the sector READ DATA reads.
    const READ_CYLINDER: u8 = 0;

    /// Head of the sector READ DATA reads.
    const READ_HEAD: u8 = 0;

    /// Record of the sector READ DATA reads.
    const READ_RECORD: u8 = 1;

    /// Size code N of a 512-byte sector.
    const SECTOR_SIZE_CODE_512: u8 = 2;

    /// Last record of a 1.44 MB track (EOT).
    const END_OF_TRACK_1440K: u8 = 18;

    /// Gap length of a 1.44 MB track (GPL).
    const GAP_LENGTH_1440K: u8 = 0x1B;

    /// Data length (DTL) of a command with a nonzero size code.
    const DATA_LENGTH_UNUSED: u8 = 0xFF;

    /// Physical address of the DMA buffer of READ DATA.
    const DMA_BUFFER_ADDRESS: u32 = 0x9000;

    /// DMA count register value of one 512-byte transfer (bytes minus one).
    const DMA_TRANSFER_COUNT: u16 = 511;

    /// Value written to the DMA flip-flop clear port.
    const DMA_CLEAR_FLIP_FLOP_VALUE: u8 = 0x00;

    /// DMA mode register port of DMA controller 1.
    const DMA_MODE_PORT: u16 = 0x0B;

    /// DMA mode: single transfer, device to memory, channel 2.
    const DMA_MODE_DEVICE_TO_MEMORY: u8 = 0x46;

    /// DMA controller 1 single mask register port.
    const DMA_SINGLE_MASK_PORT: u16 = 0x0A;

    /// Single mask register value unmasking channel 2.
    const DMA_UNMASK_CHANNEL_2: u8 = 0x02;

    /// DMA controller 1 flip-flop clear port.
    const DMA_CLEAR_FLIP_FLOP_PORT: u16 = 0x0C;

    /// DMA channel 2 address register port.
    const DMA_CHANNEL_2_ADDRESS_PORT: u16 = 0x04;

    /// DMA channel 2 count register port.
    const DMA_CHANNEL_2_COUNT_PORT: u16 = 0x05;

    /// DMA channel 2 page register port.
    const DMA_CHANNEL_2_PAGE_PORT: u16 = 0x81;

    /// Single mask register port of DMA controller 2.
    const DMA_CASCADE_MASK_PORT: u16 = 0xD4;

    /// Single mask register value that unmasks the cascade of DMA controller 1.
    const DMA_UNMASK_CASCADE: u8 = 0x00;

    /// Port of the CS4031 fast reset and Gate A20 control register.
    const FAST_RESET_PORT: u16 = 0x92;

    /// Port 0x92 bit 0: fast CPU reset.
    const FAST_RESET_BIT: u8 = 0x01;

    /// 8042 command port.
    const KBC_COMMAND_PORT: u16 = 0x64;

    /// 8042 command pulsing the CPU reset line.
    const KBC_PULSE_RESET: u8 = 0xFE;

    /// Builds a bus with the HLE stub ROMs.
    fn test_bus() -> AtBus<NoTrace> {
        AtBus::new(
            CPU_CLOCK_HZ,
            RAM_SIZE,
            LoadedRoms::hle_stub_set(),
            SAMPLE_RATE,
        )
    }

    /// Builds a 1.44 MB image whose bytes all hold `fill`.
    fn disk(fill: u8) -> FloppyImage {
        FloppyImage::from_img_bytes(&vec![fill; IMAGE_1440K_SIZE]).expect("valid 1.44 MB image")
    }

    /// Returns the arrival cycle of a runtime insert at [`SWAP_CYCLE`] for a
    /// spindle at `revolutions_per_minute`.
    fn arrival_cycle(revolutions_per_minute: u64) -> u64 {
        SWAP_CYCLE
            + device::floppy_drive::insert_delay_cycles(
                u64::from(CPU_CLOCK_HZ),
                revolutions_per_minute,
            )
    }

    /// Mounts a disk at power-on, starts drive 0, clears its disk-change
    /// latch and swaps the disk in place at [`SWAP_CYCLE`]. Returns the bus
    /// and the arrival cycle.
    fn swap_disk() -> (AtBus<NoTrace>, u64) {
        let mut bus = test_bus();
        bus.insert_floppy(0, disk(0x55), None)
            .expect("power-on insert");
        Bus::io_write_byte(&mut bus, FDC_DOR_PORT, DOR_DRIVE_0_MOTOR_ON);
        Bus::io_write_byte(&mut bus, FDC_DIR_PORT, CCR_500_KBPS);
        bus.fdc.clear_disk_change_on_step(0);
        assert_eq!(
            Bus::io_read_byte(&mut bus, FDC_DIR_PORT) & DIR_DISK_CHANGE,
            0
        );
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy(0, disk(0xAA), None)
            .expect("runtime insert");
        (bus, arrival_cycle(SLOW_REVOLUTIONS_PER_MINUTE))
    }

    /// Returns the armed cycle of the floppy arrival event.
    fn arrival_event_cycle(bus: &AtBus<NoTrace>) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[EventAt::FloppyArrival as usize]
    }

    /// Starts READ DATA for C/H/R/N 0/0/1/2 of drive 0 into one 512-byte DMA
    /// buffer at [`DMA_BUFFER_ADDRESS`].
    fn start_read(bus: &mut AtBus<NoTrace>) {
        let [address_low, address_high, page, _] = DMA_BUFFER_ADDRESS.to_le_bytes();
        let [count_low, count_high] = DMA_TRANSFER_COUNT.to_le_bytes();
        for (port, value) in [
            (DMA_MODE_PORT, DMA_MODE_DEVICE_TO_MEMORY),
            (DMA_SINGLE_MASK_PORT, DMA_UNMASK_CHANNEL_2),
            (DMA_CLEAR_FLIP_FLOP_PORT, DMA_CLEAR_FLIP_FLOP_VALUE),
            (DMA_CHANNEL_2_ADDRESS_PORT, address_low),
            (DMA_CHANNEL_2_ADDRESS_PORT, address_high),
            (DMA_CHANNEL_2_COUNT_PORT, count_low),
            (DMA_CHANNEL_2_COUNT_PORT, count_high),
            (DMA_CHANNEL_2_PAGE_PORT, page),
            (DMA_CASCADE_MASK_PORT, DMA_UNMASK_CASCADE),
        ] {
            Bus::io_write_byte(bus, port, value);
        }
        for byte in [
            COMMAND_READ_DATA,
            HEAD_DRIVE_SELECT_DRIVE_0,
            READ_CYLINDER,
            READ_HEAD,
            READ_RECORD,
            SECTOR_SIZE_CODE_512,
            END_OF_TRACK_1440K,
            GAP_LENGTH_1440K,
            DATA_LENGTH_UNUSED,
        ] {
            Bus::io_write_byte(bus, FDC_DATA_PORT, byte);
        }
    }

    /// Runs the bus until the started command has a result and returns it.
    fn finish_read(bus: &mut AtBus<NoTrace>) -> Vec<u8> {
        while Bus::io_read_byte(bus, FDC_MAIN_STATUS_PORT) & MSR_RESULT_READY != MSR_RESULT_READY {
            let next = bus.next_event_cycle().expect("the command runs");
            bus.set_current_cycle(next.max(bus.current_cycle + 1));
        }
        let mut result = Vec::new();
        while Bus::io_read_byte(bus, FDC_MAIN_STATUS_PORT) & MSR_RESULT_READY == MSR_RESULT_READY {
            result.push(Bus::io_read_byte(bus, FDC_DATA_PORT));
        }
        result
    }

    /// Asserts that drive 0 reports no present disk and a latched disk change.
    fn assert_drive_empty(bus: &mut AtBus<NoTrace>) {
        assert!(!bus.floppy_present(0));
        assert_ne!(
            Bus::io_read_byte(bus, FDC_DIR_PORT) & DIR_DISK_CHANGE,
            0,
            "DSKCHG reports the empty drive"
        );
    }

    /// Starts a read shortly before the arrival. Asserts that it waits for the new
    /// disk and reads it.
    fn assert_new_disk_arrives(bus: &mut AtBus<NoTrace>, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        assert_drive_empty(bus);
        start_read(bus);

        bus.set_current_cycle(arrival);
        assert_eq!(arrival_event_cycle(bus), None);
        assert!(bus.floppy_present(0));
        assert_eq!(finish_read(bus)[..3], [0, 0, 0]);
        assert_eq!(Bus::read_byte(bus, DMA_BUFFER_ADDRESS + 511), 0xAA);
        assert_eq!(
            bus.fdc
                .drive(0)
                .unwrap()
                .sector_at_index(0, 0)
                .expect("the sector of the new disk")
                .data[0],
            0xAA
        );
        assert_ne!(
            Bus::io_read_byte(bus, FDC_DIR_PORT) & DIR_DISK_CHANGE,
            0,
            "DSKCHG stays latched until a step"
        );
        bus.fdc.clear_disk_change_on_step(0);
        assert_eq!(Bus::io_read_byte(bus, FDC_DIR_PORT) & DIR_DISK_CHANGE, 0);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_drive_empty(&mut bus);
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(disk(0xAA).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn arrival_follows_the_speed_of_each_format() {
        for (size, revolutions_per_minute) in FORMATS {
            let mut bus = test_bus();
            bus.set_current_cycle(SWAP_CYCLE);
            let image = FloppyImage::from_img_bytes(&vec![0u8; size]).expect("valid image");
            bus.insert_floppy(1, image, None).expect("runtime insert");
            assert_eq!(
                arrival_event_cycle(&bus),
                Some(arrival_cycle(revolutions_per_minute)),
                "{size}"
            );
        }
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert_eq!(arrival_event_cycle(&bus), None);

        bus.set_current_cycle(arrival);
        assert_drive_empty(&mut bus);
        assert_eq!(bus.floppy_image_bytes(0), None);
    }

    #[test]
    fn fast_reset_during_the_arrival_keeps_the_arrival() {
        let (mut bus, arrival) = swap_disk();
        Bus::io_write_byte(&mut bus, FAST_RESET_PORT, FAST_RESET_BIT);
        assert!(bus.take_cpu_reset());
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn keyboard_controller_reset_during_the_arrival_keeps_the_arrival() {
        let (mut bus, arrival) = swap_disk();
        Bus::io_write_byte(&mut bus, KBC_COMMAND_PORT, KBC_PULSE_RESET);
        assert!(bus.take_cpu_reset());
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn post_reinitialization_during_the_arrival_keeps_the_arrival() {
        let (mut bus, arrival) = swap_disk();
        bus.initialize_post_boot_state();
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        Bus::io_write_byte(&mut bus, FDC_DOR_PORT, DOR_DRIVE_0_MOTOR_ON);
        Bus::io_write_byte(&mut bus, FDC_DIR_PORT, CCR_500_KBPS);
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventAt::FloppyArrival as usize] = None;
        bus.set_current_cycle(arrival);
        assert!(bus.floppy_present(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }
}
