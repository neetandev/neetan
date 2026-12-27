//! Physical floppy disk drive: the spindle motor, the head carriage and the
//! recorded track layout.
//!
//! The spindle position counts revolutions in fixed point. The integer part
//! counts the index pulses since power-on, the fraction is the angle past the
//! index hole. The spindle state is a reference point (time, position, speed)
//! and the motor flag. The speed ramps linearly from the reference speed to
//! full speed in the spin-up time, or down to standstill in the coast-down
//! time. The position at a time integrates this ramp, and the time of a
//! position inverts it.
//!
//! The host selects the spindle speed through the media density and the access
//! mode. A drive that senses the disk type turns a double density disk at the
//! double density speed for every selection. After a motor start and after a
//! speed change some drives withhold the ready signal, the index and the read
//! data for a fixed time, the signal hold. Such a drive also gives no signals
//! while its motor is off, although the disk still turns during the coast-down.
//!
//! A track records its fields at fixed byte cells after the index, so a cell
//! maps to a fixed angle. [`TrackLayout`] derives the cells of the address
//! marks and the data fields from the sector list of a disk image.
//!
//! The carriage is driven by a stepper motor. Its position counts full steps
//! of the rotor. The drive electronics take one step pulse at a time. A pulse
//! moves the carriage by one cylinder in the rotor step time. The drive
//! remembers one pulse that arrives in this time and starts its step when the
//! step before it ends. Further pulses are lost while a pulse waits. A pulse
//! against the end stop takes the same time as any other pulse. This rule
//! gives the end cylinders of 71 of 72 fast seeks on a PC-9801VM2. The drive is
//! assumed to ignore step pulses outward while its track 0 sensor is active.
//!
//! At the last cylinder an end stop holds the rotor while each pulse still
//! advances the coil phase. A coil phase that leads the stop by more than half
//! an electrical cycle pulls the rotor back into the equilibrium one cycle
//! before it. A seek that runs far past the stop loses cylinders this way. After
//! its last step the head reads only after the step settle time.
//!
//! The head stays on the disk for the head lift time after the end of a head
//! load. A new head load in this time needs no head load settle time.
//!
//! The step of the carriage from cylinder to cylinder is the track pitch of the
//! drive. A drive with 40 cylinders has twice the pitch of a drive with 80
//! cylinders, and its head covers two tracks of the narrow pitch.
//!
//! A disk inserted while the machine runs reaches the drive after
//! [`INSERT_DELAY_REVOLUTIONS`] revolutions.

pub mod disk_access;
mod models;

use std::collections::BTreeMap;

use disk_access::AccessMode;
pub use models::{
    F353, FD55GFR, FD55GFR_DUAL_SPEED, FD235HG, FD235HG_DISK_PITCH, FD1155D, FD1155D_DUAL_SPEED,
    JU312, MFD11W, YD580, YD625,
};

/// Spindle position units per revolution (32 fraction bits).
pub const POSITION_UNITS_PER_REVOLUTION: u64 = 1 << 32;

/// Spindle speed at full speed in fixed point (32 fraction bits).
pub const FULL_SPEED: u64 = 1 << 32;

/// Largest drive time in nanoseconds and largest spindle position a restored
/// runtime state may hold. The limit keeps the time and position arithmetic
/// of the spindle and the sequencer far from overflow.
pub const MAX_STATE_TIME_OR_POSITION: u64 = 1 << 62;

/// Nanoseconds per second.
const NANOSECONDS_PER_SECOND: u128 = 1_000_000_000;

/// Bits per recorded byte in MFM: one byte cell holds 8 data bits.
const MFM_BITS_PER_BYTE: u32 = 8;

/// Bits per recorded byte in FM: the clock bits halve the data rate.
const FM_BITS_PER_BYTE: u32 = 16;

/// Bytes of a CRC field.
pub const CRC_BYTES: u32 = 2;

/// Revolutions of a disk inserted while the machine runs until the drive
/// reports it. A disk swap keeps the drive empty for this time, so the guest
/// sees the old disk leave before the new one arrives.
pub const INSERT_DELAY_REVOLUTIONS: u64 = 3;

/// Returns the cycles of a clock at `clock_hz` from the insert of a disk until
/// the drive reports it, for a spindle at `revolutions_per_minute`.
pub const fn insert_delay_cycles(clock_hz: u64, revolutions_per_minute: u64) -> u64 {
    clock_hz * 60 * INSERT_DELAY_REVOLUTIONS / revolutions_per_minute
}

/// Distance between two neighboring cylinders of a drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackPitch {
    /// Pitch of a drive with 80 cylinders.
    Narrow,
    /// Pitch of a drive with 40 cylinders.
    Wide,
    /// Pitch of the disk in the drive: each drive cylinder holds one cylinder of
    /// a disk with 40 or 80 cylinders.
    Disk,
}

/// Electrical and mechanical constants of a drive model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveModel {
    /// Revolution time at full speed for high density (2HD) media in
    /// nanoseconds.
    pub high_density_revolution_nanoseconds: u64,
    /// Revolution time at full speed for high density media in the 1.44 MB
    /// format, in nanoseconds.
    pub high_capacity_revolution_nanoseconds: u64,
    /// Revolution time at full speed for double density (2DD and 2D) media in
    /// nanoseconds.
    pub double_density_revolution_nanoseconds: u64,
    /// Whether the drive senses the disk type. It then turns a double density
    /// disk at the double density speed for every selected speed.
    pub senses_disk_type: bool,
    /// Time from standstill to full speed in nanoseconds.
    pub spin_up_nanoseconds: u64,
    /// Time from full speed to standstill after the motor stops, in
    /// nanoseconds.
    pub coast_down_nanoseconds: u64,
    /// Time after a motor start or a change of the revolution time in which the
    /// drive withholds the ready signal, the index and the read data, in
    /// nanoseconds.
    pub signal_hold_nanoseconds: u64,
    /// Bit rate of high density (2HD) media in bits per second.
    pub high_density_bits_per_second: u32,
    /// Bit rate of double density (2DD and 2D) media in bits per second.
    pub double_density_bits_per_second: u32,
    /// Time the rotor needs for the steps of one cylinder, in nanoseconds.
    /// Step pulses at this period or slower are all taken.
    pub rotor_step_time_nanoseconds: u64,
    /// Equilibrium positions of the stepper rotor per electrical cycle.
    pub stepper_phase_count: u8,
    /// Full steps of the stepper rotor per cylinder.
    pub stepper_steps_per_cylinder: u8,
    /// Time after the last step until the head reads, in nanoseconds.
    pub step_settle_nanoseconds: u64,
    /// Whether the drive withholds the index until its head settled after the
    /// last step.
    pub index_waits_for_step_settle: bool,
    /// Time after the start of a head load until the head reads, in
    /// nanoseconds.
    pub head_load_settle_nanoseconds: u64,
    /// Time after the end of a head load until the head leaves the disk, in
    /// nanoseconds.
    pub head_lift_nanoseconds: u64,
    /// Innermost cylinder the carriage reaches.
    pub last_cylinder: u8,
    /// Distance between two neighboring cylinders.
    pub track_pitch: TrackPitch,
}

impl DriveModel {
    /// Returns the revolution time at full speed in nanoseconds for a selected
    /// media density and access mode and the density of the inserted disk. A
    /// drive that senses the disk type selects no speed without a disk and
    /// returns `None`.
    pub const fn revolution_nanoseconds(
        &self,
        density: MediaDensity,
        access_mode: AccessMode,
        disk: Option<MediaDensity>,
    ) -> Option<u64> {
        let density = if self.senses_disk_type {
            match disk {
                Some(MediaDensity::High) => density,
                Some(MediaDensity::Double) => MediaDensity::Double,
                None => return None,
            }
        } else {
            density
        };
        Some(match (density, access_mode) {
            (MediaDensity::High, AccessMode::Standard) => self.high_density_revolution_nanoseconds,
            (MediaDensity::High, AccessMode::HighCapacity) => {
                self.high_capacity_revolution_nanoseconds
            }
            (MediaDensity::Double, AccessMode::Standard | AccessMode::HighCapacity) => {
                self.double_density_revolution_nanoseconds
            }
        })
    }

    /// Returns whether the drive turns a disk with a revolution time at full
    /// speed.
    fn has_revolution_nanoseconds(&self, revolution_nanoseconds: u64) -> bool {
        [
            self.high_density_revolution_nanoseconds,
            self.high_capacity_revolution_nanoseconds,
            self.double_density_revolution_nanoseconds,
        ]
        .contains(&revolution_nanoseconds)
    }
}

save_state::runtime_state! {
/// Authoritative state of a spindle motor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpindleState {
    /// Whether the motor is powered.
    pub motor_on: bool,
    /// Revolution time at full speed in nanoseconds.
    pub revolution_nanoseconds: u64,
    /// Drive time of the reference point in nanoseconds.
    pub reference_nanoseconds: u64,
    /// Spindle position at the reference point.
    pub reference_position: u64,
    /// Speed at the reference point in fixed point, [`FULL_SPEED`] at full
    /// speed.
    pub reference_speed: u64,
}}

save_state::runtime_state_enum! {
/// Direction of a step pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepDirection {
    /// Toward the center of the disk, to a higher cylinder.
    Inward = 0,
    /// Toward the edge of the disk, to cylinder 0.
    Outward = 1,
}}

save_state::runtime_state! {
/// Authoritative state of a head carriage and its stepper motor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriageState {
    /// Rotor position in full steps before the last started step pulse.
    pub rotor_step: u16,
    /// Coil phase in full steps after this pulse: the step the rotor heads for. It
    /// lies past the innermost step while pulses push the carriage against the end
    /// stop.
    pub phase_step: u16,
    /// Drive time at which this pulse started in nanoseconds, or `None` for a
    /// carriage at rest since power-on.
    pub pulse_start_nanoseconds: Option<u64>,
    /// Pulse that waits for the end of the started pulse.
    pub waiting_pulse: Option<StepDirection>,
}}

impl CarriageState {
    /// Creates the state of a carriage at rest on a rotor step.
    fn at_rest(rotor_step: u16) -> Self {
        Self {
            rotor_step,
            phase_step: rotor_step,
            pulse_start_nanoseconds: None,
            waiting_pulse: None,
        }
    }
}

save_state::runtime_state! {
/// Authoritative state of the head load solenoid of a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadState {
    /// Drive time at which the head settles after it came down on the disk, in
    /// nanoseconds.
    pub settle_until_nanoseconds: u64,
    /// Drive time from which the head is off the disk in nanoseconds, or `None`
    /// during a head load.
    pub lifted_from_nanoseconds: Option<u64>,
}}

save_state::runtime_state! {
/// Authoritative state of a floppy disk drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloppyDriveState {
    /// Spindle motor state.
    pub spindle: SpindleState,
    /// Drive time from which the drive gives the ready signal, the index and the
    /// read data while its motor runs, in nanoseconds.
    pub signal_start_nanoseconds: u64,
    /// Head carriage state.
    pub carriage: CarriageState,
    /// Head load state.
    pub head: HeadState,
    /// Reads of each weak sector of the medium, keyed by track index and
    /// rotational slot. The count selects the recorded copy of the next read
    /// of the sector.
    pub weak_reads: BTreeMap<(u32, u32), u32>,
}}

/// Recording density of a medium, which selects the bit rate and the spindle
/// speed of the drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDensity {
    /// High density (2HD) media.
    High,
    /// Double density (2DD and 2D) media.
    Double,
}

/// Recording mode of a sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackEncoding {
    /// Frequency modulation (single density).
    Fm,
    /// Modified frequency modulation (double density).
    Mfm,
}

/// Byte counts of the fixed fields of one recording mode.
struct FieldBytes {
    gap4a: u32,
    sync: u32,
    index_address_mark: u32,
    gap1: u32,
    address_mark: u32,
    id: u32,
    gap2: u32,
}

/// Fixed field bytes of an MFM track (IBM System 34 format). The gaps of this
/// table and of the FM table follow the standard IBM and PC-98 format. A disk
/// written by another formatter places its sectors at slightly different
/// cells.
const MFM_FIELD_BYTES: FieldBytes = FieldBytes {
    gap4a: 80,
    sync: 12,
    index_address_mark: 4,
    gap1: 50,
    address_mark: 4,
    id: 4,
    gap2: 22,
};

/// Fixed field bytes of an FM track (IBM 3740 format).
const FM_FIELD_BYTES: FieldBytes = FieldBytes {
    gap4a: 40,
    sync: 6,
    index_address_mark: 1,
    gap1: 26,
    address_mark: 1,
    id: 4,
    gap2: 11,
};

/// Format gap 3 of the uPD765A data sheet for MFM sector sizes 256, 512 and
/// 1024 bytes and larger.
const MFM_FORMAT_GAP3: [u32; 3] = [0x36, 0x54, 0x74];

/// Format gap 3 of the uPD765A data sheet for FM sector sizes 128, 256, 512
/// and 1024 bytes and larger.
const FM_FORMAT_GAP3: [u32; 4] = [0x1B, 0x2A, 0x3A, 0x8A];

impl TrackEncoding {
    /// Returns the byte counts of the fixed fields of the recording mode.
    fn field_bytes(self) -> &'static FieldBytes {
        match self {
            Self::Fm => &FM_FIELD_BYTES,
            Self::Mfm => &MFM_FIELD_BYTES,
        }
    }

    /// Returns the bits one recorded byte takes on the medium.
    pub fn bits_per_byte(self) -> u32 {
        match self {
            Self::Fm => FM_BITS_PER_BYTE,
            Self::Mfm => MFM_BITS_PER_BYTE,
        }
    }

    /// Returns the cells one recorded byte takes when a cell holds one byte of
    /// `cell_encoding`.
    fn cells_per_byte(self, cell_encoding: Self) -> u32 {
        self.bits_per_byte() / cell_encoding.bits_per_byte()
    }

    /// Returns the standard format gap 3 for a sector size code.
    pub fn standard_gap3(self, size_code: u8) -> u32 {
        match self {
            Self::Fm => FM_FORMAT_GAP3[usize::from(size_code).min(FM_FORMAT_GAP3.len() - 1)],
            Self::Mfm => {
                let index = usize::from(size_code.saturating_sub(1));
                MFM_FORMAT_GAP3[index.min(MFM_FORMAT_GAP3.len() - 1)]
            }
        }
    }

    /// Returns the bytes from the index to the first sector ID: gap 4a, sync,
    /// index address mark and gap 1.
    fn preamble_bytes(self) -> u32 {
        let fields = self.field_bytes();
        fields.gap4a + fields.sync + fields.index_address_mark + fields.gap1
    }
}

/// One sector as recorded on a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedSector {
    /// Recording mode of all fields of the sector.
    pub encoding: TrackEncoding,
    /// Size code N of the ID field.
    pub size_code: u8,
    /// Bytes of the data field.
    pub data_length: usize,
}

/// Byte cells of the fields of one sector, counted from the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorPlacement {
    /// First cell of the ID address mark.
    pub id_address_mark: u32,
    /// First cell of the C, H, R, N bytes of the ID field.
    pub id_field: u32,
    /// Cell after the CRC of the ID field.
    pub id_end: u32,
    /// First cell of the data field.
    pub data_start: u32,
    /// Cell after the last data byte.
    pub data_end: u32,
    /// Cell after the CRC of the data field.
    pub crc_end: u32,
}

/// Byte cells of the sectors of one track. A cell holds one byte of the mode
/// [`TrackLayout::cell_encoding`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackLayout {
    sectors: Vec<SectorPlacement>,
}

impl TrackLayout {
    /// Returns the recording mode whose bytes the cells of a track count: FM
    /// for a track of FM sectors only, MFM for any other track.
    pub fn cell_encoding(sectors: &[RecordedSector]) -> TrackEncoding {
        if !sectors.is_empty()
            && sectors
                .iter()
                .all(|sector| sector.encoding == TrackEncoding::Fm)
        {
            TrackEncoding::Fm
        } else {
            TrackEncoding::Mfm
        }
    }

    /// Derives the layout of a track formatted with the standard gap 3. Each
    /// recording mode takes the gap 3 of its largest sector size. The gap 3
    /// shrinks evenly when the sectors do not fit in one revolution with it.
    /// Gap 4b takes the rest of the revolution.
    pub fn standard(sectors: &[RecordedSector], cells_per_revolution: u32) -> Self {
        let cell_encoding = Self::cell_encoding(sectors);
        let standard_gap3 = |encoding: TrackEncoding| {
            let largest_size_code = sectors
                .iter()
                .filter(|sector| sector.encoding == encoding)
                .map(|sector| sector.size_code)
                .max()
                .unwrap_or(0);
            encoding.standard_gap3(largest_size_code) * encoding.cells_per_byte(cell_encoding)
        };
        let fm_gap3 = standard_gap3(TrackEncoding::Fm);
        let mfm_gap3 = standard_gap3(TrackEncoding::Mfm);
        let fixed_cells = Self::recorded_cells(sectors, |_| 0);
        let free_cells = u64::from(cells_per_revolution).saturating_sub(fixed_cells);
        let fitting_gap3 =
            (free_cells / sectors.len().max(1) as u64).min(u64::from(u32::MAX)) as u32;
        Self::with_gap3_cells(
            sectors,
            |sector| match sector.encoding {
                TrackEncoding::Fm => fm_gap3.min(fitting_gap3),
                TrackEncoding::Mfm => mfm_gap3.min(fitting_gap3),
            },
            cells_per_revolution,
        )
    }

    /// Derives the layout of a track formatted with the given gap 3 in bytes.
    /// When the sectors do not fit in one revolution, their cells scale into
    /// the part of it after the preamble.
    pub fn with_gap3(sectors: &[RecordedSector], gap3: u32, cells_per_revolution: u32) -> Self {
        let cell_encoding = Self::cell_encoding(sectors);
        Self::with_gap3_cells(
            sectors,
            |sector| gap3 * sector.encoding.cells_per_byte(cell_encoding),
            cells_per_revolution,
        )
    }

    /// Derives the layout of a track with the gap 3 that `gap3` returns in
    /// cells for each sector.
    fn with_gap3_cells(
        sectors: &[RecordedSector],
        gap3: impl Fn(&RecordedSector) -> u32,
        cells_per_revolution: u32,
    ) -> Self {
        let cell_encoding = Self::cell_encoding(sectors);
        let total = Self::recorded_cells(sectors, &gap3);
        let revolution = u64::from(cells_per_revolution);
        let preamble = Self::preamble_cells(sectors).min(revolution);
        let scale = |cell: u64| -> u32 {
            if total > revolution {
                (preamble + (cell - preamble) * (revolution - preamble) / (total - preamble)) as u32
            } else {
                cell as u32
            }
        };
        let mut cell = Self::preamble_cells(sectors);
        let mut placements = Vec::with_capacity(sectors.len());
        for sector in sectors {
            let fields = sector.encoding.field_bytes();
            let cells_per_byte = u64::from(sector.encoding.cells_per_byte(cell_encoding));
            let cells = |bytes: u32| u64::from(bytes) * cells_per_byte;
            let id_address_mark = cell + cells(fields.sync);
            let id_field = id_address_mark + cells(fields.address_mark);
            let id_end = id_field + cells(fields.id + CRC_BYTES);
            let data_start = id_end + cells(fields.gap2 + fields.sync + fields.address_mark);
            let data_end = data_start + sector.data_length as u64 * cells_per_byte;
            let crc_end = data_end + cells(CRC_BYTES);
            placements.push(SectorPlacement {
                id_address_mark: scale(id_address_mark),
                id_field: scale(id_field),
                id_end: scale(id_end),
                data_start: scale(data_start),
                data_end: scale(data_end),
                crc_end: scale(crc_end),
            });
            cell = crc_end + u64::from(gap3(sector));
        }
        Self {
            sectors: placements,
        }
    }

    /// Returns the sector placements in recording order.
    pub fn sectors(&self) -> &[SectorPlacement] {
        &self.sectors
    }

    /// Returns the cells from the index to the first sector. The fields ahead
    /// of the first sector have its recording mode.
    fn preamble_cells(sectors: &[RecordedSector]) -> u64 {
        sectors.first().map_or(0, |first| {
            let cells_per_byte = first.encoding.cells_per_byte(Self::cell_encoding(sectors));
            u64::from(first.encoding.preamble_bytes() * cells_per_byte)
        })
    }

    /// Returns the cells of a track from the index to the end of the last
    /// gap 3, with the gap 3 that `gap3` returns in cells for each sector.
    fn recorded_cells(sectors: &[RecordedSector], gap3: impl Fn(&RecordedSector) -> u32) -> u64 {
        let cell_encoding = Self::cell_encoding(sectors);
        let recorded: u64 = sectors
            .iter()
            .map(|sector| {
                let fields = sector.encoding.field_bytes();
                let field_bytes = 2 * fields.sync
                    + 2 * fields.address_mark
                    + fields.id
                    + 2 * CRC_BYTES
                    + fields.gap2;
                let cells_per_byte = u64::from(sector.encoding.cells_per_byte(cell_encoding));
                (u64::from(field_bytes) + sector.data_length as u64) * cells_per_byte
                    + u64::from(gap3(sector))
            })
            .sum();
        Self::preamble_cells(sectors) + recorded
    }
}

/// Spindle motor with a linear spin-up ramp and a linear coast-down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spindle {
    spin_up_nanoseconds: u64,
    coast_down_nanoseconds: u64,
    state: SpindleState,
}

impl Spindle {
    /// Creates a spindle that turns at full speed from drive time zero with
    /// the index at position zero.
    pub fn at_speed(
        revolution_nanoseconds: u64,
        spin_up_nanoseconds: u64,
        coast_down_nanoseconds: u64,
    ) -> Self {
        Self {
            spin_up_nanoseconds,
            coast_down_nanoseconds,
            state: SpindleState {
                motor_on: true,
                revolution_nanoseconds,
                reference_nanoseconds: 0,
                reference_position: 0,
                reference_speed: FULL_SPEED,
            },
        }
    }

    /// Creates a spindle that stands still at position zero.
    pub fn stopped(
        revolution_nanoseconds: u64,
        spin_up_nanoseconds: u64,
        coast_down_nanoseconds: u64,
    ) -> Self {
        Self {
            spin_up_nanoseconds,
            coast_down_nanoseconds,
            state: SpindleState {
                motor_on: false,
                revolution_nanoseconds,
                reference_nanoseconds: 0,
                reference_position: 0,
                reference_speed: 0,
            },
        }
    }

    /// Returns the runtime state.
    pub fn state(&self) -> &SpindleState {
        &self.state
    }

    /// Replaces the runtime state.
    pub fn restore_state(&mut self, state: SpindleState) {
        self.state = state;
    }

    /// Powers the motor at `now`. The spindle ramps up from its current speed.
    pub fn start_motor(&mut self, now: u64) {
        if !self.state.motor_on {
            self.rebase(now, true);
        }
    }

    /// Cuts the motor power at `now`. The spindle coasts down to standstill.
    pub fn stop_motor(&mut self, now: u64) {
        if self.state.motor_on {
            self.rebase(now, false);
        }
    }

    /// Returns the revolution time at full speed in nanoseconds.
    pub fn revolution_nanoseconds(&self) -> u64 {
        self.state.revolution_nanoseconds
    }

    /// Changes the revolution time at full speed at `now`. The spindle keeps
    /// its position and its fraction of the full speed.
    pub fn set_revolution_nanoseconds(&mut self, revolution_nanoseconds: u64, now: u64) {
        if self.state.revolution_nanoseconds != revolution_nanoseconds {
            self.rebase(now, self.state.motor_on);
            self.state.revolution_nanoseconds = revolution_nanoseconds;
        }
    }

    /// Powers the motor and turns the spindle at full speed at once at `now`.
    /// The spindle keeps its position.
    fn run_at_full_speed(&mut self, revolution_nanoseconds: u64, now: u64) {
        self.rebase(now, true);
        self.state.reference_speed = FULL_SPEED;
        self.state.revolution_nanoseconds = revolution_nanoseconds;
    }

    /// Returns whether the motor is powered.
    pub fn motor_on(&self) -> bool {
        self.state.motor_on
    }

    /// Returns the drive time from which the spindle turns at full speed, or
    /// `None` while the motor is off.
    pub fn full_speed_from(&self) -> Option<u64> {
        self.state.motor_on.then(|| {
            self.state
                .reference_nanoseconds
                .saturating_add(self.ramp_end_nanoseconds())
        })
    }

    /// Returns whether the motor is powered or the disk still turns at `now`.
    pub fn turns_at(&self, now: u64) -> bool {
        let elapsed = now.saturating_sub(self.state.reference_nanoseconds);
        self.state.motor_on || self.speed_after(elapsed) > 0
    }

    /// Returns the spindle position at drive time `now`.
    pub fn position_at(&self, now: u64) -> u64 {
        let elapsed = now.saturating_sub(self.state.reference_nanoseconds);
        let travelled = self.equivalent_nanoseconds(elapsed)
            * u128::from(POSITION_UNITS_PER_REVOLUTION)
            / u128::from(self.state.revolution_nanoseconds);
        self.state.reference_position + travelled as u64
    }

    /// Returns the earliest drive time at which the spindle reaches
    /// `position`, or `None` when the spindle stops before it gets there.
    pub fn time_at_position(&self, position: u64) -> Option<u64> {
        if position <= self.state.reference_position {
            return Some(self.state.reference_nanoseconds);
        }
        let distance = u128::from(position - self.state.reference_position);
        let needed = (distance * u128::from(self.state.revolution_nanoseconds))
            .div_ceil(u128::from(POSITION_UNITS_PER_REVOLUTION));
        let ramp_end = self.ramp_end_nanoseconds();
        let ramp_travel = self.equivalent_nanoseconds(ramp_end);
        let elapsed = if needed > ramp_travel {
            if !self.state.motor_on {
                return None;
            }
            u128::from(ramp_end) + (needed - ramp_travel)
        } else {
            let mut low = 0;
            let mut high = ramp_end;
            while low < high {
                let middle = low + (high - low) / 2;
                if self.equivalent_nanoseconds(middle) >= needed {
                    high = middle;
                } else {
                    low = middle + 1;
                }
            }
            u128::from(low)
        };
        Some(self.state.reference_nanoseconds + elapsed as u64)
    }

    /// Returns the whole byte cells of one revolution at full speed.
    pub fn cells_per_revolution(&self, bytes_per_second: u32) -> u32 {
        (u128::from(self.state.revolution_nanoseconds) * u128::from(bytes_per_second)
            / NANOSECONDS_PER_SECOND) as u32
    }

    /// Returns the angle of a byte cell past the index in position units.
    pub fn cell_position(&self, cell: u32, bytes_per_second: u32) -> u64 {
        (u128::from(cell) * u128::from(POSITION_UNITS_PER_REVOLUTION) * NANOSECONDS_PER_SECOND
            / (u128::from(bytes_per_second) * u128::from(self.state.revolution_nanoseconds)))
            as u64
    }

    /// Takes the position and speed at `now` as the new reference point and
    /// powers the motor on or off.
    fn rebase(&mut self, now: u64, motor_on: bool) {
        let now = now.max(self.state.reference_nanoseconds);
        let position = self.position_at(now);
        let speed = self.speed_after(now - self.state.reference_nanoseconds);
        self.state = SpindleState {
            motor_on,
            revolution_nanoseconds: self.state.revolution_nanoseconds,
            reference_nanoseconds: now,
            reference_position: position,
            reference_speed: speed,
        };
    }

    /// Returns the ramp time from standstill to full speed or back while the
    /// motor is on or off.
    fn ramp_nanoseconds(&self) -> u64 {
        if self.state.motor_on {
            self.spin_up_nanoseconds
        } else {
            self.coast_down_nanoseconds
        }
    }

    /// Returns the time after the reference point at which the ramp ends: the
    /// spindle then turns at full speed or stands still.
    fn ramp_end_nanoseconds(&self) -> u64 {
        let speed = u128::from(self.state.reference_speed.min(FULL_SPEED));
        let remaining = if self.state.motor_on {
            u128::from(FULL_SPEED) - speed
        } else {
            speed
        };
        (remaining * u128::from(self.ramp_nanoseconds())).div_ceil(u128::from(FULL_SPEED)) as u64
    }

    /// Returns the speed `elapsed` nanoseconds after the reference point.
    fn speed_after(&self, elapsed: u64) -> u64 {
        let speed = self.state.reference_speed.min(FULL_SPEED);
        let ramp = self.ramp_nanoseconds();
        let change = if ramp == 0 {
            FULL_SPEED
        } else {
            (u128::from(elapsed) * u128::from(FULL_SPEED) / u128::from(ramp))
                .min(u128::from(FULL_SPEED)) as u64
        };
        if self.state.motor_on {
            (speed + change).min(FULL_SPEED)
        } else {
            speed.saturating_sub(change)
        }
    }

    /// Returns the distance travelled `elapsed` nanoseconds after the
    /// reference point, as the nanoseconds the spindle takes for it at full
    /// speed.
    fn equivalent_nanoseconds(&self, elapsed: u64) -> u128 {
        let speed = u128::from(self.state.reference_speed.min(FULL_SPEED));
        let full = u128::from(FULL_SPEED);
        let ramp_end = self.ramp_end_nanoseconds();
        let ramp_time = u128::from(elapsed.min(ramp_end));
        let ramp = u128::from(self.ramp_nanoseconds());
        let ramp_travel = if ramp_time == 0 {
            0
        } else {
            let linear = 2 * speed * ramp_time * ramp;
            let quadratic = full * ramp_time * ramp_time;
            let numerator = if self.state.motor_on {
                linear + quadratic
            } else {
                linear.saturating_sub(quadratic)
            };
            numerator / (2 * full * ramp)
        };
        if self.state.motor_on {
            ramp_travel + u128::from(elapsed.saturating_sub(ramp_end))
        } else {
            ramp_travel
        }
    }
}

/// Floppy disk drive of a drive model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloppyDrive {
    model: DriveModel,
    spindle: Spindle,
    signal_start_nanoseconds: u64,
    carriage: CarriageState,
    head: HeadState,
    weak_reads: BTreeMap<(u32, u32), u32>,
}

impl FloppyDrive {
    /// Creates a drive whose spindle turns at the full speed of double density
    /// from drive time zero without a signal hold. The head stands on
    /// cylinder 0.
    pub fn spinning(model: DriveModel) -> Self {
        Self::with_spindle(
            model,
            Spindle::at_speed(
                model.double_density_revolution_nanoseconds,
                model.spin_up_nanoseconds,
                model.coast_down_nanoseconds,
            ),
        )
    }

    /// Creates a drive with a spindle at standstill and its head on cylinder 0.
    /// The spindle is set to the speed of double density.
    pub fn stopped(model: DriveModel) -> Self {
        Self::with_spindle(
            model,
            Spindle::stopped(
                model.double_density_revolution_nanoseconds,
                model.spin_up_nanoseconds,
                model.coast_down_nanoseconds,
            ),
        )
    }

    /// Creates a drive with the given spindle and its head on cylinder 0.
    fn with_spindle(model: DriveModel, spindle: Spindle) -> Self {
        Self {
            model,
            spindle,
            signal_start_nanoseconds: 0,
            carriage: CarriageState::at_rest(0),
            head: HeadState {
                settle_until_nanoseconds: 0,
                lifted_from_nanoseconds: Some(0),
            },
            weak_reads: BTreeMap::new(),
        }
    }

    /// Captures the runtime state.
    pub fn capture_state(&self) -> FloppyDriveState {
        FloppyDriveState {
            spindle: self.spindle.state().clone(),
            signal_start_nanoseconds: self.signal_start_nanoseconds,
            carriage: self.carriage.clone(),
            head: self.head.clone(),
            weak_reads: self.weak_reads.clone(),
        }
    }

    /// Validates a runtime state against the drive model.
    pub fn validate_state(
        &self,
        state: &FloppyDriveState,
    ) -> Result<(), save_state::StateValidationError> {
        if !self
            .model
            .has_revolution_nanoseconds(state.spindle.revolution_nanoseconds)
        {
            return Err(save_state::StateValidationError::new(
                "floppy spindle speed is unknown to the drive",
            ));
        }
        if state.spindle.reference_speed > FULL_SPEED {
            return Err(save_state::StateValidationError::new(
                "floppy spindle speed exceeds the full speed",
            ));
        }
        if state.spindle.reference_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.spindle.reference_position > MAX_STATE_TIME_OR_POSITION
        {
            return Err(save_state::StateValidationError::new(
                "floppy spindle reference is out of range",
            ));
        }
        let last_signal_start = match self.model.signal_hold_nanoseconds {
            0 => 0,
            hold => state.spindle.reference_nanoseconds.saturating_add(hold),
        };
        if state.signal_start_nanoseconds > last_signal_start {
            return Err(save_state::StateValidationError::new(
                "floppy drive signal start is out of range",
            ));
        }
        let carriage = &state.carriage;
        let rest_step = carriage.phase_step.min(self.last_step());
        if carriage.rotor_step > self.last_step()
            || carriage.phase_step > self.last_step() + self.largest_phase_lead()
            || rest_step.abs_diff(carriage.rotor_step) > self.steps_per_cylinder()
            || carriage
                .pulse_start_nanoseconds
                .is_some_and(|start| start > MAX_STATE_TIME_OR_POSITION)
        {
            return Err(save_state::StateValidationError::new(
                "floppy carriage state is out of range",
            ));
        }
        if state.head.settle_until_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state
                .head
                .lifted_from_nanoseconds
                .is_some_and(|lifted| lifted > MAX_STATE_TIME_OR_POSITION)
        {
            return Err(save_state::StateValidationError::new(
                "floppy head state is out of range",
            ));
        }
        Ok(())
    }

    /// Restores the runtime state.
    pub fn restore_state(&mut self, state: FloppyDriveState) {
        self.spindle.restore_state(state.spindle);
        self.signal_start_nanoseconds = state.signal_start_nanoseconds;
        self.carriage = state.carriage;
        self.head = state.head;
        self.weak_reads = state.weak_reads;
    }

    /// Counts a read of the weak sector at `slot` of track `track_index`
    /// with `copies` recorded copies of its data and returns the copy the
    /// read returns. The reads of each sector cycle through its copies.
    pub fn read_weak_copy(&mut self, track_index: usize, slot: usize, copies: usize) -> usize {
        let key = (track_index as u32, slot as u32);
        let reads = self.weak_reads.entry(key).or_default();
        let copy = *reads as usize % copies.max(1);
        *reads = reads.wrapping_add(1);
        copy
    }

    /// Forgets the weak sector reads of the medium after a media change.
    pub fn change_medium(&mut self) {
        self.weak_reads.clear();
    }

    /// Returns the drive model.
    pub fn model(&self) -> &DriveModel {
        &self.model
    }

    /// Returns the spindle motor.
    pub fn spindle(&self) -> &Spindle {
        &self.spindle
    }

    /// Selects the spindle speed from `now` on. `disk` holds the density of
    /// the inserted disk. An empty drive that senses the disk type keeps its
    /// speed. A speed change with a running motor begins a signal hold.
    pub fn select_speed(
        &mut self,
        density: MediaDensity,
        access_mode: AccessMode,
        disk: Option<MediaDensity>,
        now: u64,
    ) {
        let present = self.spindle.revolution_nanoseconds();
        let selected = self
            .model
            .revolution_nanoseconds(density, access_mode, disk)
            .unwrap_or(present);
        if selected == present {
            return;
        }
        self.spindle.set_revolution_nanoseconds(selected, now);
        if self.spindle.motor_on() {
            self.hold_signals(now);
        }
    }

    /// Powers the motor and turns the spindle at the full selected speed at
    /// once at `now`, without a signal hold. The selection follows
    /// [`Self::select_speed`].
    pub fn run_at_selected_speed(
        &mut self,
        density: MediaDensity,
        access_mode: AccessMode,
        disk: Option<MediaDensity>,
        now: u64,
    ) {
        let selected = self
            .model
            .revolution_nanoseconds(density, access_mode, disk)
            .unwrap_or(self.spindle.revolution_nanoseconds());
        self.spindle.run_at_full_speed(selected, now);
        self.signal_start_nanoseconds = 0;
    }

    /// Withholds the signals of the drive from `now` for the signal hold of the
    /// drive model.
    fn hold_signals(&mut self, now: u64) {
        if self.model.signal_hold_nanoseconds > 0 {
            self.signal_start_nanoseconds = now.saturating_add(self.model.signal_hold_nanoseconds);
        }
    }

    /// Returns the drive time from which the drive with a disk gives the ready
    /// signal, the index and the read data. A drive with a signal hold gives none
    /// while its motor is off and returns `None`.
    pub fn signal_start(&self) -> Option<u64> {
        (self.model.signal_hold_nanoseconds == 0 || self.spindle.motor_on())
            .then_some(self.signal_start_nanoseconds)
    }

    /// Returns the drive time from which the drive gives the index: the start of
    /// its signals and, on a drive that gates the index, the end of the settle
    /// time after the last step. A drive that gives no signals returns `None`.
    pub fn index_start(&self) -> Option<u64> {
        let signal_start = self.signal_start()?;
        Some(if self.model.index_waits_for_step_settle {
            signal_start.max(self.settle_until())
        } else {
            signal_start
        })
    }

    /// Returns the spindle position from which the index pulses count at `now`.
    /// It is the position at `now`, or the position at which the drive gives the
    /// index again. A pulse that began before this position is assumed not to
    /// count.
    pub fn index_count_position(&self, now: u64) -> u64 {
        let start = self.index_start().unwrap_or(0);
        self.spindle.position_at(now.max(start))
    }

    /// Powers the spindle motor at `now`. A stopped motor begins a signal hold.
    pub fn start_motor(&mut self, now: u64) {
        if !self.spindle.motor_on() {
            self.spindle.start_motor(now);
            self.hold_signals(now);
        }
    }

    /// Cuts the spindle motor power at `now`.
    pub fn stop_motor(&mut self, now: u64) {
        self.spindle.stop_motor(now);
    }

    /// Returns the cylinder on which the head comes to rest after the step
    /// pulses so far.
    pub fn resting_cylinder(&self) -> u8 {
        self.cylinder_of(self.rotor_at(u64::MAX))
    }

    /// Returns whether the track 0 sensor sees the head on cylinder 0 at
    /// `now`.
    pub fn at_track_zero(&self, now: u64) -> bool {
        self.rotor_at(now) == 0
    }

    /// Loads the head at `now`. A head that already left the disk needs the head
    /// load settle time. A head still on the disk keeps the settle time of its
    /// last load.
    pub fn load_head(&mut self, now: u64) {
        let lifted = self.head.lifted_from_nanoseconds.take();
        if lifted.is_some_and(|lifted| now >= lifted) {
            self.head.settle_until_nanoseconds =
                now.saturating_add(self.model.head_load_settle_nanoseconds);
        }
    }

    /// Ends the head load at `now`. The head leaves the disk after the head lift
    /// time.
    pub fn unload_head(&mut self, now: u64) {
        self.head
            .lifted_from_nanoseconds
            .get_or_insert(now.saturating_add(self.model.head_lift_nanoseconds));
    }

    /// Returns the drive time from which the loaded head reads: it settled after
    /// its load and after the last step.
    pub fn readable_at(&self) -> u64 {
        self.head.settle_until_nanoseconds.max(self.settle_until())
    }

    /// Returns the drive time at which the head settles after its last step.
    pub fn settle_until(&self) -> u64 {
        let carriage = self.carriage_at(u64::MAX);
        let Some(start) = carriage.pulse_start_nanoseconds else {
            return 0;
        };
        let following_steps = u64::from(self.steps_per_cylinder() - 1);
        start
            .saturating_add(following_steps * self.rotor_step_nanoseconds())
            .saturating_add(self.model.step_settle_nanoseconds)
    }

    /// Sends a step pulse to the stepper motor at `now`. A pulse that arrives
    /// while another one runs waits for its end. A pulse that arrives while
    /// another one waits is lost. The drive is assumed to ignore an outward pulse
    /// while the track 0 sensor is active.
    pub fn step_pulse(&mut self, now: u64, direction: StepDirection) {
        if direction == StepDirection::Outward && self.at_track_zero(now) {
            return;
        }
        self.carriage = self.carriage_at(now);
        if self.carriage.waiting_pulse.is_some() {
            return;
        }
        if self.pulse_end(&self.carriage) > now {
            self.carriage.waiting_pulse = Some(direction);
        } else {
            self.carriage = self.after_pulse(&self.carriage, now, direction);
        }
    }

    /// Places the head on a cylinder at once and at rest, without step pulses
    /// and without settle time. The cylinder stops at the last cylinder.
    pub fn place_head(&mut self, cylinder: u8) {
        let step = u16::from(cylinder.min(self.model.last_cylinder)) * self.steps_per_cylinder();
        self.carriage = CarriageState::at_rest(step);
    }

    /// Returns the carriage at `now`: a waiting pulse starts at the end of the
    /// pulse before it.
    fn carriage_at(&self, now: u64) -> CarriageState {
        let pulse_end = self.pulse_end(&self.carriage);
        match self.carriage.waiting_pulse {
            Some(direction) if pulse_end <= now => {
                self.after_pulse(&self.carriage, pulse_end, direction)
            }
            Some(_) | None => self.carriage.clone(),
        }
    }

    /// Returns the carriage after the start of a pulse at `start`. The pulse
    /// before it has ended. The coil phase advances by the steps of one cylinder.
    fn after_pulse(
        &self,
        carriage: &CarriageState,
        start: u64,
        direction: StepDirection,
    ) -> CarriageState {
        let steps = self.steps_per_cylinder();
        let phase_step = match direction {
            StepDirection::Inward => carriage.phase_step + steps,
            StepDirection::Outward => carriage.phase_step.saturating_sub(steps),
        };
        let slips = phase_step > self.last_step() + self.largest_phase_lead();
        CarriageState {
            rotor_step: self.rest_step(carriage),
            phase_step: if slips {
                phase_step.saturating_sub(self.phase_count())
            } else {
                phase_step
            },
            pulse_start_nanoseconds: Some(start),
            waiting_pulse: None,
        }
    }

    /// Returns the drive time at which the started pulse of a carriage ends.
    fn pulse_end(&self, carriage: &CarriageState) -> u64 {
        carriage.pulse_start_nanoseconds.map_or(0, |start| {
            start.saturating_add(self.model.rotor_step_time_nanoseconds)
        })
    }

    /// Returns the full steps of the rotor per cylinder, at least 1.
    fn steps_per_cylinder(&self) -> u16 {
        u16::from(self.model.stepper_steps_per_cylinder.max(1))
    }

    /// Returns the step of the innermost cylinder.
    fn last_step(&self) -> u16 {
        u16::from(self.model.last_cylinder) * self.steps_per_cylinder()
    }

    /// Returns the steps of one electrical cycle, at least 2.
    fn phase_count(&self) -> u16 {
        u16::from(self.model.stepper_phase_count.max(2))
    }

    /// Returns the steps by which the coil phase can lead the end stop before the
    /// rotor slips by one electrical cycle.
    fn largest_phase_lead(&self) -> u16 {
        self.phase_count() / 2
    }

    /// Returns the time of one rotor step in nanoseconds.
    fn rotor_step_nanoseconds(&self) -> u64 {
        (self.model.rotor_step_time_nanoseconds / u64::from(self.steps_per_cylinder())).max(1)
    }

    /// Returns the step at which the rotor rests after the started pulse: the coil
    /// phase limited to the travel of the carriage.
    fn rest_step(&self, carriage: &CarriageState) -> u16 {
        carriage.phase_step.min(self.last_step())
    }

    /// Returns the rotor position at `now`. The first step starts with the pulse.
    fn rotor_at(&self, now: u64) -> u16 {
        let carriage = self.carriage_at(now);
        let Some(start) = carriage.pulse_start_nanoseconds else {
            return carriage.rotor_step;
        };
        let rest = self.rest_step(&carriage);
        if now < start {
            return carriage.rotor_step;
        }
        let distance = rest.abs_diff(carriage.rotor_step);
        let started = (now - start) / self.rotor_step_nanoseconds() + 1;
        let steps = started.min(u64::from(distance)) as u16;
        if rest >= carriage.rotor_step {
            carriage.rotor_step + steps
        } else {
            carriage.rotor_step - steps
        }
    }

    /// Returns the cylinder of a rotor step.
    fn cylinder_of(&self, step: u16) -> u8 {
        (step / self.steps_per_cylinder()) as u8
    }

    /// Returns the recorded bytes per second of a medium density in a
    /// recording mode.
    pub fn bytes_per_second(&self, density: MediaDensity, encoding: TrackEncoding) -> u32 {
        let bits_per_second = match density {
            MediaDensity::High => self.model.high_density_bits_per_second,
            MediaDensity::Double => self.model.double_density_bits_per_second,
        };
        bits_per_second / encoding.bits_per_byte()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH_DENSITY_MFM_BYTES_PER_SECOND: u32 = 62_500;

    fn uniform_sectors(
        encoding: TrackEncoding,
        count: usize,
        size_code: u8,
    ) -> Vec<RecordedSector> {
        vec![
            RecordedSector {
                encoding,
                size_code,
                data_length: 128 << size_code,
            };
            count
        ]
    }

    #[test]
    fn spindle_at_speed_counts_one_index_pulse_per_revolution() {
        let spindle = Spindle::at_speed(FD1155D.high_density_revolution_nanoseconds, 0, 0);
        assert_eq!(spindle.position_at(0), 0);
        assert_eq!(
            spindle.position_at(FD1155D.high_density_revolution_nanoseconds)
                / POSITION_UNITS_PER_REVOLUTION,
            1
        );
        assert_eq!(
            spindle.position_at(FD1155D.high_density_revolution_nanoseconds - 1)
                / POSITION_UNITS_PER_REVOLUTION,
            0
        );
        assert_eq!(
            spindle.time_at_position(3 * POSITION_UNITS_PER_REVOLUTION),
            Some(3 * FD1155D.high_density_revolution_nanoseconds)
        );
    }

    #[test]
    fn spindle_at_speed_ignores_the_spin_up_time() {
        let spindle = Spindle::at_speed(
            FD1155D.high_density_revolution_nanoseconds,
            FD1155D.spin_up_nanoseconds,
            FD1155D.coast_down_nanoseconds,
        );
        let half_revolution = FD1155D.high_density_revolution_nanoseconds / 2;
        assert_eq!(
            spindle.position_at(half_revolution),
            POSITION_UNITS_PER_REVOLUTION / 2
        );
    }

    #[test]
    fn spindle_spin_up_is_slow_first_then_at_speed() {
        let mut spindle = Spindle::stopped(
            FD1155D.high_density_revolution_nanoseconds,
            FD1155D.spin_up_nanoseconds,
            FD1155D.coast_down_nanoseconds,
        );
        assert_eq!(spindle.position_at(1_000_000), 0);
        assert_eq!(spindle.time_at_position(1), None);
        spindle.start_motor(1_000_000);
        let ramp_end = 1_000_000 + FD1155D.spin_up_nanoseconds;
        let ramp_travel = spindle.position_at(ramp_end);
        let full_speed_travel =
            spindle.position_at(ramp_end + FD1155D.spin_up_nanoseconds) - ramp_travel;
        assert!(full_speed_travel.abs_diff(2 * ramp_travel) <= 64);

        let mut previous = 0;
        for step in 0..100 {
            let now = 1_000_000 + step * 10_000_000;
            let position = spindle.position_at(now);
            assert!(position >= previous);
            previous = position;
        }
    }

    #[test]
    fn spindle_time_at_position_inverts_position_at() {
        let mut spindle = Spindle::stopped(
            FD1155D.high_density_revolution_nanoseconds,
            FD1155D.spin_up_nanoseconds,
            FD1155D.coast_down_nanoseconds,
        );
        spindle.start_motor(5_000);
        for position in [
            1,
            POSITION_UNITS_PER_REVOLUTION / 7,
            POSITION_UNITS_PER_REVOLUTION,
            3 * POSITION_UNITS_PER_REVOLUTION + 12_345,
            40 * POSITION_UNITS_PER_REVOLUTION,
        ] {
            let time = spindle.time_at_position(position).unwrap();
            assert!(spindle.position_at(time) >= position);
            assert!(spindle.position_at(time - 1) < position);
        }
    }

    #[test]
    fn weak_reads_cycle_through_the_copies_across_a_state_round_trip() {
        let mut drive = FloppyDrive::spinning(FD1155D);
        assert_eq!(drive.read_weak_copy(4, 2, 3), 0);
        assert_eq!(drive.read_weak_copy(4, 2, 3), 1);

        let encoded = save_state::encode_runtime_state(&drive.capture_state());
        let decoded =
            save_state::decode_runtime_state::<FloppyDriveState>(&encoded, 1 << 16).unwrap();
        let mut restored = FloppyDrive::spinning(FD1155D);
        restored.restore_state(decoded);

        assert_eq!(restored.read_weak_copy(4, 2, 3), 2);
        assert_eq!(restored.read_weak_copy(4, 2, 3), 0);
    }

    #[test]
    fn alternating_reads_of_two_weak_sectors_cycle_each_sector_through_its_copies() {
        let mut drive = FloppyDrive::spinning(FD1155D);
        let copies: Vec<(usize, usize)> = (0..2)
            .map(|_| (drive.read_weak_copy(0, 4, 2), drive.read_weak_copy(0, 5, 2)))
            .collect();
        assert_eq!(copies, [(0, 0), (1, 1)]);
    }

    #[test]
    fn media_change_restarts_the_weak_reads_at_the_first_copy() {
        let mut drive = FloppyDrive::spinning(FD1155D);
        assert_eq!(drive.read_weak_copy(0, 0, 2), 0);
        drive.change_medium();
        assert_eq!(drive.read_weak_copy(0, 0, 2), 0);
        assert_eq!(drive.read_weak_copy(0, 0, 2), 1);
    }

    #[test]
    fn state_beyond_the_time_and_position_limit_fails_validation() {
        let drive = FloppyDrive::spinning(FD1155D);
        let valid = drive.capture_state();
        assert!(drive.validate_state(&valid).is_ok());
        let mut far_position = valid.clone();
        far_position.spindle.reference_position = u64::MAX - 1;
        far_position.spindle.reference_speed = 0;
        let mut far_time = valid.clone();
        far_time.spindle.reference_nanoseconds = MAX_STATE_TIME_OR_POSITION + 1;
        let mut too_fast = valid.clone();
        too_fast.spindle.reference_speed = FULL_SPEED + 1;
        let last_step = u16::from(FD1155D.last_cylinder);
        let far_time_of_head_or_pulse = Some(MAX_STATE_TIME_OR_POSITION + 1);
        let mut past_last_cylinder = valid.clone();
        past_last_cylinder.carriage = CarriageState::at_rest(last_step + 1);
        let mut far_pulse = valid.clone();
        far_pulse.carriage.pulse_start_nanoseconds = far_time_of_head_or_pulse;
        let mut far_phase = valid.clone();
        far_phase.carriage.rotor_step = last_step;
        far_phase.carriage.phase_step = last_step + 3;
        let mut two_cylinders_in_one_pulse = valid.clone();
        two_cylinders_in_one_pulse.carriage.phase_step = 2;
        let mut far_head_settle = valid.clone();
        far_head_settle.head.settle_until_nanoseconds = MAX_STATE_TIME_OR_POSITION + 1;
        let mut far_head_lift = valid.clone();
        far_head_lift.head.lifted_from_nanoseconds = far_time_of_head_or_pulse;
        let mut unknown_speed = valid.clone();
        unknown_speed.spindle.revolution_nanoseconds = 0;
        let mut far_signal_start = valid.clone();
        far_signal_start.signal_start_nanoseconds = FD1155D.signal_hold_nanoseconds + 1;
        for state in [
            far_position,
            far_time,
            too_fast,
            past_last_cylinder,
            far_pulse,
            far_phase,
            two_cylinders_in_one_pulse,
            far_head_settle,
            far_head_lift,
            unknown_speed,
            far_signal_start,
        ] {
            assert!(drive.validate_state(&state).is_err(), "{state:?}");
        }
    }

    #[test]
    fn spindle_reports_the_start_of_its_full_speed() {
        let mut drive = FloppyDrive::stopped(FD1155D);
        assert_eq!(drive.spindle().full_speed_from(), None);
        drive.start_motor(1_000);
        let spin_up = FD1155D.spin_up_nanoseconds;
        assert_eq!(drive.spindle().full_speed_from(), Some(1_000 + spin_up));
        drive.stop_motor(2_000 + spin_up);
        assert_eq!(drive.spindle().full_speed_from(), None);
    }

    #[test]
    fn spindle_coasts_down_to_standstill_after_the_motor_stops() {
        let mut spindle = Spindle::at_speed(
            FD1155D.high_density_revolution_nanoseconds,
            FD1155D.spin_up_nanoseconds,
            FD1155D.coast_down_nanoseconds,
        );
        let stop = 10 * FD1155D.high_density_revolution_nanoseconds;
        spindle.stop_motor(stop);
        let at_stop = spindle.position_at(stop);
        let coast_end = stop + FD1155D.coast_down_nanoseconds;
        let coast_travel = spindle.position_at(coast_end) - at_stop;
        let full_speed_travel =
            spindle.position_at(stop + FD1155D.coast_down_nanoseconds / 2) - at_stop;
        let half_coast_at_full_speed = u128::from(FD1155D.coast_down_nanoseconds / 2)
            * u128::from(POSITION_UNITS_PER_REVOLUTION)
            / u128::from(FD1155D.high_density_revolution_nanoseconds);
        assert!(u128::from(full_speed_travel) < half_coast_at_full_speed);
        assert!(u128::from(coast_travel).abs_diff(half_coast_at_full_speed) <= 64);
        assert_eq!(
            spindle.position_at(coast_end + 5_000_000_000),
            at_stop + coast_travel
        );
        assert_eq!(spindle.time_at_position(at_stop + coast_travel + 1), None);
        let reachable = at_stop + coast_travel / 2;
        let time = spindle.time_at_position(reachable).unwrap();
        assert!(spindle.position_at(time) >= reachable);
        assert!(spindle.position_at(time - 1) < reachable);
    }

    #[test]
    fn spindle_restarted_during_the_coast_down_ramps_up_from_its_speed() {
        let mut spindle = Spindle::at_speed(
            FD1155D.high_density_revolution_nanoseconds,
            FD1155D.spin_up_nanoseconds,
            FD1155D.coast_down_nanoseconds,
        );
        spindle.stop_motor(0);
        let restart = FD1155D.coast_down_nanoseconds / 2;
        spindle.start_motor(restart);
        assert_eq!(spindle.state().reference_speed, FULL_SPEED / 2);
        let ramp_end = restart + FD1155D.spin_up_nanoseconds / 2;
        let after = spindle.position_at(ramp_end + FD1155D.high_density_revolution_nanoseconds)
            - spindle.position_at(ramp_end);
        assert!(after.abs_diff(POSITION_UNITS_PER_REVOLUTION) <= 64);
    }

    /// Sends `count` inward step pulses `period` apart from drive time 0 and
    /// returns the drive time of the last pulse.
    fn pulse_inward(drive: &mut FloppyDrive, count: u64, period: u64) -> u64 {
        for pulse in 0..count {
            drive.step_pulse(pulse * period, StepDirection::Inward);
        }
        (count - 1) * period
    }

    /// Returns the cylinder under the head at `now`.
    fn cylinder_at(drive: &FloppyDrive, now: u64) -> u8 {
        drive.cylinder_of(drive.rotor_at(now))
    }

    #[test]
    fn carriage_follows_pulses_at_the_rotor_step_time() {
        let mut drive = FloppyDrive::spinning(FD1155D);
        let period = FD1155D.rotor_step_time_nanoseconds;
        let last = pulse_inward(&mut drive, 5, period);
        assert_eq!(cylinder_at(&drive, last), 5);
        assert_eq!(drive.resting_cylinder(), 5);
        assert_eq!(drive.settle_until(), last + FD1155D.step_settle_nanoseconds);
    }

    #[test]
    fn a_pulse_waits_for_the_step_before_it_and_further_pulses_are_lost() {
        let period = FD1155D.rotor_step_time_nanoseconds;
        let mut drive = FloppyDrive::spinning(FD1155D);
        for time in [0, 1_000_000, 2_000_000] {
            drive.step_pulse(time, StepDirection::Inward);
        }
        assert_eq!(cylinder_at(&drive, 0), 1);
        assert_eq!(cylinder_at(&drive, period - 1), 1, "the second step waits");
        assert_eq!(cylinder_at(&drive, period), 2);
        assert_eq!(drive.resting_cylinder(), 2, "the third pulse is lost");
        assert_eq!(
            drive.settle_until(),
            period + FD1155D.step_settle_nanoseconds
        );
        drive.step_pulse(period, StepDirection::Inward);
        assert_eq!(cylinder_at(&drive, 2 * period), 3);
    }

    #[test]
    fn an_opposite_pulse_waits_like_any_other_pulse() {
        for model in [FD1155D, FD235HG, JU312, F353] {
            let mut drive = FloppyDrive::spinning(model);
            drive.place_head(10);
            for (time, direction) in [
                (0, StepDirection::Inward),
                (1_000_000, StepDirection::Outward),
                (2_000_000, StepDirection::Inward),
                (2_200_000, StepDirection::Inward),
            ] {
                drive.step_pulse(time, direction);
            }
            let period = model.rotor_step_time_nanoseconds;
            assert_eq!(cylinder_at(&drive, period - 1), 11);
            assert_eq!(drive.resting_cylinder(), 10);
            let last_step = model.stepper_steps_per_cylinder - 1;
            assert_eq!(
                drive.settle_until(),
                period + u64::from(last_step) * period / 2 + model.step_settle_nanoseconds
            );
        }
    }

    #[test]
    fn a_pulse_against_the_end_stop_takes_the_time_of_a_step() {
        for model in [FD1155D, FD235HG, JU312, F353] {
            let mut drive = FloppyDrive::spinning(model);
            drive.place_head(model.last_cylinder);
            for time in [0, 1_000_000, 2_000_000] {
                drive.step_pulse(time, StepDirection::Inward);
            }
            let state = drive.capture_state().carriage;
            assert_eq!(state.waiting_pulse, Some(StepDirection::Inward));
            assert_eq!(state.pulse_start_nanoseconds, Some(0));
            let period = model.rotor_step_time_nanoseconds;
            drive.step_pulse(period, StepDirection::Inward);
            let state = drive.capture_state().carriage;
            assert_eq!(state.pulse_start_nanoseconds, Some(period));
            assert_eq!(
                drive.resting_cylinder(),
                model.last_cylinder - u8::from(model == FD1155D || model == F353)
            );
        }
    }

    #[test]
    fn the_head_of_a_drive_lifts_after_the_head_lift_time() {
        const UNLOAD: u64 = 100_000_000;
        let settle = FD1155D.head_load_settle_nanoseconds;
        let lifted = UNLOAD + FD1155D.head_lift_nanoseconds;
        for (load, readable) in [(lifted - 1, settle), (lifted, lifted + settle)] {
            let mut drive = FloppyDrive::spinning(FD1155D);
            drive.load_head(0);
            drive.unload_head(UNLOAD);
            drive.unload_head(UNLOAD + 1);
            let mut restored = FloppyDrive::spinning(FD1155D);
            restored.restore_state(drive.capture_state());
            restored.load_head(load);
            assert_eq!(restored.readable_at(), readable, "load at {load}");
        }
    }

    #[test]
    fn fast_steps_end_on_the_measured_cylinders() {
        const DISTANCES: [u64; 18] = [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 15, 18, 21, 25, 30, 35, 40,
        ];
        let measured: [(u64, [u8; 18]); 2] = [
            (
                1_023_722,
                [1, 2, 2, 3, 3, 3, 4, 4, 4, 5, 5, 6, 8, 9, 10, 12, 14, 15],
            ),
            (
                2_047_444,
                [1, 2, 3, 4, 4, 5, 6, 6, 7, 8, 9, 11, 14, 16, 19, 22, 26, 29],
            ),
        ];
        for (period, cylinders) in measured {
            for (distance, cylinders) in DISTANCES.into_iter().zip(cylinders) {
                for (start, direction, end) in [
                    (20, StepDirection::Inward, 20 + cylinders),
                    (60, StepDirection::Outward, 60 - cylinders),
                ] {
                    let mut drive = FloppyDrive::spinning(FD1155D);
                    drive.place_head(start);
                    for pulse in 0..distance {
                        drive.step_pulse(pulse * period, direction);
                    }
                    assert_eq!(drive.resting_cylinder(), end, "{distance} at {period} ns");
                }
            }
        }
    }

    #[test]
    fn a_seek_past_the_end_stop_returns_to_the_measured_cylinder() {
        const PERIOD: u64 = 6_000_000;
        for (target, measured) in [(79, 76), (81, 76), (83, 76), (85, 72)] {
            let mut drive = FloppyDrive::spinning(FD1155D);
            drive.place_head(76);
            let distance = target - 76;
            for pulse in 0..distance {
                drive.step_pulse(pulse * PERIOD, StepDirection::Inward);
            }
            for pulse in distance..2 * distance {
                drive.step_pulse(pulse * PERIOD, StepDirection::Outward);
            }
            assert_eq!(drive.resting_cylinder(), measured, "target {target}");
        }
    }

    #[test]
    fn carriage_stops_at_cylinder_0_and_at_the_last_cylinder() {
        let mut drive = FloppyDrive::spinning(FD1155D);
        let period = FD1155D.rotor_step_time_nanoseconds;
        assert!(drive.at_track_zero(0));
        for pulse in 0..10 {
            drive.step_pulse(pulse * period, StepDirection::Outward);
            assert!(drive.at_track_zero(pulse * period), "outward pulse {pulse}");
        }
        assert_eq!(drive.resting_cylinder(), 0);
        drive.step_pulse(10 * period, StepDirection::Inward);
        assert_eq!(cylinder_at(&drive, 11 * period), 1);
        let mut drive = FloppyDrive::spinning(FD1155D);
        let last = pulse_inward(&mut drive, u64::from(FD1155D.last_cylinder) + 2, period);
        assert_eq!(cylinder_at(&drive, last), FD1155D.last_cylinder);
        drive.place_head(200);
        assert_eq!(drive.resting_cylinder(), FD1155D.last_cylinder);
    }

    /// Sends 40 step pulses `period` apart from rest at `start` and returns the
    /// cylinder on which the FD-235HG comes to rest.
    fn fd235hg_seek_end(start: u8, direction: StepDirection, period: u64) -> u8 {
        let mut drive = FloppyDrive::spinning(FD235HG);
        drive.place_head(start);
        for pulse in 0..40 {
            drive.step_pulse(pulse * period, direction);
        }
        drive.resting_cylinder()
    }

    #[test]
    fn fd235hg_carriage_reproduces_the_measured_end_cylinders() {
        for period in [2_270_000, 2_300_000, 2_500_000, 3_000_000, 4_000_000] {
            assert_eq!(fd235hg_seek_end(0, StepDirection::Inward, period), 40);
            assert_eq!(fd235hg_seek_end(60, StepDirection::Outward, period), 20);
        }
    }

    #[test]
    fn fd235hg_carriage_stops_at_cylinder_81_and_settles_after_the_last_step() {
        let mut drive = FloppyDrive::spinning(FD235HG);
        drive.place_head(76);
        for pulse in 0..8 {
            drive.step_pulse(pulse * 10_000_000, StepDirection::Inward);
        }
        assert_eq!(drive.resting_cylinder(), 81);

        let mut drive = FloppyDrive::spinning(FD235HG);
        let last = pulse_inward(&mut drive, 70, 3_000_000);
        assert_eq!(drive.resting_cylinder(), 70);
        assert_eq!(drive.settle_until(), last + 14_600_000);
    }

    #[test]
    fn fd235hg_withholds_the_index_until_the_head_settled_after_a_step() {
        const REVOLUTION: u64 = 166_666_000;
        const STEP: u64 = REVOLUTION - 5_000_000;
        let gateless = DriveModel {
            index_waits_for_step_settle: false,
            ..FD235HG
        };
        for (model, start) in [(FD235HG, STEP + 14_600_000), (gateless, 0)] {
            let mut drive = FloppyDrive::spinning(model);
            assert_eq!(drive.index_start(), Some(0));
            drive.step_pulse(STEP, StepDirection::Inward);
            assert_eq!(drive.index_start(), Some(start));
            assert_eq!(drive.signal_start(), Some(0), "the drive stays ready");
            assert_eq!(
                drive.index_count_position(STEP),
                drive.spindle().position_at(start.max(STEP))
            );
        }
    }

    #[test]
    fn a_drive_with_40_cylinders_stops_at_cylinder_41_and_reads_at_250_kbit_per_second() {
        for model in [YD580, YD625, JU312] {
            let mut drive = FloppyDrive::spinning(model);
            pulse_inward(&mut drive, 50, 6_000_000);
            assert_eq!(drive.resting_cylinder(), 41);
            assert_eq!(
                drive.bytes_per_second(MediaDensity::Double, TrackEncoding::Mfm),
                31_250
            );
        }
    }

    #[test]
    fn a_seek_with_two_steps_per_cylinder_arrives_at_the_rotor_step_time() {
        for model in [YD580, YD625, JU312] {
            assert_eq!(model.stepper_steps_per_cylinder, 2);
            let period = model.rotor_step_time_nanoseconds;
            let mut drive = FloppyDrive::spinning(model);
            let last = pulse_inward(&mut drive, 30, period);
            let arrival = last + period / 2;
            assert_eq!(drive.resting_cylinder(), 30);
            assert_eq!(cylinder_at(&drive, arrival - 1), 29);
            assert_eq!(cylinder_at(&drive, arrival), 30);
            assert_eq!(
                drive.settle_until(),
                arrival + model.step_settle_nanoseconds
            );
        }
    }

    /// Pauses the motor of a spindle at full speed for `pause` nanoseconds and
    /// returns the delay of the index after the restart in nanoseconds.
    fn fd235hg_restart_delay(pause: u64) -> u64 {
        let revolution = FD235HG.high_density_revolution_nanoseconds;
        let mut spindle = Spindle::at_speed(
            revolution,
            FD235HG.spin_up_nanoseconds,
            FD235HG.coast_down_nanoseconds,
        );
        spindle.stop_motor(revolution);
        spindle.start_motor(revolution + pause);
        let revolutions = 20;
        let index = spindle
            .time_at_position(revolutions * POSITION_UNITS_PER_REVOLUTION)
            .unwrap();
        index - revolutions * revolution
    }

    #[test]
    fn fd235hg_restart_delays_the_index_as_measured() {
        let short_pause = fd235hg_restart_delay(20_000_000);
        assert!(
            (1_000_000..=6_200_000).contains(&short_pause),
            "delay {short_pause} after a pause of 20 ms"
        );
        for pause in [1_000_000_000, 2_000_000_000] {
            let delay = fd235hg_restart_delay(pause);
            assert!(
                (pause - 12_000_000..=pause).contains(&delay),
                "delay {delay} after a pause of {pause}"
            );
        }
    }

    #[test]
    fn high_density_track_holds_10416_byte_cells() {
        let spindle = Spindle::at_speed(FD1155D.high_density_revolution_nanoseconds, 0, 0);
        assert_eq!(
            spindle.cells_per_revolution(HIGH_DENSITY_MFM_BYTES_PER_SECOND),
            10_416
        );
        let cell = spindle.cell_position(1, HIGH_DENSITY_MFM_BYTES_PER_SECOND);
        let time = spindle.time_at_position(cell).unwrap();
        assert!(time.abs_diff(16_000) <= 1);
    }

    #[test]
    fn a_signal_start_past_the_hold_from_the_spindle_reference_fails_validation() {
        const START: u64 = 1_000_000_000;
        let mut drive = FloppyDrive::stopped(FD235HG);
        drive.start_motor(START);
        let mut state = drive.capture_state();
        assert_eq!(state.signal_start_nanoseconds, START + 484_200_000);
        assert!(drive.validate_state(&state).is_ok());
        state.signal_start_nanoseconds += 1;
        assert!(drive.validate_state(&state).is_err());
    }

    /// Every selection of a media density and an access mode.
    const SELECTIONS: [(MediaDensity, AccessMode); 4] = [
        (MediaDensity::High, AccessMode::Standard),
        (MediaDensity::High, AccessMode::HighCapacity),
        (MediaDensity::Double, AccessMode::Standard),
        (MediaDensity::Double, AccessMode::HighCapacity),
    ];

    /// Revolution time at 360 rpm.
    const FAST: u64 = 166_666_000;

    /// Revolution time at 300 rpm.
    const SLOW: u64 = 200_000_000;

    #[test]
    fn the_revolution_time_follows_the_selection_and_the_sensed_disk() {
        use MediaDensity::{Double, High};
        let every_disk = [None, Some(High), Some(Double)];
        for (model, disks, expected) in [
            (FD1155D, &every_disk[..], [FAST; 4]),
            (FD1155D_DUAL_SPEED, &every_disk, [FAST, FAST, SLOW, SLOW]),
            (YD580, &every_disk, [SLOW; 4]),
            (YD625, &every_disk, [SLOW; 4]),
            (JU312, &every_disk, [SLOW; 4]),
            (F353, &every_disk, [SLOW; 4]),
            (MFD11W, &every_disk, [SLOW; 4]),
            (FD55GFR, &every_disk, [FAST; 4]),
            (FD55GFR_DUAL_SPEED, &every_disk, [FAST, FAST, SLOW, SLOW]),
            (FD235HG, &[Some(High)], [FAST, SLOW, SLOW, SLOW]),
            (FD235HG, &[Some(Double)], [SLOW; 4]),
        ] {
            for &disk in disks {
                for ((density, access_mode), expected) in SELECTIONS.into_iter().zip(expected) {
                    let mut drive = FloppyDrive::spinning(model);
                    drive.select_speed(density, access_mode, disk, 0);
                    assert_eq!(
                        drive.spindle().revolution_nanoseconds(),
                        expected,
                        "{density:?} {access_mode:?} {disk:?}"
                    );
                    assert!(
                        drive
                            .spindle()
                            .position_at(expected)
                            .abs_diff(POSITION_UNITS_PER_REVOLUTION)
                            <= 1
                    );
                }
            }
        }
    }

    #[test]
    fn an_empty_fd235hg_keeps_its_speed() {
        for (present, revolution) in [
            (AccessMode::Standard, FAST),
            (AccessMode::HighCapacity, SLOW),
        ] {
            for (density, access_mode) in SELECTIONS {
                let mut drive = FloppyDrive::spinning(FD235HG);
                let disk = Some(MediaDensity::High);
                drive.run_at_selected_speed(MediaDensity::High, present, disk, 0);
                drive.select_speed(density, access_mode, None, 1_000_000);
                assert_eq!(drive.spindle().revolution_nanoseconds(), revolution);
                assert_eq!(drive.signal_start(), Some(0));
            }
        }
    }

    #[test]
    fn a_motor_start_holds_the_signals_until_the_disk_has_full_speed() {
        const START: u64 = 1_000_000_000;
        const HOLD: u64 = 484_200_000;
        const SHORT_PAUSE: u64 = 50_000_000;
        let mut drive = FloppyDrive::stopped(FD235HG);
        assert_eq!(drive.signal_start(), None);
        drive.start_motor(START);
        let signal_start = START + HOLD;
        assert_eq!(drive.signal_start(), Some(signal_start));
        drive.start_motor(START + 1_000_000);
        assert_eq!(drive.signal_start(), Some(signal_start), "the motor runs");
        let travelled = drive.spindle().position_at(signal_start + SLOW)
            - drive.spindle().position_at(signal_start);
        assert!(travelled.abs_diff(POSITION_UNITS_PER_REVOLUTION) <= 1);

        let mut drive = FloppyDrive::spinning(FD235HG);
        assert_eq!(drive.signal_start(), Some(0));
        drive.stop_motor(START);
        assert_eq!(drive.signal_start(), None);
        drive.start_motor(START + SHORT_PAUSE);
        assert_eq!(drive.signal_start(), Some(START + SHORT_PAUSE + HOLD));
    }

    #[test]
    fn only_a_change_of_the_revolution_time_with_a_running_motor_holds_the_signals() {
        use AccessMode::{HighCapacity, Standard};
        use MediaDensity::{Double, High};
        const CHANGE: u64 = 1_000_000_000;
        let held = CHANGE + 484_200_000;
        for (disk, before, after, signal_start) in [
            (High, (High, Standard), (High, HighCapacity), held),
            (High, (High, HighCapacity), (High, Standard), held),
            (High, (Double, Standard), (High, Standard), held),
            (High, (High, Standard), (High, Standard), 0),
            (High, (High, HighCapacity), (Double, Standard), 0),
            (Double, (High, HighCapacity), (Double, Standard), 0),
            (Double, (High, Standard), (Double, Standard), 0),
            (Double, (Double, Standard), (High, Standard), 0),
            (Double, (High, Standard), (High, HighCapacity), 0),
        ] {
            let mut drive = FloppyDrive::spinning(FD235HG);
            drive.run_at_selected_speed(before.0, before.1, Some(disk), 0);
            drive.select_speed(after.0, after.1, Some(disk), CHANGE);
            drive.select_speed(after.0, after.1, Some(disk), CHANGE + 1_000_000);
            assert_eq!(
                drive.signal_start(),
                Some(signal_start),
                "{disk:?} disk from {before:?} to {after:?}"
            );
        }

        let mut drive = FloppyDrive::stopped(FD235HG);
        drive.select_speed(High, Standard, Some(High), CHANGE);
        assert_eq!(drive.signal_start(), None);
        drive.start_motor(2 * CHANGE);
        assert_eq!(drive.signal_start(), Some(2 * CHANGE + 484_200_000));
    }

    #[test]
    fn a_drive_without_a_hold_gives_its_signals_at_all_times() {
        let mut drive = FloppyDrive::stopped(DriveModel {
            signal_hold_nanoseconds: 0,
            ..FD1155D_DUAL_SPEED
        });
        assert_eq!(drive.signal_start(), Some(0));
        drive.start_motor(1_000_000);
        assert_eq!(drive.signal_start(), Some(0));
        drive.select_speed(MediaDensity::High, AccessMode::Standard, None, 2_000_000);
        assert_eq!(drive.signal_start(), Some(0));
        drive.stop_motor(3_000_000);
        assert_eq!(drive.signal_start(), Some(0));
    }

    #[test]
    fn a_drive_runs_at_the_selected_speed_at_once() {
        const START: u64 = 300_000_000;
        for mut drive in [
            FloppyDrive::spinning(FD235HG),
            FloppyDrive::stopped(FD235HG),
        ] {
            let position = drive.spindle().position_at(START);
            let disk = Some(MediaDensity::High);
            drive.run_at_selected_speed(MediaDensity::High, AccessMode::Standard, disk, START);
            assert_eq!(drive.signal_start(), Some(0));
            assert_eq!(drive.spindle().position_at(START), position);
            assert_eq!(
                drive.spindle().position_at(START + FAST),
                position + POSITION_UNITS_PER_REVOLUTION
            );
        }
    }

    #[test]
    fn a_restored_drive_keeps_its_speed_and_its_signal_hold() {
        let mut drive = FloppyDrive::spinning(FD235HG);
        let disk = Some(MediaDensity::High);
        drive.select_speed(MediaDensity::High, AccessMode::Standard, disk, 1_000_000);
        let encoded = save_state::encode_runtime_state(&drive.capture_state());
        let state =
            save_state::decode_runtime_state::<FloppyDriveState>(&encoded, 1 << 16).unwrap();
        let mut restored = FloppyDrive::stopped(FD235HG);
        assert!(restored.validate_state(&state).is_ok());
        restored.restore_state(state);
        assert_eq!(restored, drive);
    }

    #[test]
    fn the_position_is_continuous_across_a_speed_change() {
        let spin_up = FD1155D_DUAL_SPEED.spin_up_nanoseconds;
        for change in [spin_up / 2, spin_up + 123_456_789] {
            let mut drive = FloppyDrive::stopped(FD1155D_DUAL_SPEED);
            drive.start_motor(0);
            let before = drive.spindle().position_at(change);
            drive.select_speed(MediaDensity::High, AccessMode::Standard, None, change);
            assert_eq!(drive.spindle().position_at(change), before);

            let at_speed = change + spin_up;
            let revolution = FD1155D_DUAL_SPEED.high_density_revolution_nanoseconds;
            let travelled = drive.spindle().position_at(at_speed + revolution)
                - drive.spindle().position_at(at_speed);
            assert!(travelled.abs_diff(POSITION_UNITS_PER_REVOLUTION) <= 1);

            let back = at_speed + revolution;
            let before = drive.spindle().position_at(back);
            drive.select_speed(MediaDensity::Double, AccessMode::Standard, None, back);
            assert_eq!(drive.spindle().position_at(back), before);
        }
    }

    #[test]
    fn fd1155d_bytes_per_second_follow_density_and_encoding() {
        let drive = FloppyDrive::spinning(FD1155D);
        assert_eq!(
            drive.bytes_per_second(MediaDensity::High, TrackEncoding::Mfm),
            62_500
        );
        assert_eq!(
            drive.bytes_per_second(MediaDensity::High, TrackEncoding::Fm),
            31_250
        );
        assert_eq!(
            drive.bytes_per_second(MediaDensity::Double, TrackEncoding::Mfm),
            37_500
        );
        assert_eq!(
            drive.bytes_per_second(MediaDensity::Double, TrackEncoding::Fm),
            18_750
        );
    }

    #[test]
    fn layout_of_eight_1024_byte_sectors_matches_the_pc9801vm2() {
        let layout = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 8, 3), 10_416);
        let sectors = layout.sectors();
        assert_eq!(sectors.len(), 8);
        assert_eq!(sectors[0].id_address_mark, 158);
        for pair in sectors.windows(2) {
            assert_eq!(pair[1].id_address_mark - pair[0].id_address_mark, 1202);
        }
        let index_gap = 10_416 - sectors[7].id_address_mark + sectors[0].id_address_mark;
        assert_eq!(index_gap, 2002);
        assert_eq!(sectors[0].id_field - sectors[0].id_address_mark, 4);
        assert_eq!(sectors[0].id_end - sectors[0].id_address_mark, 10);
        assert_eq!(sectors[0].data_start - sectors[0].id_end, 38);
        assert_eq!(sectors[0].data_end - sectors[0].data_start, 1024);
        assert_eq!(sectors[0].crc_end - sectors[0].data_end, 2);
    }

    #[test]
    fn layout_of_fifteen_512_byte_sectors_uses_gap3_84() {
        let layout = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 15, 2), 10_416);
        let sectors = layout.sectors();
        assert_eq!(
            sectors[1].id_address_mark - sectors[0].id_address_mark,
            574 + 84
        );
        assert!(sectors[14].crc_end < 10_416);
    }

    #[test]
    fn layout_of_eighteen_512_byte_sectors_fits_a_revolution_at_300_rpm() {
        let spindle = Spindle::at_speed(FD235HG.high_capacity_revolution_nanoseconds, 0, 0);
        let cells = spindle.cells_per_revolution(HIGH_DENSITY_MFM_BYTES_PER_SECOND);
        assert_eq!(cells, 12_500);
        let layout = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 18, 2), cells);
        let sectors = layout.sectors();
        assert_eq!(sectors[0].id_address_mark, 158);
        for pair in sectors.windows(2) {
            assert_eq!(pair[1].id_address_mark - pair[0].id_address_mark, 574 + 84);
        }
        assert_eq!(sectors[17].crc_end, 158 + 17 * 658 + 562);
        assert!(sectors[17].crc_end < cells);
    }

    #[test]
    fn layout_of_mixed_sizes_follows_each_data_length() {
        let sectors = [
            RecordedSector {
                encoding: TrackEncoding::Mfm,
                size_code: 1,
                data_length: 256,
            },
            RecordedSector {
                encoding: TrackEncoding::Mfm,
                size_code: 3,
                data_length: 1024,
            },
            RecordedSector {
                encoding: TrackEncoding::Mfm,
                size_code: 0,
                data_length: 128,
            },
        ];
        let layout = TrackLayout::standard(&sectors, 10_416);
        let placed = layout.sectors();
        assert_eq!(placed[0].data_end - placed[0].data_start, 256);
        assert_eq!(placed[1].data_end - placed[1].data_start, 1024);
        assert_eq!(placed[2].data_end - placed[2].data_start, 128);
        assert_eq!(placed[1].id_address_mark - placed[0].crc_end, 116 + 12);
    }

    #[test]
    fn layout_of_an_odd_count_shrinks_gap3_to_fit() {
        let layout = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 9, 3), 10_416);
        let sectors = layout.sectors();
        assert_eq!(sectors.len(), 9);
        assert!(sectors[8].crc_end <= 10_416);
        let gap3 = sectors[1].id_address_mark - sectors[0].crc_end - 12;
        assert!(gap3 < 116);
    }

    #[test]
    fn layout_of_an_overfull_track_scales_into_one_revolution() {
        let layout = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 12, 3), 10_416);
        let sectors = layout.sectors();
        assert!(sectors[11].crc_end <= 10_416);
        for pair in sectors.windows(2) {
            assert!(pair[1].id_address_mark > pair[0].crc_end);
        }
    }

    #[test]
    fn layout_of_an_overfull_track_keeps_the_time_from_the_index_to_the_first_id() {
        let fitting = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 5, 3), 6_250);
        let overfull = TrackLayout::standard(&uniform_sectors(TrackEncoding::Mfm, 7, 3), 6_250);
        assert!(overfull.sectors()[6].crc_end <= 6_250);
        let first_id_end = fitting.sectors()[0].id_end;
        assert!(first_id_end.abs_diff(overfull.sectors()[0].id_end) <= 5);
    }

    #[test]
    fn fm_layout_of_26_128_byte_sectors_fits_a_high_density_revolution() {
        let layout = TrackLayout::standard(&uniform_sectors(TrackEncoding::Fm, 26, 0), 5_208);
        let sectors = layout.sectors();
        assert_eq!(sectors[0].id_address_mark, 79);
        assert_eq!(sectors[1].id_address_mark - sectors[0].id_address_mark, 188);
        assert!(sectors[25].crc_end < 5_208);
    }

    #[test]
    fn layout_of_a_mixed_track_gives_each_sector_the_time_of_its_mode() {
        let sectors = [
            uniform_sectors(TrackEncoding::Fm, 3, 0),
            uniform_sectors(TrackEncoding::Mfm, 7, 3),
        ]
        .concat();
        let layout = TrackLayout::standard(&sectors, 10_416);
        let placed = layout.sectors();
        let id_marks: Vec<u32> = placed.iter().map(|sector| sector.id_address_mark).collect();
        assert_eq!(id_marks[..4], [2 * 79, 2 * 267, 2 * 455, 1286]);
        for pair in id_marks[3..].windows(2) {
            assert_eq!(pair[1] - pair[0], 1202);
        }
        assert_eq!(placed[0].data_end - placed[0].data_start, 2 * 128);
        assert_eq!(placed[3].data_end - placed[3].data_start, 1024);
        assert!(placed[9].crc_end <= 10_416);
    }

    #[test]
    fn layout_of_a_mixed_track_shrinks_gap3_to_fit() {
        let sectors = [
            uniform_sectors(TrackEncoding::Fm, 2, 0),
            uniform_sectors(TrackEncoding::Mfm, 26, 1),
        ]
        .concat();
        let layout = TrackLayout::standard(&sectors, 10_416);
        let placed = layout.sectors();
        assert!(placed[27].crc_end <= 10_416);
        assert_eq!(placed[27].data_end - placed[27].data_start, 256);
    }
}
