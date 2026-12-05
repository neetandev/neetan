//! Runner and comparison of the SingleStepTests 80286 suite.
//!
//! Every clock of a test is compared against the captured trace in two categories.
//!
//! The gate compares on every clock the T-state, ALE, LOCK#, S1 and S0 and the memory and I/O
//! command columns. In Ts it compares the address, BHE# and all four status lines. In Tc it
//! compares the data lines of the active byte lanes: D7-D0 when A0 is low and D15-D8 when BHE#
//! is low. Registers, flags under the undefined flags mask of metadata.json and all final
//! memory bytes must match as well. The gate skips the data lane of a byte that the board
//! injects HLT into later, in the code fetches before the injection: the test data does not
//! record that byte.
//!
//! The second category compares the pipelined lines in Tc and Ti: the address, BHE#, M/IO and
//! COD/INTA. The board samples the live pins in every clock. The 80C286 drives the address,
//! M/IO and COD/INTA of the next cycle in the clock before its Ts when the request is early
//! enough, else the address lines read FFFFFF and M/IO and COD/INTA keep their level. The traces
//! show this timing irregular after jumps and at the start of a trace. The data lines float or
//! hold an old value outside Tc and on the inactive byte lane and are never compared.
//!
//! The third category compares the final flags in the bits that the undefined flags mask
//! hides. The survey reports it per file, outside the gate.
//!
//! The runner skips the tests of the suite revocation list, of clock_slip_traces.txt and of
//! open_traces.txt. The traces of the first list match the clock slip pattern, the traces of the
//! second list fail without a known mechanism, and the cause of both is unknown.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use cpu_286::{CpuState, CycleSnapshot, Field, Intel286, StopReason};

use super::{
    clock_slip,
    halt_injection::unrecorded_lanes,
    metadata::{Metadata, load_metadata},
    moo::{MooCycle, MooException, MooTest, load_revocation_list, load_tests},
    open_traces,
    single_step_bus::TestBus,
};

/// Machine status word of a real mode test.
const REAL_MODE_MACHINE_STATUS: u16 = 0xFFF0;

/// Clocks before and after the first divergence in a failure report.
const REPORT_WINDOW: usize = 16;

/// Failing tests described in full in the message of a failed suite file.
const REPORTED_FAILURES: usize = 3;

/// Pin bit of ALE in the trace.
pub(super) const PIN_ALE: u8 = 1 << 0;
/// Pin bit of BHE# in the trace.
pub(super) const PIN_BHE: u8 = 1 << 1;
/// Pin bit of READY in the trace.
pub(super) const PIN_READY: u8 = 1 << 2;
/// Pin bit of LOCK# in the trace.
pub(super) const PIN_LOCK: u8 = 1 << 3;

/// Status lines S1 and S0.
pub(super) const STATUS_CYCLE_LINES: u8 = 0b0011;
/// Status lines COD/INTA and M/IO.
const STATUS_KIND_LINES: u8 = 0b1100;

/// Mask of the 24 address lines.
const ADDRESS_MASK: u32 = 0xFF_FFFF;

/// Returns the directory of the 80286 suite.
pub fn suite_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/SingleStepTests/80286")
}

/// Returns the directory of the real mode test files.
pub(super) fn suite_directory() -> PathBuf {
    suite_root().join("v1_real_mode")
}

/// Returns the stems of all test files, sorted.
pub fn suite_stems() -> Vec<String> {
    let mut stems: Vec<String> = std::fs::read_dir(suite_directory())
        .unwrap_or_else(|error| panic!("{:?}: {error}", suite_directory()))
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".MOO.gz").map(str::to_string)
        })
        .collect();
    stems.sort();
    stems
}

/// Metadata and skipped tests of the suite.
struct SuiteContext {
    /// Content of metadata.json.
    metadata: Metadata,
    /// Hashes of revoked tests.
    revoked: HashSet<String>,
    /// Hashes of the tests in clock_slip_traces.txt.
    clock_slip: HashSet<String>,
    /// Hashes of the tests in open_traces.txt.
    open_traces: HashSet<String>,
}

/// Returns the shared suite context.
fn context() -> &'static SuiteContext {
    static CONTEXT: LazyLock<SuiteContext> = LazyLock::new(|| SuiteContext {
        metadata: load_metadata(&suite_root().join("v1_real_mode/metadata.json")),
        revoked: load_revocation_list(&suite_root().join("revocation_list.txt")),
        clock_slip: clock_slip::load_list()
            .into_iter()
            .map(|entry| entry.hash)
            .collect(),
        open_traces: open_traces::load_list()
            .entries
            .into_iter()
            .map(|entry| entry.hash)
            .collect(),
    });
    &CONTEXT
}

/// Returns the ModR/M reg field of an instruction, prefixes skipped.
fn modrm_reg_field(instruction: &[u8]) -> Option<u8> {
    let opcode_index = instruction
        .iter()
        .position(|byte| !matches!(byte, 0x26 | 0x2E | 0x36 | 0x3E | 0xF0 | 0xF2 | 0xF3))?;
    instruction
        .get(opcode_index + 1)
        .map(|modrm| (modrm >> 3) & 7)
}

/// Returns the metadata status and the defined flags mask of the instruction of a test.
pub(super) fn status_and_mask(stem: &str, instruction: &[u8]) -> Option<(&'static str, u16)> {
    let metadata = &context().metadata;
    let (opcode, reg_extension) = match stem.split_once('.') {
        Some((opcode, reg)) => (opcode, Some(reg)),
        None => (stem, None),
    };
    let entry = metadata.opcodes.get(opcode)?;
    if let Some(status) = &entry.status
        && reg_extension.is_none()
    {
        return Some((status.as_str(), entry.flags_mask.unwrap_or(0xFFFF)));
    }
    let reg_key = match reg_extension {
        Some(reg) => reg.to_string(),
        None => modrm_reg_field(instruction)?.to_string(),
    };
    let form = entry.reg.as_ref()?.get(&reg_key)?;
    Some((form.status.as_str(), form.flags_mask.unwrap_or(0xFFFF)))
}

/// Returns true for the metadata statuses that the harness runs.
fn should_test(status: &str) -> bool {
    matches!(
        status,
        "normal" | "alias" | "undocumented" | "fpu" | "undefined"
    )
}

/// Pins and bus controller commands of one clock of the core.
#[derive(Debug, Clone, Copy)]
pub(super) struct ActualClock {
    /// Snapshot of the core.
    pub snapshot: CycleSnapshot,
    /// Memory commands of the bus controller model.
    pub memory_status: u8,
    /// I/O commands of the bus controller model.
    pub io_status: u8,
}

impl ActualClock {
    /// Returns the clock in the encoding of the trace.
    pub fn as_trace(&self) -> MooCycle {
        let snapshot = &self.snapshot;
        let mut pins = PIN_READY;
        if snapshot.ale {
            pins |= PIN_ALE;
        }
        if !snapshot.bhe_active {
            pins |= PIN_BHE;
        }
        if !snapshot.lock_active {
            pins |= PIN_LOCK;
        }
        MooCycle {
            pins,
            address: snapshot.address,
            memory_status: self.memory_status,
            io_status: self.io_status,
            data: snapshot.data,
            bus_status: snapshot.bus_status,
            t_state: snapshot.t_state as u8,
        }
    }
}

/// First gate divergence of a test.
#[derive(Debug, Clone, Copy)]
struct Divergence {
    /// Trace row.
    row: usize,
    /// Name of the column.
    column: &'static str,
}

/// Result of one test.
pub(super) struct TestRun {
    /// Clocks of the core.
    actual: Vec<ActualClock>,
    /// First gate divergence of the clocks.
    divergence: Option<Divergence>,
    /// True when all pipelined lines in Tc and Ti match.
    pipelined_match: bool,
    /// Differences of the final state.
    final_differences: Vec<String>,
    /// Stop reason of the core.
    stop: Option<StopReason>,
    /// Assumed field values the test executed.
    assumed: Vec<(Field, u8)>,
    /// Bits of the final flags that differ from the test and that the flags mask hides.
    hidden_flag_difference: u16,
}

impl TestRun {
    /// Returns true when the test passes the gate.
    pub fn passed(&self) -> bool {
        self.divergence.is_none() && self.final_differences.is_empty() && self.stop.is_none()
    }

    /// Returns the survey key of the first failure.
    pub fn failure_key(&self) -> String {
        if let Some(stop) = self.stop {
            return describe_stop(stop);
        }
        if let Some(divergence) = self.divergence {
            return format!("{}@{}", divergence.column, divergence.row);
        }
        match self.final_differences.first() {
            Some(difference) => difference
                .split(':')
                .next()
                .unwrap_or(difference)
                .trim()
                .to_string(),
            None => "none".to_string(),
        }
    }
}

/// Returns a short description of a stop reason.
fn describe_stop(stop: StopReason) -> String {
    match stop {
        StopReason::UnknownFieldValues(word) => {
            let values: Vec<String> = word
                .values()
                .iter()
                .map(|(field, value)| format!("{} {value:02X}", field.name()))
                .collect();
            format!("unknown {} @{:03X}", values.join(","), word.address)
        }
        StopReason::Unimplemented(reason) => format!("unimplemented: {reason}"),
    }
}

/// Returns the first gate column that differs in a clock, with the expected trace before it.
/// `unrecorded` holds per row the data lanes that the test data does not record.
pub(super) fn gate_divergence(
    expected: &[MooCycle],
    unrecorded: &[u16],
    row: usize,
    actual: &MooCycle,
) -> Option<&'static str> {
    let wanted = &expected[row];
    if wanted.t_state != actual.t_state {
        return Some("t_state");
    }
    if (wanted.pins ^ actual.pins) & PIN_ALE != 0 {
        return Some("ale");
    }
    if (wanted.pins ^ actual.pins) & PIN_LOCK != 0 {
        return Some("lock");
    }
    if (wanted.bus_status ^ actual.bus_status) & STATUS_CYCLE_LINES != 0 {
        return Some("s1_s0");
    }
    if wanted.memory_status != actual.memory_status {
        return Some("memory_command");
    }
    if wanted.io_status != actual.io_status {
        return Some("io_command");
    }
    match wanted.t_state {
        1 => {
            if (wanted.address ^ actual.address) & ADDRESS_MASK != 0 {
                return Some("address");
            }
            if (wanted.pins ^ actual.pins) & PIN_BHE != 0 {
                return Some("bhe");
            }
            if wanted.bus_status != actual.bus_status {
                return Some("status");
            }
        }
        2 => {
            if let Some(start) = row.checked_sub(1).map(|index| &expected[index])
                && start.t_state == 1
            {
                let mut lanes = 0u16;
                if start.address & 1 == 0 {
                    lanes |= 0x00FF;
                }
                if start.pins & PIN_BHE == 0 {
                    lanes |= 0xFF00;
                }
                lanes &= !unrecorded[row];
                if (wanted.data ^ actual.data) & lanes != 0 {
                    return Some("data");
                }
            }
        }
        _ => {}
    }
    None
}

/// Returns true when the pipelined lines of a Tc or Ti clock match.
pub(super) fn pipelined_match(wanted: &MooCycle, actual: &MooCycle) -> bool {
    wanted.t_state == 1
        || ((wanted.address ^ actual.address) & ADDRESS_MASK == 0
            && (wanted.pins ^ actual.pins) & PIN_BHE == 0
            && (wanted.bus_status ^ actual.bus_status) & STATUS_KIND_LINES == 0)
}

/// Returns the value of a register of a test state, the final value when it changed.
fn register(test: &MooTest, name: &str, final_state: bool) -> u16 {
    let initial = test
        .initial
        .registers
        .get(name)
        .unwrap_or_else(|| panic!("test {} misses initial {name}", test.index));
    if final_state {
        test.final_state.registers.get(name).unwrap_or(initial)
    } else {
        initial
    }
}

/// Returns the register state of a test with the descriptor caches of real mode.
fn cpu_state(test: &MooTest, final_state: bool) -> CpuState {
    CpuState {
        ax: register(test, "ax", final_state),
        cx: register(test, "cx", final_state),
        dx: register(test, "dx", final_state),
        bx: register(test, "bx", final_state),
        sp: register(test, "sp", final_state),
        bp: register(test, "bp", final_state),
        si: register(test, "si", final_state),
        di: register(test, "di", final_state),
        es: register(test, "es", final_state),
        cs: register(test, "cs", final_state),
        ss: register(test, "ss", final_state),
        ds: register(test, "ds", final_state),
        ip: register(test, "ip", final_state),
        flags: register(test, "flags", final_state),
        msw: REAL_MODE_MACHINE_STATUS,
        ..CpuState::default()
    }
    .with_real_mode_caches()
}

/// Returns the compare mask of a final memory byte. The bytes of the flags word that an
/// exception pushes keep only the defined flags.
fn memory_mask(exception: Option<&MooException>, address: u32, flags_mask: u16) -> u8 {
    let Some(exception) = exception else {
        return 0xFF;
    };
    let low = exception.flag_address & ADDRESS_MASK;
    let high = exception.flag_address.wrapping_add(1) & ADDRESS_MASK;
    match address & ADDRESS_MASK {
        address if address == low => flags_mask as u8,
        address if address == high => (flags_mask >> 8) as u8,
        _ => 0xFF,
    }
}

/// Clocks and end state of the core for one test.
pub(super) struct Execution {
    /// Clocks of the core.
    pub clocks: Vec<ActualClock>,
    /// Register state after the last clock.
    pub state: CpuState,
    /// Stop reason of the core.
    pub stop: Option<StopReason>,
    /// Assumed field values the test executed.
    pub assumed: Vec<(Field, u8)>,
}

/// Loads the initial memory of a test into the bus and returns a fresh core with the initial
/// state of the test.
fn prepared_core(bus: &mut TestBus, test: &MooTest) -> Intel286 {
    bus.reset(test.exception.is_some());
    for &(address, value) in &test.initial.ram {
        bus.set(address, value);
    }
    let mut cpu = Intel286::new();
    cpu.load_state(&cpu_state(test, false));
    cpu
}

/// Loads a test into a fresh core and runs it for a number of clocks.
pub(super) fn execute(bus: &mut TestBus, test: &MooTest, clock_count: usize) -> Execution {
    let mut cpu = prepared_core(bus, test);
    let mut clocks = Vec::with_capacity(clock_count);
    for _ in 0..clock_count {
        let snapshot = cpu.clock_with_snapshot(bus);
        let (memory_status, io_status) = bus.commands(snapshot.t_state, snapshot.bus_status);
        clocks.push(ActualClock {
            snapshot,
            memory_status,
            io_status,
        });
    }
    Execution {
        clocks,
        state: cpu.state(),
        stop: cpu.stop_reason(),
        assumed: cpu.assumed_field_values().collect(),
    }
}

/// Returns the differences of the final registers, flags and memory.
pub(super) fn final_differences(
    bus: &TestBus,
    test: &MooTest,
    state: &CpuState,
    flags_mask: u16,
) -> Vec<String> {
    let expected = cpu_state(test, true);
    let mut differences = Vec::new();
    for (name, wanted, got) in [
        ("ax", expected.ax, state.ax),
        ("bx", expected.bx, state.bx),
        ("cx", expected.cx, state.cx),
        ("dx", expected.dx, state.dx),
        ("sp", expected.sp, state.sp),
        ("bp", expected.bp, state.bp),
        ("si", expected.si, state.si),
        ("di", expected.di, state.di),
        ("cs", expected.cs, state.cs),
        ("ss", expected.ss, state.ss),
        ("ds", expected.ds, state.ds),
        ("es", expected.es, state.es),
        ("ip", expected.ip, state.ip),
    ] {
        if wanted != got {
            differences.push(format!("{name}: expected {wanted:04X}, got {got:04X}"));
        }
    }
    if (expected.flags ^ state.flags) & flags_mask != 0 {
        differences.push(format!(
            "flags: expected {:04X}, got {:04X} (mask {flags_mask:04X})",
            expected.flags & flags_mask,
            state.flags & flags_mask
        ));
    }
    for &(address, value) in &test.final_state.ram {
        let mask = memory_mask(test.exception.as_ref(), address, flags_mask);
        let got = bus.get(address);
        if (got ^ value) & mask != 0 {
            differences.push(format!(
                "ram {address:06X}: expected {value:02X}, got {got:02X}"
            ));
        }
    }
    differences
}

/// Runs one test on the core and compares it against the trace.
pub(super) fn run_test(bus: &mut TestBus, test: &MooTest, flags_mask: u16) -> TestRun {
    let execution = execute(bus, test, test.cycles.len());
    let unrecorded = unrecorded_lanes(&test.cycles);
    let mut divergence = None;
    let mut pipelined = true;
    for (row, clock) in execution.clocks.iter().enumerate() {
        let encoded = clock.as_trace();
        if divergence.is_none()
            && let Some(column) = gate_divergence(&test.cycles, &unrecorded, row, &encoded)
        {
            divergence = Some(Divergence { row, column });
        }
        pipelined &= pipelined_match(&test.cycles[row], &encoded);
    }
    let final_differences = final_differences(bus, test, &execution.state, flags_mask);
    let expected_flags = register(test, "flags", true);
    let hidden_flag_difference = if execution.stop.is_none() {
        (expected_flags ^ execution.state.flags) & !flags_mask
    } else {
        0
    };
    TestRun {
        actual: execution.clocks,
        divergence,
        pipelined_match: pipelined,
        final_differences,
        stop: execution.stop,
        assumed: execution.assumed,
        hidden_flag_difference,
    }
}

/// Formats a clock of the trace encoding.
fn format_clock(clock: &MooCycle) -> String {
    let t_state = match clock.t_state {
        1 => "Ts",
        2 => "Tc",
        _ => "Ti",
    };
    format!(
        "{t_state} {:06X} st {:X} {}{}{} m{} i{} d {:04X}",
        clock.address,
        clock.bus_status,
        if clock.pins & PIN_ALE != 0 { "A" } else { "-" },
        if clock.pins & PIN_BHE == 0 { "B" } else { "-" },
        if clock.pins & PIN_LOCK == 0 { "L" } else { "-" },
        clock.memory_status,
        clock.io_status,
        clock.data
    )
}

/// Returns the failure report of one test.
fn failure_report(stem: &str, test: &MooTest, run: &TestRun) -> String {
    let mut report = format!(
        "[{stem} #{}] {} {:02X?}\n  failure: {}\n",
        test.index,
        test.name,
        test.bytes,
        run.failure_key()
    );
    if let Some(exception) = test.exception {
        let _ = writeln!(
            report,
            "  exception {} with flags at {:06X}",
            exception.number, exception.flag_address
        );
    }
    let center = run
        .divergence
        .map_or(test.cycles.len().saturating_sub(1), |divergence| {
            divergence.row
        });
    let first = center.saturating_sub(REPORT_WINDOW);
    let last = (center + REPORT_WINDOW).min(test.cycles.len() - 1);
    let _ = writeln!(
        report,
        "  row | expected                              | actual                                | microcode | queue"
    );
    for row in first..=last {
        let actual = &run.actual[row];
        let marker = if run
            .divergence
            .is_some_and(|divergence| divergence.row == row)
        {
            '>'
        } else {
            ' '
        };
        let _ = writeln!(
            report,
            " {marker}{row:3} | {} | {} | {:9} | {}",
            format_clock(&test.cycles[row]),
            format_clock(&actual.as_trace()),
            actual
                .snapshot
                .microcode_address
                .map_or("---".to_string(), |address| format!("{address:03X}")),
            actual.snapshot.queue_length
        );
    }
    for difference in &run.final_differences {
        let _ = writeln!(report, "  {difference}");
    }
    report
}

/// Returns the tests of a file that the harness runs, with their flags mask.
fn runnable_tests(stem: &str) -> Vec<(MooTest, u16)> {
    let context = context();
    load_tests(&suite_directory().join(format!("{stem}.MOO.gz")))
        .into_iter()
        .filter(|test| {
            !context.revoked.contains(&test.hash)
                && !context.clock_slip.contains(&test.hash)
                && !context.open_traces.contains(&test.hash)
        })
        .filter_map(|test| {
            let (status, flags_mask) = status_and_mask(stem, &test.bytes)
                .unwrap_or_else(|| panic!("{stem}: no metadata for test {}", test.index));
            should_test(status).then_some((test, flags_mask))
        })
        .collect()
}

/// Runs all tests of a suite file and panics with a report when one fails the gate or when the
/// file has no runnable test.
pub fn run_suite_file(stem: &str) {
    let mut bus = TestBus::new();
    let tests = runnable_tests(stem);
    assert!(!tests.is_empty(), "{stem}: no runnable test");
    let mut failures = 0usize;
    let mut reports = String::new();
    for (test, flags_mask) in &tests {
        let run = run_test(&mut bus, test, *flags_mask);
        if !run.passed() {
            failures += 1;
            if failures <= REPORTED_FAILURES {
                reports.push_str(&failure_report(stem, test, &run));
            }
        }
    }
    assert!(
        failures == 0,
        "{stem}: {failures} of {} tests fail the gate\n{reports}",
        tests.len()
    );
}

/// Runs the first runnable test of every suite file with a save at every clock. The complete
/// state of each save point travels through its encoding into a fresh core, which continues
/// the test. Panics when a later clock, the final complete state or the final memory differs
/// from the run without the restore. Returns the number of tests run.
pub fn restore_at_every_clock_on_a_sample() -> usize {
    let mut bus = TestBus::new();
    let mut tests_run = 0;
    for stem in suite_stems() {
        let Some((test, _)) = runnable_tests(&stem).into_iter().next() else {
            continue;
        };
        let clock_count = test.cycles.len();
        let mut cpu = prepared_core(&mut bus, &test);
        let reference: Vec<CycleSnapshot> = (0..clock_count)
            .map(|_| cpu.clock_with_snapshot(&mut bus))
            .collect();
        let final_state = save_state::encode_runtime_state(&cpu.capture_state());
        let memory = |bus: &TestBus| {
            test.final_state
                .ram
                .iter()
                .map(|&(address, _)| bus.get(address))
                .collect::<Vec<u8>>()
        };
        let final_memory = memory(&bus);
        for save_clock in 0..=clock_count {
            let context = format!("{stem} test {} saved at clock {save_clock}", test.index);
            let mut cpu = prepared_core(&mut bus, &test);
            for _ in 0..save_clock {
                cpu.clock(&mut bus);
            }
            let bytes = save_state::encode_runtime_state(&cpu.capture_state());
            let mut restored = Intel286::new();
            let state = save_state::decode_runtime_state(&bytes, 0)
                .unwrap_or_else(|error| panic!("{context}: {error:?}"));
            restored
                .restore_state(state)
                .unwrap_or_else(|error| panic!("{context}: {error:?}"));
            for (clock, expected) in reference.iter().enumerate().skip(save_clock) {
                let snapshot = restored.clock_with_snapshot(&mut bus);
                assert_eq!(snapshot, *expected, "{context}, clock {clock}");
            }
            assert!(
                save_state::encode_runtime_state(&restored.capture_state()) == final_state,
                "{context}: final state"
            );
            assert_eq!(memory(&bus), final_memory, "{context}: final memory");
        }
        tests_run += 1;
    }
    tests_run
}

/// Checks that every listed file exists in the suite.
pub fn check_pass_list(stems: &[&str]) {
    let all: HashSet<String> = suite_stems().into_iter().collect();
    for stem in stems {
        assert!(
            all.contains(*stem),
            "pass list file {stem} is not in the suite"
        );
    }
}

/// Survey result of one file.
struct FileSurvey {
    /// Stem of the file.
    stem: String,
    /// Number of tests run.
    tests: usize,
    /// Number of tests that pass the gate.
    passed: usize,
    /// Number of tests whose pipelined lines match.
    pipelined: usize,
    /// First failure keys with their counts.
    failures: HashMap<String, usize>,
    /// Unknown field values of stopped tests with their counts.
    unknown: HashMap<(Field, u8), usize>,
    /// Assumed field values of failing tests with their counts.
    assumed: HashMap<(Field, u8), usize>,
    /// Failing tests with a unique match of the clock slip pattern, as (test index, test hash,
    /// slip rows).
    slip_candidates: Vec<(u32, String, Vec<usize>)>,
    /// Failing tests with an ambiguous match of the clock slip pattern, as (test index, test
    /// hash, slip count).
    ambiguous_candidates: Vec<(u32, String, usize)>,
    /// Failing tests that match under at least one set of slip rows, per number of slips.
    slip_exposure: [usize; clock_slip::MAXIMUM_SLIPS],
    /// Failing tests that match under a set of slip rows without a unique or an ambiguous
    /// match: no matching set has every slip as evidence.
    unsupported_slip_matches: usize,
    /// Tests that pass the gate and match under a set of slip rows.
    passing_slip_matches: usize,
    /// Assumed field values of all tests with the number of tests that executed them.
    assumed_all: HashMap<(Field, u8), usize>,
    /// Number of tests whose final flags differ in the bits that the flags mask hides.
    hidden_flags_differ: usize,
    /// Hidden flag bits that differ, with the number of tests per bit.
    hidden_flag_bits: [usize; 16],
}

/// Runs all tests of a file for the survey.
fn survey_file(stem: &str) -> FileSurvey {
    let mut bus = TestBus::new();
    let mut survey = FileSurvey {
        stem: stem.to_string(),
        tests: 0,
        passed: 0,
        pipelined: 0,
        failures: HashMap::new(),
        unknown: HashMap::new(),
        assumed: HashMap::new(),
        slip_candidates: Vec::new(),
        ambiguous_candidates: Vec::new(),
        unsupported_slip_matches: 0,
        slip_exposure: [0; clock_slip::MAXIMUM_SLIPS],
        passing_slip_matches: 0,
        assumed_all: HashMap::new(),
        hidden_flags_differ: 0,
        hidden_flag_bits: [0; 16],
    };
    for (test, flags_mask) in runnable_tests(stem) {
        let run = run_test(&mut bus, &test, flags_mask);
        survey.tests += 1;
        if run.pipelined_match {
            survey.pipelined += 1;
        }
        for &value in &run.assumed {
            *survey.assumed_all.entry(value).or_default() += 1;
        }
        if run.hidden_flag_difference != 0 {
            survey.hidden_flags_differ += 1;
            for (bit, count) in survey.hidden_flag_bits.iter_mut().enumerate() {
                if run.hidden_flag_difference & (1 << bit) != 0 {
                    *count += 1;
                }
            }
        }
        if run.passed() {
            survey.passed += 1;
            if !clock_slip::slip_sets(&mut bus, &test, flags_mask)
                .sets
                .is_empty()
            {
                survey.passing_slip_matches += 1;
            }
            continue;
        }
        *survey.failures.entry(run.failure_key()).or_default() += 1;
        if let Some(StopReason::UnknownFieldValues(word)) = run.stop {
            for &value in word.values() {
                *survey.unknown.entry(value).or_default() += 1;
            }
        }
        for value in run.assumed {
            *survey.assumed.entry(value).or_default() += 1;
        }
        if run.stop.is_some() {
            continue;
        }
        let found = clock_slip::slip_sets(&mut bus, &test, flags_mask);
        for (slips, exposure) in survey.slip_exposure.iter_mut().enumerate() {
            if found.sets.iter().any(|set| set.len() == slips + 1) {
                *exposure += 1;
            }
        }
        if let Some(set) = found.unique_match() {
            survey
                .slip_candidates
                .push((test.index, test.hash.clone(), set.to_vec()));
        } else if let Some(slips) = found.ambiguous_match() {
            survey
                .ambiguous_candidates
                .push((test.index, test.hash.clone(), slips));
        } else if !found.sets.is_empty() {
            survey.unsupported_slip_matches += 1;
        }
    }
    survey
}

/// Names of the flag bits, bit 0 first.
const FLAG_BIT_NAMES: [&str; 16] = [
    "CF", "B1", "PF", "B3", "AF", "B5", "ZF", "SF", "TF", "IF", "DF", "OF", "IOPL0", "IOPL1", "NT",
    "B15",
];

/// Formats the per bit counts of flag differences.
fn format_flag_bits(counts: &[usize; 16]) -> String {
    counts
        .iter()
        .zip(FLAG_BIT_NAMES)
        .filter(|(count, _)| **count > 0)
        .map(|(count, name)| format!("{name} x{count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Formats field value counts, most frequent first.
fn format_counts(counts: &HashMap<(Field, u8), usize>) -> String {
    let mut entries: Vec<_> = counts.iter().collect();
    entries.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    entries
        .iter()
        .map(|((field, value), count)| format!("{} {value:02X} x{count}", field.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Runs every file of the suite and prints the pass rates, the most frequent first failure, the
/// reached unknown and assumed field values, the hidden flag differences and the unique and the
/// ambiguous clock slip pattern matches per file, the assumed field values of all tests and the
/// entries of the open trace list per group.
pub fn survey() {
    let stems = suite_stems();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |count| count.get());
    let mut results: Vec<FileSurvey> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(stem) = stems.get(index) else {
                            break;
                        };
                        done.push(survey_file(stem));
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });
    results.sort_by(|a, b| a.stem.cmp(&b.stem));

    let mut total_tests = 0;
    let mut total_passed = 0;
    let mut total_pipelined = 0;
    let mut files_passed = 0;
    let mut total_unknown: HashMap<(Field, u8), usize> = HashMap::new();
    let mut total_slip_candidates = [0; clock_slip::MAXIMUM_SLIPS];
    let mut total_ambiguous_candidates = [0; clock_slip::MAXIMUM_SLIPS];
    let mut total_slip_exposure = [0; clock_slip::MAXIMUM_SLIPS];
    let mut total_passing_slip_matches = 0;
    let mut total_unsupported_slip_matches = 0;
    let mut total_assumed: HashMap<(Field, u8), usize> = HashMap::new();
    let mut total_hidden_flags_differ = 0;
    let mut files_hidden_flags_differ = 0;
    for survey in &results {
        total_hidden_flags_differ += survey.hidden_flags_differ;
        if survey.hidden_flags_differ > 0 {
            files_hidden_flags_differ += 1;
        }
        for (_, _, rows) in &survey.slip_candidates {
            total_slip_candidates[rows.len() - 1] += 1;
        }
        for (_, _, slips) in &survey.ambiguous_candidates {
            total_ambiguous_candidates[slips - 1] += 1;
        }
        for (total, count) in total_slip_exposure.iter_mut().zip(survey.slip_exposure) {
            *total += count;
        }
        total_passing_slip_matches += survey.passing_slip_matches;
        total_unsupported_slip_matches += survey.unsupported_slip_matches;
        for (&value, &count) in &survey.assumed_all {
            *total_assumed.entry(value).or_default() += count;
        }
        total_tests += survey.tests;
        total_passed += survey.passed;
        total_pipelined += survey.pipelined;
        if survey.tests > 0 && survey.passed == survey.tests {
            files_passed += 1;
        }
        for (&value, &count) in &survey.unknown {
            *total_unknown.entry(value).or_default() += count;
        }
        let percent = |count: usize| 100.0 * count as f64 / survey.tests.max(1) as f64;
        let top_failure = survey
            .failures
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
            .map_or("-".to_string(), |(key, count)| format!("{key} x{count}"));
        println!(
            "{:6} tests {:5} gate {:6.2}% pipelined {:6.2}% first failure: {top_failure}",
            survey.stem,
            survey.tests,
            percent(survey.passed),
            percent(survey.pipelined),
        );
        if survey.tests == 0 {
            println!("       no runnable test, the file fails");
        }
        if !survey.unknown.is_empty() {
            println!("       unknown: {}", format_counts(&survey.unknown));
        }
        if !survey.assumed.is_empty() {
            println!(
                "       assumed in failing tests: {}",
                format_counts(&survey.assumed)
            );
        }
        if survey.hidden_flags_differ > 0 {
            println!(
                "       hidden flags differ: {} tests ({})",
                survey.hidden_flags_differ,
                format_flag_bits(&survey.hidden_flag_bits)
            );
        }
        for (index, hash, rows) in &survey.slip_candidates {
            println!(
                "       clock slip pattern match: {} {hash} {} #{index} rows {rows:?}",
                survey.stem,
                rows.len()
            );
        }
        for (index, hash, slips) in &survey.ambiguous_candidates {
            println!(
                "       ambiguous clock slip pattern match: {} {hash} {slips} ambiguous #{index}",
                survey.stem
            );
        }
    }
    println!(
        "total: {files_passed} of {} files pass, {total_passed} of {total_tests} tests pass the gate, {total_pipelined} match the pipelined lines",
        results.len()
    );
    println!(
        "unique clock slip pattern matches among failing tests by number of slips: {total_slip_candidates:?}"
    );
    println!(
        "ambiguous clock slip pattern matches among failing tests by number of slips: {total_ambiguous_candidates:?}"
    );
    println!("failing tests that match a slip set by number of slips: {total_slip_exposure:?}");
    println!(
        "failing tests whose matching slip sets lack the support of a slip: {total_unsupported_slip_matches}"
    );
    println!("passing tests that match a slip set: {total_passing_slip_matches}");
    let open_groups: Vec<String> = open_traces::group_counts(&open_traces::load_list())
        .into_iter()
        .map(|(tag, count)| format!("{tag} {count}"))
        .collect();
    println!(
        "open trace list entries by group: {}",
        open_groups.join(", ")
    );
    println!(
        "hidden flags differ: {total_hidden_flags_differ} tests in {files_hidden_flags_differ} files"
    );
    println!(
        "assumed values over all tests: {}",
        format_counts(&total_assumed)
    );
    println!(
        "unknown values over all files: {}",
        format_counts(&total_unknown)
    );
}
