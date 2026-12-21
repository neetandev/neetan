//! Event-driven scheduler for the FM Towns.

use common::SchedulerState;
use stack_vec::StackVec;

/// Number of distinct FM Towns event kinds.
const EVENT_TOWNS_KIND_COUNT: usize = 13;

/// Kinds of scheduled FM Towns events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum EventTowns {
    /// Interval-timer channel 0 output edge (drives the timer IRQ 0 when armed).
    #[default]
    TimerChannel0,
    /// Interval-timer channel 1 output edge (drives the timer IRQ 0 when armed).
    TimerChannel1,
    /// Keyboard receive-FIFO service tick (delivers the next queued scancode).
    KeyboardReady,
    /// Start of vertical sync: raises IRQ 11 and renders the frame.
    VsyncStart,
    /// End of vertical sync: lowers the VSYNC display-status bit.
    VsyncEnd,
    /// CD-ROM controller task: command sequencing, sector reads, CD-DA polling.
    CdTask,
    /// OPN2 FM timer A expiry (drives the shared sound IRQ 13).
    FmTimerA,
    /// OPN2 FM timer B expiry (drives the shared sound IRQ 13).
    FmTimerB,
    /// Sprite transfer completion: clears the busy flag and paints the page.
    SpriteFinish,
    /// MB8877 FDC command completion: performs the DMA transfer and raises IRQ 6.
    FdcTask,
    /// SCSI SPC command completion: performs the DMA transfer and raises IRQ 8.
    ScsiTask,
    /// Arrival of the floppy disks inserted while the machine runs.
    FloppyArrival,
    /// Earliest cycle of the next RF5C68 bank interrupt (drives the shared sound IRQ 13).
    PcmInterrupt,
}

#[cfg(test)]
mod trace_identifier_tests {
    use super::*;

    #[test]
    fn trace_identifiers_match_every_event_variant() {
        assert_eq!(
            EventTowns::ALL.len(),
            common::trace_id::scheduled::towns::ALL.len()
        );
        for (event, identifier) in EventTowns::ALL
            .iter()
            .zip(common::trace_id::scheduled::towns::ALL)
        {
            assert_eq!(event.trace_name(), *identifier);
        }
    }
}

impl EventTowns {
    pub(crate) const fn trace_name(self) -> &'static str {
        use common::trace_id::scheduled::towns;
        match self {
            Self::TimerChannel0 => towns::TIMER_CHANNEL0,
            Self::TimerChannel1 => towns::TIMER_CHANNEL1,
            Self::KeyboardReady => towns::KEYBOARD_READY,
            Self::VsyncStart => towns::VIDEO_VSYNC_START,
            Self::VsyncEnd => towns::VIDEO_VSYNC_END,
            Self::CdTask => towns::CD_TASK,
            Self::FmTimerA => towns::FM_TIMER_A,
            Self::FmTimerB => towns::FM_TIMER_B,
            Self::SpriteFinish => towns::SPRITE_FINISH,
            Self::FdcTask => towns::FDC_TASK,
            Self::ScsiTask => towns::SCSI_TASK,
            Self::FloppyArrival => towns::FLOPPY_ARRIVAL,
            Self::PcmInterrupt => towns::PCM_INTERRUPT,
        }
    }
}

impl EventTowns {
    const ALL: [EventTowns; EVENT_TOWNS_KIND_COUNT] = [
        EventTowns::TimerChannel0,
        EventTowns::TimerChannel1,
        EventTowns::KeyboardReady,
        EventTowns::VsyncStart,
        EventTowns::VsyncEnd,
        EventTowns::CdTask,
        EventTowns::FmTimerA,
        EventTowns::FmTimerB,
        EventTowns::SpriteFinish,
        EventTowns::FdcTask,
        EventTowns::ScsiTask,
        EventTowns::FloppyArrival,
        EventTowns::PcmInterrupt,
    ];

    const fn from_index(index: usize) -> Self {
        Self::ALL[index]
    }
}

/// Snapshot of a single scheduled FM Towns event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScheduledEventTowns {
    /// CPU cycle at which this event fires.
    pub(crate) fire_cycle: u64,
    /// The event type.
    pub(crate) kind: EventTowns,
}

/// Snapshot of the scheduler's pending event queue.
///
/// Uses a flat array indexed by [`EventTowns`] discriminant. Each slot holds
/// `Some(fire_cycle)` when an event of that kind is scheduled, or `None` when it
/// is not. At most one event per kind can be active at a time.
pub(crate) type TownsSchedulerState = SchedulerState;

/// Event-driven scheduler for timed FM Towns peripheral events.
pub(crate) struct TownsScheduler {
    /// Embedded state for save/restore.
    state: TownsSchedulerState,
}

impl Default for TownsScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl TownsScheduler {
    /// Creates a new empty scheduler.
    pub(crate) fn new() -> Self {
        Self {
            state: SchedulerState::new(EVENT_TOWNS_KIND_COUNT),
        }
    }

    /// Captures every pending event deadline.
    pub(crate) fn capture_state(&self) -> TownsSchedulerState {
        self.state.clone()
    }

    /// Restores pending event deadlines after validating event indexes.
    pub(crate) fn restore_state(
        &mut self,
        state: TownsSchedulerState,
    ) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(&state, &EVENT_TOWNS_KIND_COUNT)?;
        self.state = state;
        Ok(())
    }

    /// Schedules an event to fire at `fire_cycle`. Replaces any existing event of
    /// the same kind.
    pub(crate) fn schedule(&mut self, kind: EventTowns, fire_cycle: u64) {
        self.state.schedule(kind as usize, fire_cycle);
    }

    /// Cancels any scheduled event of the given kind.
    pub(crate) fn cancel(&mut self, kind: EventTowns) {
        self.state.cancel(kind as usize);
    }

    /// Returns the scheduled cycle for one event kind, if armed.
    pub(crate) fn event_cycle(&self, kind: EventTowns) -> Option<u64> {
        self.state.fire_cycles[kind as usize]
    }

    /// Returns the cycle of the earliest scheduled event, if any.
    pub(crate) fn next_event_cycle(&self) -> Option<u64> {
        self.state.next_event_cycle()
    }

    /// Removes and returns all events due at or before `current_cycle`.
    pub(crate) fn pop_due_events(
        &mut self,
        current_cycle: u64,
    ) -> StackVec<ScheduledEventTowns, EVENT_TOWNS_KIND_COUNT> {
        let indexes = self.state.pop_due::<EVENT_TOWNS_KIND_COUNT>(current_cycle);
        let mut due = StackVec::new();
        for event in indexes.iter() {
            due.push(ScheduledEventTowns {
                fire_cycle: event.fire_cycle,
                kind: EventTowns::from_index(event.index),
            });
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_and_pops_in_order() {
        let mut scheduler = TownsScheduler::new();
        scheduler.schedule(EventTowns::TimerChannel0, 100);
        assert_eq!(scheduler.next_event_cycle(), Some(100));
        assert_eq!(scheduler.pop_due_events(50).len(), 0);

        let due = scheduler.pop_due_events(150);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].kind, EventTowns::TimerChannel0);
        assert_eq!(scheduler.next_event_cycle(), None);
    }
}
