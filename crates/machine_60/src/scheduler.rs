//! Event scheduler.
//!
//! A single monotonic cycle counter (in main-clock units) lives on the bus; this
//! scheduler tracks the fire cycle of each event kind in a flat array.

use common::SchedulerState;
use stack_vec::StackVec;

/// Kinds of scheduled events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Event60 {
    /// Periodic timer interrupt (the main BASIC tick).
    TimerIrq,
    /// Vertical retrace interrupt.
    Vrtc,
    /// Next demodulated cassette byte ready.
    CassetteByte,
    /// Periodic keyboard matrix scan.
    KeyScan,
    /// The sub-controller answers a query of the game keys.
    GameKeyReply,
    /// uPD765A non-DMA data-rate byte pacing tick.
    FdcDrqByte,
    /// uPD765A seek/recalibrate completion interrupt.
    FdcSeekComplete,
    /// YM2203 FM timer A expiry (SR).
    FmTimerA,
    /// YM2203 FM timer B expiry (SR).
    FmTimerB,
    /// Start of a display scanline (drives the VRAM bus-request stall).
    Scanline,
    /// End of the per-scanline VRAM bus-request window.
    BusReqEnd,
    /// uPD7752 is ready to request its next voice parameter frame.
    VoiceRequest,
    /// A floppy disk inserted while the machine runs arrives in its drive.
    FloppyArrival,
}

#[cfg(test)]
mod trace_identifier_tests {
    use super::*;

    #[test]
    fn trace_identifiers_match_every_event_variant() {
        assert_eq!(
            Event60::ALL.len(),
            common::trace_id::scheduled::pc60::ALL.len()
        );
        for (event, identifier) in Event60::ALL
            .iter()
            .zip(common::trace_id::scheduled::pc60::ALL)
        {
            assert_eq!(event.trace_name(), *identifier);
        }
    }
}

impl Event60 {
    pub(crate) const fn trace_name(self) -> &'static str {
        use common::trace_id::scheduled::pc60;
        match self {
            Self::TimerIrq => pc60::TIMER_IRQ,
            Self::Vrtc => pc60::VIDEO_VRTC,
            Self::CassetteByte => pc60::CASSETTE_BYTE,
            Self::KeyScan => pc60::KEYBOARD_SCAN,
            Self::GameKeyReply => pc60::GAME_KEY_REPLY,
            Self::FdcDrqByte => pc60::FDC_DRQ,
            Self::FdcSeekComplete => pc60::FDC_SEEK_COMPLETE,
            Self::FmTimerA => pc60::FM_TIMER_A,
            Self::FmTimerB => pc60::FM_TIMER_B,
            Self::Scanline => pc60::VIDEO_SCANLINE,
            Self::BusReqEnd => pc60::VIDEO_BUS_REQUEST_END,
            Self::VoiceRequest => pc60::VOICE_REQUEST,
            Self::FloppyArrival => pc60::FLOPPY_ARRIVAL,
        }
    }
}

const EVENT_COUNT: usize = 13;

impl Event60 {
    const ALL: [Event60; EVENT_COUNT] = [
        Event60::TimerIrq,
        Event60::Vrtc,
        Event60::CassetteByte,
        Event60::KeyScan,
        Event60::GameKeyReply,
        Event60::FdcDrqByte,
        Event60::FdcSeekComplete,
        Event60::FmTimerA,
        Event60::FmTimerB,
        Event60::Scanline,
        Event60::BusReqEnd,
        Event60::VoiceRequest,
        Event60::FloppyArrival,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    const fn from_index(index: usize) -> Self {
        Self::ALL[index]
    }
}

/// A scheduled event together with the cycle it fires at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScheduledEvent60 {
    /// Cycle at which the event fires.
    pub(crate) fire_cycle: u64,
    /// The event kind.
    pub(crate) kind: Event60,
}

/// Tracks the next fire cycle of each event kind.
pub(crate) struct Pc6000Scheduler {
    state: SchedulerState,
}

impl Pc6000Scheduler {
    /// Creates a scheduler with no events pending.
    pub(crate) fn new() -> Self {
        Self {
            state: SchedulerState::new(EVENT_COUNT),
        }
    }

    pub(crate) fn capture_state(&self) -> SchedulerState {
        self.state.clone()
    }

    pub(crate) fn restore_state(
        &mut self,
        state: SchedulerState,
    ) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(&state, &EVENT_COUNT)?;
        self.state = state;
        Ok(())
    }

    /// Schedules `kind` to fire at `fire_cycle`, replacing any prior schedule.
    pub(crate) fn schedule(&mut self, kind: Event60, fire_cycle: u64) {
        self.state.schedule(kind.index(), fire_cycle);
    }

    /// Cancels any pending schedule for `kind`.
    pub(crate) fn cancel(&mut self, kind: Event60) {
        self.state.cancel(kind.index());
    }

    /// Whether `kind` is scheduled.
    pub(crate) fn is_scheduled(&self, kind: Event60) -> bool {
        self.state.is_scheduled(kind.index())
    }

    /// Returns the earliest scheduled fire cycle, if any event is pending.
    pub(crate) fn next_event_cycle(&self) -> Option<u64> {
        self.state.next_event_cycle()
    }

    /// Removes and returns all events due at or before `current_cycle`,
    /// ordered by fire cycle.
    pub(crate) fn pop_due_events(
        &mut self,
        current_cycle: u64,
    ) -> StackVec<ScheduledEvent60, EVENT_COUNT> {
        let indexes = self.state.pop_due::<EVENT_COUNT>(current_cycle);
        let mut due = StackVec::new();
        for event in indexes.iter() {
            due.push(ScheduledEvent60 {
                fire_cycle: event.fire_cycle,
                kind: Event60::from_index(event.index),
            });
        }
        due
    }
}

impl Default for Pc6000Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_and_pops_the_fm_timers() {
        let mut scheduler = Pc6000Scheduler::new();
        scheduler.schedule(Event60::FmTimerA, 100);
        scheduler.schedule(Event60::FmTimerB, 50);

        assert_eq!(scheduler.next_event_cycle(), Some(50));

        // Both are due by cycle 100 and come back in fire-cycle order.
        let due = scheduler.pop_due_events(100);
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].kind, Event60::FmTimerB);
        assert_eq!(due[1].kind, Event60::FmTimerA);
        assert_eq!(scheduler.next_event_cycle(), None);
    }

    #[test]
    fn cancel_drops_a_pending_fm_timer() {
        let mut scheduler = Pc6000Scheduler::new();
        scheduler.schedule(Event60::FmTimerA, 200);
        scheduler.cancel(Event60::FmTimerA);
        assert_eq!(scheduler.next_event_cycle(), None);
    }

    #[test]
    fn pop_leaves_events_scheduled_in_the_future() {
        let mut scheduler = Pc6000Scheduler::new();
        scheduler.schedule(Event60::Vrtc, 300);
        scheduler.schedule(Event60::FmTimerA, 100);

        let due = scheduler.pop_due_events(150);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].kind, Event60::FmTimerA);
        // The future Vrtc event is still pending.
        assert_eq!(scheduler.next_event_cycle(), Some(300));
    }

    #[test]
    fn rescheduling_replaces_the_prior_fire_cycle() {
        let mut scheduler = Pc6000Scheduler::new();
        scheduler.schedule(Event60::FmTimerB, 100);
        scheduler.schedule(Event60::FmTimerB, 40);
        assert_eq!(scheduler.next_event_cycle(), Some(40));
    }
}
