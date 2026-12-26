//! Event-driven scheduler for the X68000.

use common::SchedulerState;
use stack_vec::StackVec;

/// Number of distinct X68000 event kinds.
const EVENT_X68K_KIND_COUNT: usize = 15;

/// Kinds of scheduled X68000 events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum EventX68k {
    /// CRTC reaches a signal or raster boundary.
    #[default]
    Crtc,
    /// MC68901 MFP reaches a timer or serial boundary.
    Mfp,
    /// RP5C15 RTC reaches a clock output or calendar boundary.
    Rtc,
    /// Keyboard reaches a repeat or output boundary.
    Keyboard,
    /// HD63450 DMAC reaches a scheduled transfer boundary.
    Dmac,
    /// The next step of the uPD72065 FDC sequencer is due.
    Fdc,
    /// The floppy drives reach their full speed or the end of their run on.
    FloppyMotor,
    /// A floppy disk inserted while the machine runs arrives in its drive.
    FloppyArrival,
    /// YM2151 OPM timer A overflow.
    OpmTimerA,
    /// YM2151 OPM timer B overflow.
    OpmTimerB,
    /// MSM6258 ADPCM playback byte cadence.
    Adpcm,
    /// SASI hard-disk controller reaches a scheduled boundary.
    Hdc,
    /// Internal MB89352 SCSI controller reaches a scheduled boundary.
    Spc,
    /// CZ-6BM1 YM3802 reaches a transmit or timer boundary.
    Midi,
    /// Z8530 SCC finishes serializing a mouse packet byte.
    SccMouse,
}

#[cfg(test)]
mod trace_identifier_tests {
    use super::*;

    #[test]
    fn trace_identifiers_match_every_event_variant() {
        assert_eq!(
            EventX68k::ALL.len(),
            common::trace_id::scheduled::x68k::ALL.len()
        );
        for (event, identifier) in EventX68k::ALL
            .iter()
            .zip(common::trace_id::scheduled::x68k::ALL)
        {
            assert_eq!(event.trace_name(), *identifier);
        }
    }
}

impl EventX68k {
    const ALL: [EventX68k; EVENT_X68K_KIND_COUNT] = [
        EventX68k::Crtc,
        EventX68k::Mfp,
        EventX68k::Rtc,
        EventX68k::Keyboard,
        EventX68k::Dmac,
        EventX68k::Fdc,
        EventX68k::FloppyMotor,
        EventX68k::FloppyArrival,
        EventX68k::OpmTimerA,
        EventX68k::OpmTimerB,
        EventX68k::Adpcm,
        EventX68k::Hdc,
        EventX68k::Spc,
        EventX68k::Midi,
        EventX68k::SccMouse,
    ];

    const fn from_index(index: usize) -> Self {
        Self::ALL[index]
    }

    pub(crate) const fn trace_name(self) -> &'static str {
        use common::trace_id::scheduled::x68k;
        match self {
            Self::Crtc => x68k::CRTC,
            Self::Mfp => x68k::MFP,
            Self::Rtc => x68k::RTC,
            Self::Keyboard => x68k::KEYBOARD,
            Self::Dmac => x68k::DMAC,
            Self::Fdc => x68k::FDC,
            Self::FloppyMotor => x68k::FLOPPY_MOTOR,
            Self::FloppyArrival => x68k::FLOPPY_ARRIVAL,
            Self::OpmTimerA => x68k::OPM_TIMER_A,
            Self::OpmTimerB => x68k::OPM_TIMER_B,
            Self::Adpcm => x68k::ADPCM,
            Self::Hdc => x68k::HDC,
            Self::Spc => x68k::SPC,
            Self::Midi => x68k::MIDI,
            Self::SccMouse => x68k::SCC_MOUSE,
        }
    }
}

/// Snapshot of a single scheduled X68000 event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScheduledEventX68k {
    /// CPU cycle at which this event fires.
    pub(crate) fire_cycle: u64,
    /// The event type.
    pub(crate) kind: EventX68k,
}

/// Event-driven scheduler for timed X68000 peripheral events.
///
/// Uses a flat array indexed by [`EventX68k`] discriminant. Each slot holds
/// `Some(fire_cycle)` when an event of that kind is scheduled; at most one
/// event per kind is active at a time.
pub(crate) struct X68kScheduler {
    state: SchedulerState,
}

impl Default for X68kScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl X68kScheduler {
    /// Creates a new empty scheduler.
    pub(crate) fn new() -> Self {
        Self {
            state: SchedulerState::new(EVENT_X68K_KIND_COUNT),
        }
    }

    /// Captures every scheduled peripheral deadline.
    pub(crate) fn capture_state(&self) -> SchedulerState {
        self.state.clone()
    }

    /// Restores every scheduled peripheral deadline.
    pub(crate) fn restore_state(
        &mut self,
        state: SchedulerState,
    ) -> Result<(), save_state::StateValidationError> {
        if state.fire_cycles.len() != EVENT_X68K_KIND_COUNT {
            return Err(save_state::StateValidationError::new(
                "X68000 scheduler event count is invalid",
            ));
        }
        self.state = state;
        Ok(())
    }

    /// Schedules an event to fire at `fire_cycle`, replacing any existing
    /// event of the same kind.
    pub(crate) fn schedule(&mut self, kind: EventX68k, fire_cycle: u64) {
        self.state.schedule(kind as usize, fire_cycle);
    }

    /// Cancels any scheduled event of the given kind.
    pub(crate) fn cancel(&mut self, kind: EventX68k) {
        self.state.cancel(kind as usize);
    }

    /// Returns the scheduled cycle for one event kind, if armed.
    pub(crate) fn event_cycle(&self, kind: EventX68k) -> Option<u64> {
        self.state.fire_cycles[kind as usize]
    }

    /// Returns the cycle of the earliest scheduled event, if any.
    pub(crate) fn next_event_cycle(&self) -> Option<u64> {
        self.state.next_event_cycle()
    }

    /// Removes and returns all events due at or before `current_cycle`,
    /// sorted by fire cycle.
    pub(crate) fn pop_due_events(
        &mut self,
        current_cycle: u64,
    ) -> StackVec<ScheduledEventX68k, EVENT_X68K_KIND_COUNT> {
        let indexes = self.state.pop_due::<EVENT_X68K_KIND_COUNT>(current_cycle);
        let mut due = StackVec::new();
        for event in indexes.iter() {
            due.push(ScheduledEventX68k {
                fire_cycle: event.fire_cycle,
                kind: EventX68k::from_index(event.index),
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
        let mut scheduler = X68kScheduler::new();
        scheduler.schedule(EventX68k::Fdc, 100);
        scheduler.schedule(EventX68k::Hdc, 60);
        assert_eq!(scheduler.next_event_cycle(), Some(60));
        assert_eq!(scheduler.pop_due_events(50).len(), 0);

        let due = scheduler.pop_due_events(150);
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].kind, EventX68k::Hdc);
        assert_eq!(due[1].kind, EventX68k::Fdc);
        assert_eq!(scheduler.next_event_cycle(), None);
    }

    #[test]
    fn cancel_removes_a_pending_event() {
        let mut scheduler = X68kScheduler::new();
        scheduler.schedule(EventX68k::Spc, 100);
        scheduler.cancel(EventX68k::Spc);
        assert_eq!(scheduler.next_event_cycle(), None);
    }
}
