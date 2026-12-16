//! Presence of the disks in the floppy drives of a machine.
//!
//! A drive holds no disk, a present disk, or a disk on its way. A disk that
//! replaces another one empties the drive first, like the removal of a
//! physical disk. A disk inserted while the machine runs stays on its way
//! until the arrival cycle. A disk inserted at power-on, or into a drive
//! without an insert delay, is present at once. The latest insert sets one
//! arrival cycle for every disk on its way. A drive reports only a present
//! disk.
//!
//! Every presence change returns its [`PresenceEdges`]. The machine maps them
//! onto its own drive signals and arms one scheduled event at
//! [`FloppyPresence::arrival_cycle`].

/// Largest number of drives a presence state tracks.
pub const MAX_DRIVES: usize = 8;

/// Machine cycle of the power-on. An insert at this cycle is present at once.
const POWER_ON_CYCLE: u64 = 0;

/// Presence changes of the drives caused by one operation (bit per drive).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresenceEdges {
    /// Drives whose present disk left the drive.
    pub removed: u8,
    /// Drives whose disk became present.
    pub arrived: u8,
}

impl PresenceEdges {
    /// Returns whether the operation changed no presence.
    pub const fn is_empty(self) -> bool {
        self.removed == 0 && self.arrived == 0
    }

    /// Returns whether the present disk of `drive` left the drive.
    pub const fn removed(self, drive: usize) -> bool {
        drive < MAX_DRIVES && self.removed & (1 << drive) != 0
    }

    /// Returns whether the disk of `drive` became present.
    pub const fn arrived(self, drive: usize) -> bool {
        drive < MAX_DRIVES && self.arrived & (1 << drive) != 0
    }
}

save_state::runtime_state! {
/// Presence of the disks in up to [`MAX_DRIVES`] floppy drives and the
/// arrival cycle of the disks on their way.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FloppyPresence {
    /// Drives with a present disk (bit per drive).
    present: u8,
    /// Drives with a disk on its way (bit per drive).
    arriving: u8,
    /// Machine cycle at which the disks on their way become present.
    arrival_cycle: Option<u64>,
}}

impl FloppyPresence {
    /// Creates a presence state with every drive empty.
    pub const fn new() -> Self {
        Self {
            present: 0,
            arriving: 0,
            arrival_cycle: None,
        }
    }

    /// Returns whether an insert at machine cycle `now` happens at power-on.
    pub const fn is_power_on(now: u64) -> bool {
        now == POWER_ON_CYCLE
    }

    /// Inserts a disk into `drive` at machine cycle `now`. The disk in the
    /// drive, present or on its way, leaves first. The new disk is present at
    /// once at power-on or with a zero `delay_cycles`. Otherwise it arrives
    /// `delay_cycles` after `now`, together with every other disk on its way.
    pub fn insert(&mut self, drive: usize, now: u64, delay_cycles: u64) -> PresenceEdges {
        if drive >= MAX_DRIVES {
            return PresenceEdges::default();
        }
        let mut edges = self.eject(drive);
        let mask = 1u8 << drive;
        if Self::is_power_on(now) || delay_cycles == 0 {
            self.present |= mask;
            edges.arrived |= mask;
        } else {
            self.arriving |= mask;
            self.arrival_cycle = Some(now.saturating_add(delay_cycles));
        }
        edges
    }

    /// Removes the disk of `drive`, present or on its way. The removal of the
    /// last disk on its way clears the arrival cycle.
    pub fn eject(&mut self, drive: usize) -> PresenceEdges {
        if drive >= MAX_DRIVES {
            return PresenceEdges::default();
        }
        let mask = 1u8 << drive;
        let removed = self.present & mask;
        self.present &= !mask;
        self.arriving &= !mask;
        if self.arriving == 0 {
            self.arrival_cycle = None;
        }
        PresenceEdges {
            removed,
            arrived: 0,
        }
    }

    /// Makes every disk on its way present when machine cycle `now` reached
    /// the arrival cycle. An earlier call changes nothing.
    pub fn complete_arrivals(&mut self, now: u64) -> PresenceEdges {
        match self.arrival_cycle {
            Some(cycle) if now >= cycle => {}
            Some(_) | None => return PresenceEdges::default(),
        }
        let arrived = self.arriving;
        self.present |= arrived;
        self.arriving = 0;
        self.arrival_cycle = None;
        PresenceEdges {
            removed: 0,
            arrived,
        }
    }

    /// Returns whether the disk of `drive` is present.
    pub const fn present(&self, drive: usize) -> bool {
        drive < MAX_DRIVES && self.present & (1 << drive) != 0
    }

    /// Returns whether a disk is on its way into `drive`.
    pub const fn arriving(&self, drive: usize) -> bool {
        drive < MAX_DRIVES && self.arriving & (1 << drive) != 0
    }

    /// Returns whether `drive` holds a disk, present or on its way.
    pub const fn holds_media(&self, drive: usize) -> bool {
        self.present(drive) || self.arriving(drive)
    }

    /// Returns the drives with a present disk (bit per drive).
    pub const fn present_mask(&self) -> u8 {
        self.present
    }

    /// Returns the machine cycle at which the disks on their way arrive.
    pub const fn arrival_cycle(&self) -> Option<u64> {
        self.arrival_cycle
    }

    /// Validates the state against the drives that hold a mounted image (bit
    /// per drive).
    pub fn validate(&self, mounted_mask: u8) -> Result<(), save_state::StateValidationError> {
        if self.present & self.arriving != 0
            || self.present | self.arriving != mounted_mask
            || self.arrival_cycle.is_some() != (self.arriving != 0)
        {
            return Err(save_state::StateValidationError::new(
                "floppy presence state is invalid",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Machine cycle of the inserts while the machine runs.
    const RUNTIME_CYCLE: u64 = 1_000;

    /// Insert delay of the tests in machine cycles.
    const DELAY_CYCLES: u64 = 500;

    #[test]
    fn power_on_insert_is_present_at_once() {
        let mut presence = FloppyPresence::new();
        let edges = presence.insert(0, 0, DELAY_CYCLES);
        assert_eq!(
            edges,
            PresenceEdges {
                removed: 0,
                arrived: 0x01
            }
        );
        assert!(presence.present(0));
        assert_eq!(presence.arrival_cycle(), None);
    }

    #[test]
    fn zero_delay_insert_is_present_at_once() {
        let mut presence = FloppyPresence::new();
        let edges = presence.insert(1, RUNTIME_CYCLE, 0);
        assert!(edges.arrived(1));
        assert!(presence.present(1));
        assert_eq!(presence.arrival_cycle(), None);
    }

    #[test]
    fn runtime_insert_arrives_after_the_delay() {
        let mut presence = FloppyPresence::new();
        let edges = presence.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        assert!(edges.is_empty());
        assert!(!presence.present(0));
        assert!(presence.arriving(0));
        assert!(presence.holds_media(0));
        let arrival = RUNTIME_CYCLE + DELAY_CYCLES;
        assert_eq!(presence.arrival_cycle(), Some(arrival));

        assert!(presence.complete_arrivals(arrival - 1).is_empty());
        assert!(presence.arriving(0));

        let edges = presence.complete_arrivals(arrival);
        assert_eq!(
            edges,
            PresenceEdges {
                removed: 0,
                arrived: 0x01
            }
        );
        assert!(presence.present(0));
        assert!(!presence.arriving(0));
        assert_eq!(presence.arrival_cycle(), None);
    }

    #[test]
    fn replacement_empties_the_drive_first() {
        let mut presence = FloppyPresence::new();
        presence.insert(0, 0, DELAY_CYCLES);
        let edges = presence.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        assert_eq!(
            edges,
            PresenceEdges {
                removed: 0x01,
                arrived: 0
            }
        );
        assert!(!presence.present(0));
        assert!(presence.arriving(0));
        assert_eq!(presence.present_mask(), 0);
    }

    #[test]
    fn replacement_at_power_on_reports_both_edges() {
        let mut presence = FloppyPresence::new();
        presence.insert(0, 0, DELAY_CYCLES);
        let edges = presence.insert(0, 0, DELAY_CYCLES);
        assert!(edges.removed(0));
        assert!(edges.arrived(0));
        assert!(presence.present(0));
    }

    #[test]
    fn eject_cancels_an_arrival() {
        let mut presence = FloppyPresence::new();
        presence.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        let edges = presence.eject(0);
        assert!(edges.is_empty(), "a disk on its way leaves unseen");
        assert!(!presence.holds_media(0));
        assert_eq!(presence.arrival_cycle(), None);
        assert!(
            presence
                .complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES)
                .is_empty()
        );
        assert!(!presence.present(0));
    }

    #[test]
    fn eject_of_a_present_disk_reports_the_removal() {
        let mut presence = FloppyPresence::new();
        presence.insert(2, 0, DELAY_CYCLES);
        let edges = presence.eject(2);
        assert_eq!(
            edges,
            PresenceEdges {
                removed: 0x04,
                arrived: 0
            }
        );
        assert!(presence.eject(2).is_empty(), "an empty drive stays empty");
    }

    #[test]
    fn latest_insert_sets_the_deadline_of_every_drive_on_its_way() {
        let mut presence = FloppyPresence::new();
        presence.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        let later = RUNTIME_CYCLE + 100;
        presence.insert(1, later, DELAY_CYCLES);
        assert_eq!(presence.arrival_cycle(), Some(later + DELAY_CYCLES));

        assert!(
            presence
                .complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES)
                .is_empty()
        );
        let edges = presence.complete_arrivals(later + DELAY_CYCLES);
        assert_eq!(edges.arrived, 0x03);

        presence.eject(0);
        presence.eject(1);
        presence.insert(0, RUNTIME_CYCLE, DELAY_CYCLES);
        presence.insert(1, later, DELAY_CYCLES);
        presence.eject(1);
        assert_eq!(
            presence.arrival_cycle(),
            Some(later + DELAY_CYCLES),
            "a drive still on its way keeps the deadline"
        );
    }

    #[test]
    fn drives_beyond_the_limit_are_ignored() {
        let mut presence = FloppyPresence::new();
        assert!(presence.insert(MAX_DRIVES, 0, DELAY_CYCLES).is_empty());
        assert!(presence.eject(MAX_DRIVES).is_empty());
        assert!(!presence.present(MAX_DRIVES));
        assert!(!presence.arriving(MAX_DRIVES));
    }

    #[test]
    fn validate_checks_the_mounted_drives_and_the_deadline() {
        let mut presence = FloppyPresence::new();
        presence.insert(0, 0, DELAY_CYCLES);
        presence.insert(1, RUNTIME_CYCLE, DELAY_CYCLES);
        assert!(presence.validate(0x03).is_ok());
        assert!(presence.validate(0x01).is_err());
        assert!(presence.validate(0x07).is_err());

        let mut overlapping = presence.clone();
        overlapping.present |= 0x02;
        assert!(overlapping.validate(0x03).is_err());

        let mut without_deadline = presence.clone();
        without_deadline.arrival_cycle = None;
        assert!(without_deadline.validate(0x03).is_err());

        let mut stale_deadline = FloppyPresence::new();
        stale_deadline.arrival_cycle = Some(RUNTIME_CYCLE);
        assert!(stale_deadline.validate(0).is_err());
    }

    #[test]
    fn state_round_trips_through_the_save_state_encoding() {
        let mut presence = FloppyPresence::new();
        presence.insert(0, 0, DELAY_CYCLES);
        presence.insert(1, RUNTIME_CYCLE, DELAY_CYCLES);
        let bytes = save_state::encode_runtime_state(&presence);
        let decoded: FloppyPresence = save_state::decode_runtime_state(&bytes, 0).expect("decode");
        assert_eq!(decoded, presence);
    }
}
