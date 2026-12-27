//! Shared test-only helpers for the controller modules.

use super::{
    DriveMode, RotationalTiming, WD17XX_PLATFORM_FM_TOWNS, WD17XX_PLATFORM_X1, Wd17xxFdc,
    Wd17xxOutcome,
};
use crate::{
    floppy::{
        FloppyImage, MountedFloppy,
        d88::{D88Disk, D88MediaType, D88Sector},
    },
    floppy_drive::{DriveModel, FD1155D_DUAL_SPEED, disk_access::AccessMode},
};

/// Controller that transfers single bytes.
pub(super) type ByteFdc = Wd17xxFdc<WD17XX_PLATFORM_X1>;
/// Controller that transfers blocks.
pub(super) type BlockFdc = Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS>;

/// Clock at which one machine cycle lasts one microsecond.
pub(super) const CLOCK_HZ: u32 = 1_000_000;
/// Machine cycles of one revolution at 300 rpm.
pub(super) const REVOLUTION: u64 = 200_000;
/// Cycle of an index pulse at 300 rpm after the signal hold. The spin-up of
/// 10 ms turns the disk as far as 5 ms at full speed.
pub(super) const INDEX_PULSE: u64 = 5_000 + 3 * REVOLUTION;
/// Machine cycles of one byte at 250 kbit/s.
pub(super) const BYTE: u64 = 32;

/// Builds one MFM sector on side 0.
pub(super) fn sector(cylinder: u8, record: u8, length: usize) -> D88Sector {
    D88Sector {
        cylinder,
        head: 0,
        record,
        size_code: 1,
        sector_count: 1,
        mfm_flag: 0x00,
        deleted: 0x00,
        status: 0x00,
        reserved: [0; 5],
        data: vec![record; length],
        source_offset: None,
    }
}

/// Builds a disk whose cylinders hold the given sectors on side 0.
pub(super) fn disk(media_type: D88MediaType, cylinders: Vec<Vec<D88Sector>>) -> MountedFloppy {
    let tracks = cylinders
        .into_iter()
        .flat_map(|sectors| [Some(sectors), None])
        .collect();
    let disk = D88Disk::from_tracks(String::new(), false, media_type, tracks);
    MountedFloppy::new(FloppyImage::from_d88(disk), None)
}

/// Runs the tasks until a transfer starts or the command ends. Returns the
/// cycle reached.
pub(super) fn run_to_transfer<const PLATFORM: u8>(fdc: &mut Wd17xxFdc<PLATFORM>) -> u64 {
    let mut cycle = 0;
    while fdc.busy && fdc.next_drq_cycle().is_none() {
        cycle = fdc.next_task_cycle().expect("the command is scheduled");
        fdc.run_task(cycle);
    }
    cycle
}

/// Runs the tasks until the command ends. Returns the cycle reached.
pub(super) fn run_to_end<const PLATFORM: u8>(fdc: &mut Wd17xxFdc<PLATFORM>) -> u64 {
    let mut cycle = 0;
    while fdc.busy {
        cycle = fdc.next_task_cycle().expect("the command is scheduled");
        fdc.run_task(cycle);
    }
    cycle
}

/// Runs the tasks that are due up to cycle `end` and returns the cycles at
/// which the interrupt line rises. A status read clears the line each time.
pub(super) fn interrupt_cycles<const PLATFORM: u8>(
    fdc: &mut Wd17xxFdc<PLATFORM>,
    end: u64,
) -> Vec<u64> {
    let mut cycles = Vec::new();
    while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= end) {
        fdc.run_task(cycle);
        if fdc.irq_line() {
            cycles.push(cycle);
            fdc.read_status(cycle);
        }
    }
    cycles
}

/// Builds a 2D disk with the sectors 1 and 2 of 256 bytes on track 0.
pub(super) fn two_sector_disk() -> MountedFloppy {
    let sectors = vec![sector(0, 1, 256), sector(0, 2, 256)];
    disk(D88MediaType::Disk2D, vec![sectors])
}

/// Builds a controller with a running motor and a disk in drive 0. The media
/// density is double density.
pub(super) fn controller<const PLATFORM: u8>(mounted: MountedFloppy) -> Wd17xxFdc<PLATFORM> {
    controller_with_drive(FD1155D_DUAL_SPEED, mounted)
}

/// Builds the controller of [`controller`] with drives of `model`.
pub(super) fn controller_with_drive<const PLATFORM: u8>(
    model: DriveModel,
    mounted: MountedFloppy,
) -> Wd17xxFdc<PLATFORM> {
    let timing = RotationalTiming::fd179x(model);
    let mut fdc = Wd17xxFdc::new(CLOCK_HZ, timing);
    fdc.insert(0, mounted, 0, 0);
    fdc.set_motor(true, 0);
    fdc
}

/// Selects the access mode of all drives at cycle `now`.
pub(super) fn set_access_mode<const PLATFORM: u8>(
    fdc: &mut Wd17xxFdc<PLATFORM>,
    access_mode: AccessMode,
    now: u64,
) {
    let drive_modes = fdc.drive_modes.map(|mode| DriveMode {
        access_mode,
        ..mode
    });
    fdc.select_drive_modes(drive_modes, now);
}

/// Writes `command` at cycle `now` and runs its tasks until the controller
/// requests a block or the command ends. Returns the cycle reached and the last
/// outcome.
pub(super) fn run_command(fdc: &mut BlockFdc, command: u8, now: u64) -> (u64, Wd17xxOutcome) {
    fdc.write_command(command, now);
    let mut cycle = now;
    let mut outcome = Wd17xxOutcome::default();
    while fdc.busy && outcome.dma_read.is_none() && outcome.dma_write_len.is_none() {
        cycle = fdc.next_task_cycle().expect("the command is scheduled");
        outcome = fdc.run_task(cycle);
    }
    (cycle, outcome)
}
