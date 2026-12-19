//! Disk access of a floppy controller: the fields that pass under the head, the
//! wait for them and the loaded head.
//!
//! Time is drive time in nanoseconds. A position counts the revolutions of the
//! spindle in fixed point, as [`Spindle::position_at`] returns it.

use super::{
    FloppyDrive, MAX_STATE_TIME_OR_POSITION, MediaDensity, NANOSECONDS_PER_SECOND,
    POSITION_UNITS_PER_REVOLUTION, RecordedSector, Spindle, TrackEncoding, TrackLayout,
};
use crate::floppy::{
    FloppyImage,
    d88::{D88MediaType, D88Sector},
};

/// Returns the drive time of a cycle count of a clock at `clock_hz`.
pub const fn clock_cycles_to_nanoseconds(cycles: u64, clock_hz: u32) -> u64 {
    (cycles as u128 * NANOSECONDS_PER_SECOND / clock_hz as u128) as u64
}

/// Returns the first cycle of a clock at `clock_hz` at or after a drive time.
pub fn nanoseconds_to_clock_cycle(nanoseconds: u64, clock_hz: u32) -> u64 {
    let cycles = (u128::from(nanoseconds) * u128::from(clock_hz)).div_ceil(NANOSECONDS_PER_SECOND);
    u64::try_from(cycles).unwrap_or(u64::MAX)
}

/// Returns the position of the index pulse `pulses` after `position`.
pub fn index_position(position: u64, pulses: u64) -> u64 {
    (position / POSITION_UNITS_PER_REVOLUTION + pulses) * POSITION_UNITS_PER_REVOLUTION
}

/// Returns the density for which a disk was recorded.
pub fn recorded_density(image: &FloppyImage) -> MediaDensity {
    match image.media_type {
        D88MediaType::Disk2HD => MediaDensity::High,
        D88MediaType::Disk2DD | D88MediaType::Disk2D => MediaDensity::Double,
    }
}

/// Returns the recording mode of a track, or `None` without sectors.
pub fn recorded_encoding(image: &FloppyImage, track_index: usize) -> Option<TrackEncoding> {
    let first = image.sector_at_index(track_index, 0)?;
    Some(if first.recorded_in_mfm() {
        TrackEncoding::Mfm
    } else {
        TrackEncoding::Fm
    })
}

save_state::runtime_state! {
/// Wait for a drive time or for a spindle position. A wait for a position
/// keeps the position while the spindle speed changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveWait {
    /// Drive time at which the wait ends in nanoseconds. It has no meaning
    /// while the wait is held.
    pub time_nanoseconds: u64,
    /// Spindle position at which the wait ends.
    pub position: Option<u64>,
    /// Whether the wait has no end: the spindle stops ahead of the position,
    /// or the drive holds no disk.
    pub held: bool,
}}

impl DriveWait {
    /// Creates a wait until a drive time.
    pub fn at_time(time_nanoseconds: u64) -> Self {
        Self {
            time_nanoseconds,
            position: None,
            held: false,
        }
    }

    /// Creates a wait for a position that the disk reaches at a known drive
    /// time.
    pub fn reached(position: u64, time_nanoseconds: u64) -> Self {
        Self {
            time_nanoseconds,
            position: Some(position),
            held: false,
        }
    }

    /// Creates a wait until the spindle reaches a position.
    pub fn at_position(spindle: &Spindle, position: u64) -> Self {
        let time = spindle.time_at_position(position);
        Self {
            time_nanoseconds: time.unwrap_or(0),
            position: Some(position),
            held: time.is_none(),
        }
    }

    /// Creates a wait for a disk.
    pub fn for_disk() -> Self {
        Self {
            time_nanoseconds: 0,
            position: None,
            held: true,
        }
    }

    /// Returns whether the wait needs a disk to arrive.
    pub fn awaits_disk(&self) -> bool {
        self.held && self.position.is_none()
    }

    /// Returns the drive time at which the wait ends, or `None` while it is
    /// held.
    pub fn due(&self) -> Option<u64> {
        (!self.held).then_some(self.time_nanoseconds)
    }

    /// Takes the time at which the spindle reaches the position after a change
    /// of its speed.
    pub fn follow(&mut self, spindle: &Spindle) {
        if let Some(position) = self.position {
            *self = Self::at_position(spindle, position);
        }
    }

    /// Returns whether the time and the position are in the range of a
    /// restored state.
    pub fn within_state_limits(&self) -> bool {
        self.time_nanoseconds <= MAX_STATE_TIME_OR_POSITION
            && self
                .position
                .is_none_or(|position| position <= MAX_STATE_TIME_OR_POSITION)
    }
}

save_state::runtime_state! {
/// Loaded head of one of several drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadLoad {
    /// Drive whose head is loaded.
    pub loaded_drive: Option<usize>,
    /// Drive time at which the head settles after it loaded, in nanoseconds.
    pub settle_until_nanoseconds: u64,
}}

impl HeadLoad {
    /// Creates the state with every head unloaded.
    pub fn unloaded() -> Self {
        Self {
            loaded_drive: None,
            settle_until_nanoseconds: 0,
        }
    }

    /// Loads the head of drive number `drive` at `now`.
    pub fn load(&mut self, drive: usize, now: u64, floppy_drive: &FloppyDrive) {
        self.loaded_drive = Some(drive);
        self.settle_until_nanoseconds =
            now.saturating_add(floppy_drive.head_load_settle_nanoseconds());
    }

    /// Unloads the head.
    pub fn unload(&mut self) {
        self.loaded_drive = None;
    }

    /// Returns whether the head of drive number `drive` is loaded.
    pub fn loaded_on(&self, drive: usize) -> bool {
        self.loaded_drive == Some(drive)
    }

    /// Returns the drive time from which the head reads: it settled after its
    /// load and after the last step.
    pub fn readable_at(&self, floppy_drive: &FloppyDrive) -> u64 {
        self.settle_until_nanoseconds
            .max(floppy_drive.settle_until())
    }
}

/// ID field that passes the head, with the positions of the fields of its
/// sector.
#[derive(Debug, Clone, Copy)]
pub struct PassingId<'a> {
    /// Slot of the sector on the track.
    pub slot: usize,
    /// Sector of the ID field.
    pub sector: &'a D88Sector,
    /// Position of the ID address mark.
    pub id_address_mark: u64,
    /// Position of the first byte of the ID field.
    pub id_field: u64,
    /// Position after the CRC of the ID field.
    pub id_end: u64,
    /// Position of the first data byte.
    pub data_start: u64,
    /// Position after the last data byte.
    pub data_end: u64,
    /// Position after the CRC of the data field.
    pub crc_end: u64,
}

/// Recorded track of a disk with the layout of the standard format.
#[derive(Debug)]
pub struct DiskTrack<'a> {
    sectors: Vec<(usize, &'a D88Sector)>,
    layout: TrackLayout,
    nominal_bytes_per_second: u32,
}

impl<'a> DiskTrack<'a> {
    /// Reads a track of an image for a drive that runs at the data rate of
    /// `density`. A special read sector follows the sectors of the track.
    /// Returns `None` for a track without sectors.
    pub fn new(
        image: &'a FloppyImage,
        track_index: usize,
        special_slot: Option<usize>,
        drive: &FloppyDrive,
        density: MediaDensity,
    ) -> Option<Self> {
        let encoding = recorded_encoding(image, track_index)?;
        let sectors: Vec<(usize, &D88Sector)> = (0..image.sector_count(track_index))
            .chain(special_slot)
            .map_while(|slot| {
                image
                    .sector_or_special_read(track_index, slot)
                    .map(|sector| (slot, sector))
            })
            .collect();
        let recorded: Vec<RecordedSector> = sectors
            .iter()
            .map(|(_, sector)| RecordedSector {
                size_code: sector.size_code,
                data_length: sector.data.len(),
            })
            .collect();
        let nominal_bytes_per_second = drive.bytes_per_second(density, encoding);
        let cells_per_revolution = drive
            .spindle()
            .cells_per_revolution(nominal_bytes_per_second);
        Some(Self {
            sectors,
            layout: TrackLayout::standard(encoding, &recorded, cells_per_revolution),
            nominal_bytes_per_second,
        })
    }

    /// Returns the bytes per second of the data rate.
    pub fn nominal_bytes_per_second(&self) -> u32 {
        self.nominal_bytes_per_second
    }

    /// Passes the ID fields whose address mark lies at or after the position
    /// `from` and ahead of `end` to `accept`, in the order in which they reach
    /// the head. Returns the first accepted one.
    pub fn find_id(
        &self,
        spindle: &Spindle,
        from: u64,
        end: u64,
        mut accept: impl FnMut(&PassingId<'a>) -> bool,
    ) -> Option<PassingId<'a>> {
        let revolutions =
            from / POSITION_UNITS_PER_REVOLUTION..=end / POSITION_UNITS_PER_REVOLUTION;
        for revolution in revolutions {
            let position = |cell: u32| {
                revolution * POSITION_UNITS_PER_REVOLUTION
                    + spindle.cell_position(cell, self.nominal_bytes_per_second)
            };
            for (&(slot, sector), placement) in self.sectors.iter().zip(self.layout.sectors()) {
                let id_address_mark = position(placement.id_address_mark);
                if id_address_mark < from {
                    continue;
                }
                if id_address_mark >= end {
                    return None;
                }
                let passing = PassingId {
                    slot,
                    sector,
                    id_address_mark,
                    id_field: position(placement.id_field),
                    id_end: position(placement.id_end),
                    data_start: position(placement.data_start),
                    data_end: position(placement.data_end),
                    crc_end: position(placement.crc_end),
                };
                if accept(&passing) {
                    return Some(passing);
                }
            }
        }
        None
    }
}
