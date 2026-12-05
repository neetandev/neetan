//! Clock slip pattern of the traces.
//!
//! The cause of the traces that match this pattern is unknown. They can be measurement errors
//! or hide real behavior of the CPU.
//!
//! The 80286 CLK input runs at twice the processor clock. A half slip shifts the trace by one CLK
//! period against the core. From the slip row on, S1, S0, BHE# and LOCK# change in phase 1 and
//! show the next core clock. The address, COD/INTA and M/IO change in phase 2 and show the
//! current core clock. The pattern derives the T-state, ALE and the commands from the shifted
//! status lines, as the test board does.
//!
//! A trace can match with up to three half slips. After k half slips a row shows the phase 1
//! lines of the core clock k/2 rounded up later and the phase 2 lines of the core clock k/2
//! rounded down later. A slip row must switch at least 16 of the address lines A23 to A0
//! between the two core clocks of the lines that the slip shifts.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use cpu_286::TState;

use super::{
    halt_injection::unrecorded_lanes,
    moo::{MooCycle, MooTest, load_tests},
    single_step::{
        ActualClock, PIN_ALE, PIN_BHE, PIN_LOCK, STATUS_CYCLE_LINES, execute, final_differences,
        gate_divergence, pipelined_match, run_test, status_and_mask, suite_directory,
    },
    single_step_bus::{BusController, TestBus},
};

/// Value of S1 and S0 outside an active cycle.
const PASSIVE_CYCLE_LINES: u8 = 0b11;

/// Largest number of half slips in one trace.
pub const MAXIMUM_SLIPS: usize = 3;

/// Least number of address lines that switch between the two core clocks of a slip row.
pub const MINIMUM_SWITCHING_LINES: u32 = 16;

/// Mask of the address lines A23 to A0.
const ADDRESS_LINES: u32 = 0x00FF_FFFF;

/// COD/INTA, M/IO, S1 and S0 of a memory data read.
const STATUS_MEMORY_READ: u8 = 0b0101;

/// COD/INTA, M/IO, S1 and S0 of a memory data write.
const STATUS_MEMORY_WRITE: u8 = 0b0110;

/// Mask of COD/INTA, M/IO, S1 and S0 in the bus status of a trace row.
const STATUS_LINES: u8 = 0b1111;

/// Bytes of a real mode interrupt vector.
const VECTOR_BYTES: u32 = 4;

/// Offset of the segment word in a real mode interrupt vector.
const VECTOR_SEGMENT_OFFSET: u32 = 2;

/// Entry of the list of traces that match the clock slip pattern.
pub struct ListEntry {
    /// Suite file stem.
    pub stem: String,
    /// Test hash.
    pub hash: String,
    /// Number of half slips in the trace.
    pub slips: usize,
    /// True when the trace matches with more than one possible slip position.
    pub ambiguous: bool,
}

/// Marker of an entry that matches with more than one possible slip position.
const AMBIGUOUS_MARKER: &str = "ambiguous";

/// Path of the list of traces that match the clock slip pattern.
fn list_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/clock_slip_traces.txt")
}

/// Loads the list of traces that match the clock slip pattern.
pub fn load_list() -> Vec<ListEntry> {
    let path = list_path();
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{path:?}: {error}"))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (stem, hash, slips, ambiguous) = match fields[..] {
                [stem, hash, slips] => (stem, hash, slips, false),
                [stem, hash, slips, AMBIGUOUS_MARKER] => (stem, hash, slips, true),
                _ => panic!("{path:?}: malformed line {line}"),
            };
            ListEntry {
                stem: stem.to_string(),
                hash: hash.to_ascii_lowercase(),
                slips: slips
                    .parse()
                    .unwrap_or_else(|_| panic!("{path:?}: malformed slip count in {line}")),
                ambiguous,
            }
        })
        .collect()
}

/// Returns the T-state that the board derives from the sampled status lines.
fn board_t_state(cycle_lines: u8, previous: Option<u8>) -> u8 {
    if cycle_lines != PASSIVE_CYCLE_LINES {
        TState::Ts as u8
    } else if previous == Some(TState::Ts as u8) {
        TState::Tc as u8
    } else {
        TState::Ti as u8
    }
}

/// Returns the core clocks of the phase 1 and the phase 2 lines in a row after `slips` half
/// slips.
fn sampled_clocks(row: usize, slips: usize) -> (usize, usize) {
    (row + slips.div_ceil(2), row + slips / 2)
}

/// Returns the number of address lines that switch into a slip row: the lines that differ
/// between the shifted addresses of the row before and of the row itself after `previous` half
/// slips.
fn switching_lines(clocks: &[ActualClock], row: usize, previous: usize) -> u32 {
    if row == 0 {
        return 0;
    }
    let (_, before) = sampled_clocks(row - 1, previous);
    let (_, current) = sampled_clocks(row, previous);
    let address = |clock: usize| clocks[clock].as_trace().address;
    ((address(before) ^ address(current)) & ADDRESS_LINES).count_ones()
}

/// Returns the core trace shifted by half a clock at each of the ascending rows of
/// `slip_rows`. The core clocks must cover two rows more than the requested
/// length.
fn slipped_trace(clocks: &[ActualClock], slip_rows: &[usize], length: usize) -> Vec<MooCycle> {
    let unslipped: Vec<MooCycle> = clocks.iter().map(ActualClock::as_trace).collect();
    let transfer_data: Vec<u16> = unslipped
        .iter()
        .filter(|clock| clock.t_state == TState::Tc as u8)
        .map(|clock| clock.data)
        .collect();
    let mut trace: Vec<MooCycle> = Vec::with_capacity(length);
    let mut transfers = 0;
    for row in 0..length {
        let slips = slip_rows
            .iter()
            .filter(|&&slip_row| slip_row <= row)
            .count();
        let mut clock = unslipped[row];
        if slips > 0 {
            let (phase1, phase2) = sampled_clocks(row, slips);
            let early = &unslipped[phase1];
            clock = unslipped[phase2];
            let cycle_lines = early.bus_status & STATUS_CYCLE_LINES;
            clock.bus_status = (clock.bus_status & !STATUS_CYCLE_LINES) | cycle_lines;
            clock.pins = (clock.pins & !(PIN_BHE | PIN_LOCK)) | (early.pins & (PIN_BHE | PIN_LOCK));
            clock.t_state = board_t_state(cycle_lines, trace.last().map(|last| last.t_state));
            clock.pins &= !PIN_ALE;
            if clock.t_state == TState::Ts as u8 {
                clock.pins |= PIN_ALE;
            }
            if clock.t_state == TState::Tc as u8
                && let Some(&data) = transfer_data.get(transfers)
            {
                clock.data = data;
            }
        }
        if clock.t_state == TState::Tc as u8 {
            transfers += 1;
        }
        trace.push(clock);
    }
    let mut controller = BusController::default();
    for clock in &mut trace {
        let t_state = match clock.t_state {
            1 => TState::Ts,
            2 => TState::Tc,
            _ => TState::Ti,
        };
        (clock.memory_status, clock.io_status) = controller.commands(t_state, clock.bus_status);
    }
    trace
}

/// Returns true when a clock matches the expected trace row in the gate and category 2 columns.
/// `unrecorded` holds per row the data lanes that the test data does not record.
fn clock_matches(expected: &[MooCycle], unrecorded: &[u16], row: usize, actual: &MooCycle) -> bool {
    gate_divergence(expected, unrecorded, row, actual).is_none()
        && pipelined_match(&expected[row], actual)
}

/// Returns the Ts rows of the captured trace with the bus status `status`, as (row, address).
fn cycle_starts(expected: &[MooCycle], status: u8) -> impl Iterator<Item = (usize, u32)> + '_ {
    expected.iter().enumerate().filter_map(move |(row, clock)| {
        (clock.t_state == TState::Ts as u8 && clock.bus_status & STATUS_LINES == status)
            .then_some((row, clock.address & ADDRESS_LINES))
    })
}

/// Returns for every row of the captured trace whether the pipelined lines of the core are
/// known to be open there. Category 2 of these rows is no evidence for a pattern match.
///
/// Two regions are open. After an exception, the rows from the Tc of the read of the vector
/// segment word to the end of the trace: the BHE# of that Tc, the Ti rows before the restart
/// of the code fetch and every row after it. In a read modify write sequence, the rows after
/// the Tc of the read up to the Tc of the write to the same address.
fn open_pipelined_rows(test: &MooTest) -> Vec<bool> {
    let expected = &test.cycles;
    let mut open = vec![false; expected.len()];
    if let Some(exception) = test.exception {
        let segment_address = u32::from(exception.number) * VECTOR_BYTES + VECTOR_SEGMENT_OFFSET;
        let vector_read = cycle_starts(expected, STATUS_MEMORY_READ)
            .filter(|&(_, address)| address == segment_address)
            .map(|(row, _)| row)
            .last();
        if let Some(vector_read) = vector_read
            && vector_read + 1 < open.len()
        {
            open[vector_read + 1..].fill(true);
        }
    }
    for (write, write_address) in cycle_starts(expected, STATUS_MEMORY_WRITE) {
        let read = cycle_starts(expected, STATUS_MEMORY_READ)
            .filter(|&(row, address)| row < write && address == write_address)
            .map(|(row, _)| row)
            .last();
        if let Some(read) = read {
            let first = read + 2;
            let last = (write + 1).min(expected.len() - 1);
            if first <= last {
                open[first..=last].fill(true);
            }
        }
    }
    open
}

/// Returns true when every slip of a set is evidence on its own. A single slip always is. In a
/// set with more slips, the set without a slip must fail in the rows from that slip up to the
/// row before the next slip of the set, or up to the end of the trace for the last slip. A row
/// fails in a gate column or in category 2 outside the open rows of `open_pipelined_rows`.
fn every_slip_supported(clocks: &[ActualClock], test: &MooTest, set: &[usize]) -> bool {
    let expected = &test.cycles;
    let length = expected.len();
    let open = open_pipelined_rows(test);
    let unrecorded = unrecorded_lanes(expected);
    slips_supported(set, length, |reduced, rows| {
        let trace = slipped_trace(clocks, reduced, length);
        rows.into_iter().any(|row| {
            gate_divergence(expected, &unrecorded, row, &trace[row]).is_some()
                || (!open[row] && !pipelined_match(&expected[row], &trace[row]))
        })
    })
}

/// Returns true when every slip of `set` has evidence: `fails` reports a failing row of the
/// set without the slip in the rows from that slip up to the row before the next slip, or up to
/// `length` for the last slip. A single slip always has evidence.
fn slips_supported(
    set: &[usize],
    length: usize,
    mut fails: impl FnMut(&[usize], std::ops::Range<usize>) -> bool,
) -> bool {
    if set.len() == 1 {
        return true;
    }
    (0..set.len()).all(|left_out| {
        let reduced: Vec<usize> = set
            .iter()
            .enumerate()
            .filter(|&(index, _)| index != left_out)
            .map(|(_, &row)| row)
            .collect();
        let end = set.get(left_out + 1).copied().unwrap_or(length);
        fails(&reduced, set[left_out]..end)
    })
}

/// Extends the slip set `chosen` by later slip rows and collects every set whose trace matches
/// the expected trace completely in the gate and category 2 columns. A later slip leaves the
/// rows before it unchanged and must lie at or before the first mismatch of the current set.
/// A matching set is not extended: a further slip that keeps the match leaves the compared
/// columns unchanged and is no evidence.
fn search_slip_sets(
    clocks: &[ActualClock],
    expected: &[MooCycle],
    unrecorded: &[u16],
    chosen: &mut Vec<usize>,
    found: &mut Vec<Vec<usize>>,
) {
    let length = expected.len();
    let trace = slipped_trace(clocks, chosen, length);
    let first_mismatch =
        (0..length).find(|&row| !clock_matches(expected, unrecorded, row, &trace[row]));
    let Some(first_mismatch) = first_mismatch else {
        if !chosen.is_empty() {
            found.push(chosen.clone());
        }
        return;
    };
    if chosen.len() == MAXIMUM_SLIPS {
        return;
    }
    let first_row = chosen.last().map_or(0, |&row| row + 1);
    let last_row = first_mismatch;
    for row in first_row..=last_row {
        if switching_lines(clocks, row, chosen.len()) < MINIMUM_SWITCHING_LINES {
            continue;
        }
        chosen.push(row);
        search_slip_sets(clocks, expected, unrecorded, chosen, found);
        chosen.pop();
    }
}

/// Matching slip sets of a test.
pub struct SlipSets {
    /// Every matching set of slip rows.
    pub sets: Vec<Vec<usize>>,
    /// True for a set whose every slip is evidence on its own.
    pub supported: Vec<bool>,
}

impl SlipSets {
    /// Returns the unique match: the only matching set, when each of its slips is evidence.
    /// The match says nothing about the cause of the trace.
    pub fn unique_match(&self) -> Option<&[usize]> {
        match (&self.sets[..], &self.supported[..]) {
            ([set], [true]) => Some(set),
            _ => None,
        }
    }

    /// Returns the slip count of an ambiguous match: more than one set matches, every set has
    /// the same number of slips, and every slip of at least one set is evidence on its own. The
    /// match says nothing about the cause of the trace.
    pub fn ambiguous_match(&self) -> Option<usize> {
        let slips = self.sets.first()?.len();
        let same_count = self.sets.iter().all(|set| set.len() == slips);
        let supported = self.supported.iter().any(|&supported| supported);
        (self.sets.len() > 1 && same_count && supported).then_some(slips)
    }
}

/// Returns true when the slip sets of a failing test meet the rule of a list entry with `slips`
/// half slips: the unique match, or with `ambiguous` the ambiguous match.
fn entry_matches(found: &SlipSets, slips: usize, ambiguous: bool) -> bool {
    if ambiguous {
        found.ambiguous_match() == Some(slips)
    } else {
        found.unique_match().map(<[usize]>::len) == Some(slips)
    }
}

/// Returns every set of one to three half slip rows for which the core trace matches the
/// expected trace completely in the gate and category 2 columns and the final state matches.
/// Each slip row switches at least `MINIMUM_SWITCHING_LINES` address lines.
pub fn slip_sets(bus: &mut TestBus, test: &MooTest, flags_mask: u16) -> SlipSets {
    let length = test.cycles.len();
    let execution = execute(bus, test, length + 2);
    let mut sets = Vec::new();
    if execution.stop.is_none()
        && final_differences(bus, test, &execution.state, flags_mask).is_empty()
    {
        search_slip_sets(
            &execution.clocks,
            &test.cycles,
            &unrecorded_lanes(&test.cycles),
            &mut Vec::new(),
            &mut sets,
        );
    }
    let supported = sets
        .iter()
        .map(|set| every_slip_supported(&execution.clocks, test, set))
        .collect();
    SlipSets { sets, supported }
}

/// Checks every entry of the list of traces that match the clock slip pattern: the test exists,
/// fails the gate with the core trace and matches completely under exactly one set of slip rows
/// with the listed number of slips, and every slip of the set is evidence on its own. An entry
/// with the ambiguous marker matches under more than one set instead, all with the listed number
/// of slips, and at least one of them has every slip as evidence. The check proves the pattern
/// match and nothing about the cause. Panics with the failing entries.
pub fn check_list() {
    let mut grouped: HashMap<String, Vec<(String, usize, bool)>> = HashMap::new();
    for entry in load_list() {
        grouped
            .entry(entry.stem)
            .or_default()
            .push((entry.hash, entry.slips, entry.ambiguous));
    }
    let mut bus = TestBus::new();
    let mut failures = Vec::new();
    for (stem, entries) in &grouped {
        let tests = load_tests(&suite_directory().join(format!("{stem}.MOO.gz")));
        for (hash, slips, ambiguous) in entries {
            let Some(test) = tests.iter().find(|test| &test.hash == hash) else {
                failures.push(format!("{stem} {hash}: no such test"));
                continue;
            };
            let flags_mask = status_and_mask(stem, &test.bytes).map_or(0xFFFF, |(_, mask)| mask);
            if run_test(&mut bus, test, flags_mask).passed() {
                failures.push(format!("{stem} #{}: passes without a slip", test.index));
                continue;
            }
            let found = slip_sets(&mut bus, test, flags_mask);
            if !entry_matches(&found, *slips, *ambiguous) {
                failures.push(format!(
                    "{stem} #{}: slip sets {:?}, supported {:?}",
                    test.index, found.sets, found.supported
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "entries without a unique match of the clock slip pattern:\n{}",
        failures.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::{SlipSets, entry_matches, slips_supported};

    #[test]
    fn ambiguous_entry_matches_two_sets_with_the_listed_slip_count() {
        let found = SlipSets {
            sets: vec![vec![9], vec![10]],
            supported: vec![true, true],
        };
        assert!(entry_matches(&found, 1, true));
        assert!(!entry_matches(&found, 1, false));
    }

    #[test]
    fn unique_match_with_the_ambiguous_marker_fails() {
        let found = SlipSets {
            sets: vec![vec![9]],
            supported: vec![true],
        };
        assert!(entry_matches(&found, 1, false));
        assert!(!entry_matches(&found, 1, true));
    }

    #[test]
    fn ambiguous_entry_without_a_supported_set_fails() {
        let found = SlipSets {
            sets: vec![vec![9, 30], vec![10, 30]],
            supported: vec![false, false],
        };
        assert!(!entry_matches(&found, 2, true));
        assert!(!entry_matches(&found, 2, false));
    }

    #[test]
    fn ambiguous_entry_with_sets_of_different_slip_counts_fails() {
        let found = SlipSets {
            sets: vec![vec![9], vec![10, 14]],
            supported: vec![true, true],
        };
        assert!(!entry_matches(&found, 1, true));
        assert!(!entry_matches(&found, 2, true));
    }

    #[test]
    fn middle_slip_needs_evidence_before_the_next_slip() {
        let failing_rows = |reduced: &[usize]| match reduced {
            [16, 51] | [51] => vec![14],
            _ => vec![52],
        };
        let supported = slips_supported(&[14, 16, 51], 60, |reduced, rows| {
            failing_rows(reduced).iter().any(|row| rows.contains(row))
        });
        assert!(!supported);
        assert!(slips_supported(&[14, 51], 60, |reduced, rows| {
            failing_rows(reduced).iter().any(|row| rows.contains(row))
        }));
    }
}
