//! Timing of the controller and its drives.

// TODO: Add the variant `Rotational` with a `DriveModel` and the controller
//       latencies, for drives whose disk turns under the head.
/// Timing model of the drives, which a machine selects for its controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wd17xxTiming {
    /// Seeks and sector accesses end after fixed delays.
    FixedDelay(FixedDelayTiming),
}

/// Delays of [`Wd17xxTiming::FixedDelay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedDelayTiming {
    /// Time of the head movement of a seek, restore or step command.
    pub seek: FixedSeek,
    /// Time from a read or write command, or from the end of the previous
    /// record, to the start of the data transfer.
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
