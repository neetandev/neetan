//! Timing of the controller and its drives.

use crate::floppy_drive::{
    DriveModel, MediaDensity, TrackEncoding, disk_access::clock_cycles_to_nanoseconds,
};

/// Clock cycles of the controller in one bit period of the MFM data rate: the
/// controller runs at 2 MHz for 500 kbit/s and at 1 MHz for 250 kbit/s (FD179X-02
/// data sheet, page 1-72).
const CLOCK_CYCLES_PER_MFM_BIT: u32 = 4;

/// Timing model of the drives, which a machine selects for its controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wd17xxTiming {
    // TODO: Remove this variant when every machine passes a drive model.
    /// Seeks and sector accesses end after fixed delays.
    FixedDelay(FixedDelayTiming),
    /// Commands follow the turning disk and the head of a physical drive.
    Rotational(RotationalTiming),
}

/// Drive model and controller latencies of [`Wd17xxTiming::Rotational`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationalTiming {
    /// Model of the connected drives.
    pub drive: DriveModel,
    /// Latencies of the controller while it is set to high density.
    pub high_density: Wd17xxLatencies,
    /// Latencies of the controller while it is set to double density.
    pub double_density: Wd17xxLatencies,
}

impl RotationalTiming {
    /// Creates the timing of an FD179x, WD279x or MB8877 whose clock follows the
    /// data rates of `drive`.
    pub const fn fd179x(drive: DriveModel) -> Self {
        Self {
            high_density: Wd17xxLatencies::fd179x(
                drive.high_density_bits_per_second * CLOCK_CYCLES_PER_MFM_BIT,
            ),
            double_density: Wd17xxLatencies::fd179x(
                drive.double_density_bits_per_second * CLOCK_CYCLES_PER_MFM_BIT,
            ),
            drive,
        }
    }

    /// Returns the latencies at the clock of a media density.
    pub(super) fn latencies(&self, density: MediaDensity) -> &Wd17xxLatencies {
        match density {
            MediaDensity::High => &self.high_density,
            MediaDensity::Double => &self.double_density,
        }
    }
}

/// Latencies of the controller in nanoseconds at one clock rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wd17xxLatencies {
    /// Periods of the step pulses for the values 0 to 3 of the step rate bits
    /// of the command.
    pub step_period_nanoseconds: [u64; 4],
    /// Setup time of the direction signal before the first step pulse.
    pub direction_setup_nanoseconds: u64,
    /// Delay of the verify flag and of the E flag before the head load check.
    pub settle_nanoseconds: u64,
    /// Time from a command write until the status bits are valid in MFM. A
    /// command ends at the earliest after this time.
    pub mfm_status_nanoseconds: u64,
    /// Time from a command write until the status bits are valid in FM.
    pub fm_status_nanoseconds: u64,
}

impl Wd17xxLatencies {
    /// Calculates the latencies of an FD179x, WD279x or MB8877 at `clock_hz`.
    ///
    /// The data sheets state the times at 2 MHz:
    ///
    /// - Step periods 3, 6, 10 and 15 ms: MB8877A, page 4-32, table 1.
    /// - Direction setup 12 us: MB8877A, page 4-42.
    /// - Settle 15 ms: FD179X-02, page 1-61.
    /// - Status valid after 14 us in MFM and 28 us in FM: FD179X-02, page 1-69.
    pub const fn fd179x(clock_hz: u32) -> Self {
        Self {
            step_period_nanoseconds: [
                clock_cycles_to_nanoseconds(6_000, clock_hz),
                clock_cycles_to_nanoseconds(12_000, clock_hz),
                clock_cycles_to_nanoseconds(20_000, clock_hz),
                clock_cycles_to_nanoseconds(30_000, clock_hz),
            ],
            direction_setup_nanoseconds: clock_cycles_to_nanoseconds(24, clock_hz),
            settle_nanoseconds: clock_cycles_to_nanoseconds(30_000, clock_hz),
            mfm_status_nanoseconds: clock_cycles_to_nanoseconds(28, clock_hz),
            fm_status_nanoseconds: clock_cycles_to_nanoseconds(56, clock_hz),
        }
    }

    /// Returns the time from a command write until the status bits are valid.
    pub(super) fn status_nanoseconds(&self, encoding: TrackEncoding) -> u64 {
        match encoding {
            TrackEncoding::Mfm => self.mfm_status_nanoseconds,
            TrackEncoding::Fm => self.fm_status_nanoseconds,
        }
    }
}

/// Delays of [`Wd17xxTiming::FixedDelay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedDelayTiming {
    /// Time of the head movement of a seek, restore or step command.
    pub seek: FixedSeek,
    /// Time from a read or write command, or from the end of the previous
    /// record, to the start of the data transfer. Read Address starts at the
    /// next ID field and uses the delay only on a track without ID fields.
    pub sector_delay_nanoseconds: u64,
    /// Time between two index pulses.
    pub revolution_nanoseconds: u64,
}

/// Time of a head movement with fixed delays. The drives either take the same
/// time for every distance or a time for each cylinder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedSeek {
    /// The head reaches its target cylinder after this time in nanoseconds,
    /// whatever the distance.
    WholeSeek(u64),
    /// The head passes one cylinder in each step period. The array holds the
    /// periods in nanoseconds for the values 0 to 3 of the step rate bits of
    /// the command.
    EachStep([u64; 4]),
}
