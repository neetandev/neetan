//! Save state of the core: capture, validation and restore at any clock.

use save_state::{StateValidationError, ValidateState};

use super::{
    ADDRESS_MASK, BusCycle, Intel286,
    microsequencer::{FAULT_DISPATCH_DELAY_CLOCKS, NEXT_INSTRUCTION},
    prefetcher::CODE_QUEUE_CAPACITY,
};
use crate::{StopReason, TState};

/// Number of words of the microcode ROM.
const MICROCODE_WORD_COUNT: u16 = 0x600;

/// Highest address the sequencer holds after it ran the last word of the ROM and a call there.
const SEQUENCER_ADDRESS_LIMIT: u16 = MICROCODE_WORD_COUNT + 1;

/// Highest descriptor cache base: 24 address lines.
const BASE_LIMIT: u32 = 0xFF_FFFF;

/// Highest privilege level number.
const PRIVILEGE_LIMIT: u8 = 3;

/// Number of values of the 6-bit register select of a selected bank.
const SELECTED_BANK_VALUES: u8 = 64;

/// Highest number of idle clocks after the release of RESET.
const RESET_DELAY_LIMIT: u8 = super::RESET_START_DELAY;

save_state::runtime_state! {
    /// Complete runtime state of an `Intel286`, also inside an instruction or a bus cycle, with
    /// the bus bridge of the `common::Cpu` interface.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Intel286State {
        /// The core with every unit.
        core: Intel286,
    }
}

/// Returns an error with a message when a condition fails.
fn require(condition: bool, message: &'static str) -> Result<(), StateValidationError> {
    if condition {
        Ok(())
    } else {
        Err(StateValidationError::new(message))
    }
}

/// Returns true for an address of the sequencer: a word of the ROM, an address past its last
/// word, or the wait for the next instruction.
fn sequencer_address(address: u16) -> bool {
    address <= SEQUENCER_ADDRESS_LIMIT || address == NEXT_INSTRUCTION
}

/// Returns the bus cycles of the core: on the bus, in the latch of the next bus cycle, in the
/// request latch and the second half of a transfer.
fn bus_cycles(core: &Intel286) -> impl Iterator<Item = BusCycle> {
    [
        core.bus.cycle,
        core.bus.request,
        core.execution_request,
        core.second_half,
    ]
    .into_iter()
    .flatten()
}

impl ValidateState for Intel286State {
    fn validate_state(&self, _context: &()) -> Result<(), StateValidationError> {
        let core = &self.core;
        require(
            core.prefetcher.is_valid(),
            "80286 code queue indices or fetch offset",
        )?;
        require(
            core.prefetcher.len()
                + core.bus.prefetch_bytes_in_flight()
                + core.bus.request.map_or(0, |cycle| cycle.prefetch_bytes())
                <= CODE_QUEUE_CAPACITY,
            "80286 code queue overrun by the prefetches on their way",
        )?;
        require(
            core.instruction_unit.is_valid(),
            "80286 instruction queue indices, decode state or instruction field",
        )?;
        require(core.current.is_valid(), "80286 instruction field")?;
        require(core.reads.is_valid(), "80286 read queue count")?;
        require(
            core.fault_dispatch_delay <= FAULT_DISPATCH_DELAY_CLOCKS,
            "80286 fault dispatch delay",
        )?;
        let sequencer = &core.sequencer;
        require(
            sequencer_address(sequencer.next_address)
                && sequencer_address(sequencer.following_address)
                && sequencer_address(sequencer.return_address),
            "80286 microcode address",
        )?;
        require(
            sequencer.redirect.is_none_or(|redirect| {
                redirect.target < MICROCODE_WORD_COUNT && redirect.words_left > 0
            }),
            "80286 redirect target or delay",
        )?;
        require(
            core.registers.current_privilege_level <= PRIVILEGE_LIMIT
                && core.protection.requested_privilege <= PRIVILEGE_LIMIT,
            "80286 privilege level",
        )?;
        require(
            core.registers
                .caches
                .iter()
                .chain(core::iter::once(&core.registers.new_stack))
                .all(|cache| cache.base <= BASE_LIMIT),
            "80286 descriptor cache base beyond 24 bits",
        )?;
        require(
            core.protection.selected_bank < SELECTED_BANK_VALUES,
            "80286 selected bank",
        )?;
        require(
            core.stop.is_none_or(|stop| match stop {
                StopReason::UnknownFieldValues(word) => word.is_valid(),
                StopReason::Unimplemented(_) => true,
            }),
            "80286 stop reason",
        )?;
        require(core.reset_delay <= RESET_DELAY_LIMIT, "80286 reset delay")?;
        require(
            match core.bus.t_state {
                TState::Ts => core.bus.cycle.is_some(),
                TState::Tc => core.bus.cycle.is_some_and(|cycle| !cycle.aborted),
                TState::Ti | TState::Th => true,
            },
            "80286 bus state without a bus cycle or a Tc of an aborted cycle",
        )?;
        require(
            bus_cycles(core).all(|cycle| cycle.address <= ADDRESS_MASK),
            "80286 bus cycle address beyond 24 bits",
        )?;
        core.bus_bridge.validate_state(&())
    }
}

impl Intel286 {
    /// Captures the complete runtime state.
    pub fn capture_state(&self) -> Intel286State {
        Intel286State { core: self.clone() }
    }

    /// Validates `state` and replaces the runtime state with it. The core keeps its state when
    /// the validation fails.
    pub fn restore_state(&mut self, state: Intel286State) -> Result<(), StateValidationError> {
        save_state::restore_root(self, state, &())
    }
}

impl save_state::AfterRestore for Intel286 {
    fn after_restore(&mut self) {}
}

impl save_state::RestoreTarget for Intel286 {
    type State = Intel286State;
    type ValidationContext = ();

    fn replace_state(&mut self, state: Self::State) {
        *self = state.core;
    }
}

#[cfg(test)]
mod tests {
    use save_state::{decode_runtime_state, encode_runtime_state};

    use super::*;
    use crate::{
        BusStatus,
        intel286::{
            bus_unit::Requester,
            microsequencer::Redirect,
            tests::{HALT, RamHost, real_mode_state},
        },
    };

    #[test]
    fn a_state_survives_the_encoding_at_every_clock() {
        let mut host = RamHost::new(&[0xB8, 0x34, 0x12, 0x50, 0x58, HALT]);
        let mut cpu = Intel286::new();
        cpu.load_state(&real_mode_state());
        for _ in 0..40 {
            let state = cpu.capture_state();
            let bytes = encode_runtime_state(&state);
            let decoded: Intel286State = decode_runtime_state(&bytes, 0).unwrap();
            assert_eq!(decoded, state);
            assert!(decoded.validate_state(&()).is_ok());
            assert_eq!(encode_runtime_state(&decoded), bytes);
            cpu.clock(&mut host);
        }
    }

    #[test]
    fn an_invalid_state_leaves_the_core_unchanged() {
        let mut cpu = Intel286::new();
        cpu.load_state(&real_mode_state());
        let before = cpu.clone();
        let cases: [fn(&mut Intel286); 14] = [
            |core| core.registers.caches[0].base = 0x100_0000,
            |core| core.registers.current_privilege_level = 4,
            |core| core.sequencer.next_address = 0x700,
            |core| core.protection.selected_bank = 64,
            |core| core.reset_delay = 3,
            |core| {
                core.bus.t_state = TState::Tc;
                core.bus.cycle = None;
            },
            |core| core.current.operation = 8,
            |core| {
                core.sequencer.redirect = Some(Redirect {
                    target: 0x100,
                    words_left: 0,
                    violation: false,
                });
            },
            |core| core.fault_dispatch_delay = FAULT_DISPATCH_DELAY_CLOCKS + 1,
            |core| core.prefetcher.fetch_offset = 0x1_0001,
            |core| {
                for byte in 0..6 {
                    core.prefetcher.push(byte);
                }
                core.bus.t_state = TState::Ts;
                core.bus.cycle = Some(code_fetch(0x0100));
            },
            |core| {
                core.bus.t_state = TState::Tc;
                core.bus.cycle = Some(BusCycle {
                    aborted: true,
                    ..code_fetch(0x0100)
                });
            },
            |core| core.execution_request = Some(code_fetch(0x100_0000)),
            |core| core.bus.request = Some(code_fetch(0x100_0000)),
        ];
        for (index, corrupt) in cases.into_iter().enumerate() {
            let mut state = cpu.capture_state();
            corrupt(&mut state.core);
            assert!(cpu.restore_state(state).is_err(), "case {index}");
            assert_eq!(cpu, before, "case {index}");
        }
    }

    /// Returns a code fetch of the prefetcher at an address.
    fn code_fetch(address: u32) -> BusCycle {
        BusCycle::new(address, BusStatus::CodeRead, true, Requester::Prefetcher)
    }

    #[test]
    fn the_clock_count_saturates_at_its_maximum() {
        let mut host = RamHost::new(&[0xB8, 0x34, 0x12, HALT]);
        let mut state = Intel286::new();
        state.load_state(&real_mode_state());
        state.clock_count = u64::MAX - 2;
        let mut cpu = Intel286::new();
        cpu.restore_state(state.capture_state()).unwrap();
        for _ in 0..200 {
            cpu.clock(&mut host);
            if cpu.halted() {
                break;
            }
        }
        assert!(cpu.halted());
        assert_eq!(
            (cpu.registers.general[0], cpu.clock_count),
            (0x1234, u64::MAX)
        );
    }
}
