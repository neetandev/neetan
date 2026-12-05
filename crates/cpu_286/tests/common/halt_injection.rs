//! HLT injection of the test board.
//!
//! The suite README documents the injection: "If the test is a flow control operation, or
//! otherwise triggers an exception, then this initial `HALT` will not be executed. Instead, a
//! `HALT` will be injected at the first code fetch after the jump." The traces define the rest
//! of the rule.
//!
//! - The board recognizes the first code fetch after the transfer by its address. The fetch is
//!   the first one that does not continue at the even address after the previous code fetch.
//! - The byte at the fetch address carries F4: the low byte of an even fetch and the single byte
//!   of an odd fetch. The other byte of an even fetch holds the memory byte.
//! - After a transfer without an exception, later code fetches return memory. After an
//!   exception, every later code fetch carries F4 at its fetch address as well, also over a
//!   byte that the instruction wrote.
//! - The initial RAM of a test holds F4 at the injected bytes. A code fetch of an injected byte
//!   before the transfer returns the byte that the board held there before the injection. The
//!   test data does not record that byte, and the gate does not compare its data lane.
//! - The suite README states that the bytes fetched past the HLT are random. The board returns
//!   them on the bus and keeps the RAM value. A code fetch lane whose byte a later read of the
//!   trace returns with another value, with no write between, is unrecorded as well.

use cpu_286::TState;

use super::{moo::MooCycle, single_step::PIN_BHE};

/// Opcode of HLT.
pub const HALT_OPCODE: u8 = 0xF4;

/// Mask of the 24 address lines.
const ADDRESS_MASK: u32 = 0xFF_FFFF;

/// COD/INTA, M/IO, S1 and S0 of a code fetch.
const STATUS_CODE_FETCH: u8 = 0b1101;

/// COD/INTA, M/IO, S1 and S0 of a memory data read.
const STATUS_MEMORY_READ: u8 = 0b0101;

/// COD/INTA, M/IO, S1 and S0 of a memory data write.
const STATUS_MEMORY_WRITE: u8 = 0b0110;

/// Data lane of the even byte.
const LOW_LANE: u16 = 0x00FF;

/// Data lane of the odd byte.
const HIGH_LANE: u16 = 0xFF00;

/// Returns the even address after a code fetch.
fn next_code_address(address: u32) -> u32 {
    ((address & !1) + 2) & ADDRESS_MASK
}

/// Board side of the injection: watches the code fetches of a run.
#[derive(Debug, Default)]
pub struct HaltInjector {
    /// Even address after the previous code fetch.
    next_code_address: Option<u32>,
    /// True after the first code fetch after the transfer.
    injected: bool,
    /// True when the test records an exception.
    exception: bool,
}

impl HaltInjector {
    /// Starts a run. `exception` is true for a test that records an exception.
    pub fn new(exception: bool) -> Self {
        Self {
            exception,
            ..Self::default()
        }
    }

    /// Returns the word of a code fetch at `address` with the injected byte applied to the
    /// memory word `word`.
    pub fn code_fetch(&mut self, address: u32, word: u16) -> u16 {
        let address = address & ADDRESS_MASK;
        let continues = self.next_code_address.is_none_or(|next| next == address);
        self.next_code_address = Some(next_code_address(address));
        let inject = if self.injected {
            self.exception
        } else {
            self.injected = !continues;
            !continues
        };
        if !inject {
            return word;
        }
        if address & 1 == 0 {
            (word & HIGH_LANE) | u16::from(HALT_OPCODE)
        } else {
            (word & LOW_LANE) | (u16::from(HALT_OPCODE) << 8)
        }
    }
}

/// Memory cycle of a captured trace with the bytes of its active lanes.
#[derive(Debug, Clone, Copy)]
struct MemoryCycle {
    /// Row of the Tc.
    data_row: usize,
    /// COD/INTA, M/IO, S1 and S0.
    status: u8,
    /// Bytes of the cycle as (address, lane, value), `None` for an inactive lane.
    bytes: [Option<(u32, u16, u8)>; 2],
}

/// Returns the memory cycles of a captured trace in their order.
fn memory_cycles(expected: &[MooCycle]) -> Vec<MemoryCycle> {
    expected
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| {
            pair[0].t_state == TState::Ts as u8 && pair[1].t_state == TState::Tc as u8
        })
        .filter(|(_, pair)| {
            matches!(
                pair[0].bus_status,
                STATUS_CODE_FETCH | STATUS_MEMORY_READ | STATUS_MEMORY_WRITE
            )
        })
        .map(|(row, pair)| {
            let (start, data) = (pair[0], pair[1]);
            let address = start.address & ADDRESS_MASK;
            let even = address & !1;
            let low = (address & 1 == 0).then_some((even, LOW_LANE, data.data as u8));
            let high = (start.pins & PIN_BHE == 0).then_some((
                (even + 1) & ADDRESS_MASK,
                HIGH_LANE,
                (data.data >> 8) as u8,
            ));
            MemoryCycle {
                data_row: row + 1,
                status: start.bus_status,
                bytes: [low, high],
            }
        })
        .collect()
}

/// Marks the code fetch lanes whose byte the next access of the trace to the same address reads
/// with another value. A write ends the search, and a pair with the HLT opcode on either side
/// belongs to the injection.
fn mark_refetched_lanes(expected: &[MooCycle], lanes: &mut [u16]) {
    let cycles = memory_cycles(expected);
    for (index, fetch) in cycles.iter().enumerate() {
        if fetch.status != STATUS_CODE_FETCH {
            continue;
        }
        for (address, lane, value) in fetch.bytes.into_iter().flatten() {
            let later = cycles[index + 1..].iter().find_map(|cycle| {
                cycle
                    .bytes
                    .into_iter()
                    .flatten()
                    .find(|byte| byte.0 == address)
                    .map(|byte| (cycle.status, byte.2))
            });
            if let Some((status, later_value)) = later
                && status != STATUS_MEMORY_WRITE
                && later_value != value
                && value != HALT_OPCODE
                && later_value != HALT_OPCODE
            {
                lanes[fetch.data_row] |= lane;
            }
        }
    }
}

/// Returns for every row of a captured trace the data lanes whose value the test data does not
/// record: in the Tc of a code fetch before the injection the lane of the injected byte, and
/// the code fetch lanes that a later read of the trace contradicts.
pub fn unrecorded_lanes(expected: &[MooCycle]) -> Vec<u16> {
    let mut lanes = vec![0u16; expected.len()];
    mark_refetched_lanes(expected, &mut lanes);
    let fetches: Vec<(usize, u32, bool)> = expected
        .iter()
        .enumerate()
        .filter(|(_, clock)| {
            clock.t_state == TState::Ts as u8 && clock.bus_status == STATUS_CODE_FETCH
        })
        .map(|(row, clock)| (row, clock.address & ADDRESS_MASK, clock.pins & PIN_BHE == 0))
        .collect();
    let injection = fetches.windows(2).find_map(|pair| {
        let ((_, previous, _), (row, address, _)) = (pair[0], pair[1]);
        (next_code_address(previous) != address).then_some((row, address))
    });
    let Some((injection_row, injected)) = injection else {
        return lanes;
    };
    for &(row, address, bhe_active) in fetches.iter().take_while(|(row, ..)| *row < injection_row) {
        let even = address & !1;
        let mut lane = 0;
        if address & 1 == 0 && even == injected {
            lane |= LOW_LANE;
        }
        if bhe_active && even + 1 == injected {
            lane |= HIGH_LANE;
        }
        if let Some(transfer) = lanes.get_mut(row + 1) {
            *transfer |= lane;
        }
    }
    lanes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_fetch_after_a_transfer_carries_halt_at_its_address() {
        let mut injector = HaltInjector::new(false);
        assert_eq!(injector.code_fetch(0x1000, 0x1234), 0x1234);
        assert_eq!(injector.code_fetch(0x1002, 0x1234), 0x1234);
        assert_eq!(injector.code_fetch(0x2001, 0x1234), 0xF434);
        assert_eq!(injector.code_fetch(0x2002, 0x1234), 0x1234);
    }

    /// Returns the Ts and Tc rows of a memory cycle.
    fn cycle(status: u8, address: u32, bhe_active: bool, data: u16) -> [MooCycle; 2] {
        let pins = if bhe_active { 0 } else { PIN_BHE };
        let start = MooCycle {
            pins,
            address,
            memory_status: 0,
            io_status: 0,
            data: 0,
            bus_status: status,
            t_state: TState::Ts as u8,
        };
        let transfer = MooCycle {
            data,
            t_state: TState::Tc as u8,
            ..start
        };
        [start, transfer]
    }

    #[test]
    fn fetch_lane_that_a_later_read_contradicts_is_unrecorded() {
        let trace: Vec<MooCycle> = [
            cycle(STATUS_CODE_FETCH, 0x1000, true, 0x4DF4),
            cycle(STATUS_MEMORY_READ, 0x1001, true, 0x0600),
        ]
        .concat();
        assert_eq!(unrecorded_lanes(&trace), [0, HIGH_LANE, 0, 0]);
    }

    #[test]
    fn write_between_keeps_the_fetch_lane_recorded() {
        let trace: Vec<MooCycle> = [
            cycle(STATUS_CODE_FETCH, 0x1000, true, 0x4D90),
            cycle(STATUS_MEMORY_WRITE, 0x1001, true, 0x0600),
            cycle(STATUS_MEMORY_READ, 0x1001, true, 0x0600),
        ]
        .concat();
        assert_eq!(unrecorded_lanes(&trace), [0; 6]);
    }

    #[test]
    fn every_fetch_after_an_exception_carries_halt() {
        let mut injector = HaltInjector::new(true);
        assert_eq!(injector.code_fetch(0x1000, 0x1234), 0x1234);
        assert_eq!(injector.code_fetch(0x3000, 0x1234), 0x12F4);
        assert_eq!(injector.code_fetch(0x3002, 0x5678), 0x56F4);
    }
}
