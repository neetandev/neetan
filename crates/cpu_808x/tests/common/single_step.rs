//! SingleStepTests runner with cycle trace validation.
//!
//! The runner loads the initial registers, RAM and queue into a reset CPU, clocks the CPU until
//! the first byte of the instruction after the test instruction leaves the queue, and compares
//! the final registers with the full FLAGS word, the final RAM, the ordered operand and I/O
//! transfers and the trace of every clock from the first byte of the test instruction on.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use cpu_808x::{CycleSnapshot, Intel808x, Intel808xModel, QueueReadState, Register};

use super::{
    moo::{
        MooCycle, MooFile, MooTest, REGISTER_COUNT, REGISTER_DI, REGISTER_FLAGS, REGISTER_IP,
        REGISTER_NAMES,
    },
    single_step_bus::{BusAccess, SingleStepBus},
};

/// Clock limit of one test.
const CLOCK_LIMIT: u32 = 1_000_000;

/// Clocks before the queue status reports the first byte of a test with a preloaded queue.
/// The core takes the first byte in the first clock. The queue status reports it in the next
/// clock.
const PRELOADED_LEADING_CLOCKS: usize = 1;

/// Number of failing tests per file with a detailed report.
const DETAIL_LIMIT: usize = 3;

/// Number of clocks shown before and after the first differing clock.
const TRACE_CONTEXT: usize = 3;

/// Number of RAM differences listed per test.
const RAM_DIFFERENCE_LIMIT: usize = 8;

/// File name suffix of the suite files.
const SUITE_FILE_SUFFIX: &str = ".MOO.gz";

/// Core register of each MOO register.
const MOO_REGISTERS: [Register; REGISTER_COUNT] = [
    Register::Ax,
    Register::Bx,
    Register::Cx,
    Register::Dx,
    Register::Cs,
    Register::Ss,
    Register::Ds,
    Register::Es,
    Register::Sp,
    Register::Bp,
    Register::Si,
    Register::Di,
    Register::Pc,
    Register::Flags,
];

/// MOO bus status of each S2:S0 value of the CPU.
const MOO_BUS_STATUS: [u8; 8] = [0, 1, 2, 5, 6, 3, 4, 7];

/// MOO bus status of a code fetch.
const MOO_CODE_STATUS: u8 = 6;

/// MOO number of the T3 state.
const MOO_T3: u8 = 3;

/// MOO number of the Tw state.
const MOO_TW: u8 = 5;

/// Bits of the first pin column with a defined meaning: ALE, INTR and NMI.
const DEFINED_PINS: u8 = 0b111;

/// Bits of the second pin column with a defined meaning: BHE.
const DEFINED_PINS_HIGH: u8 = 0b1;

/// Names of the MOO bus status values.
const BUS_STATUS_NAMES: [&str; 8] = ["INTA", "IOR", "IOW", "MEMR", "MEMW", "HALT", "CODE", "PASV"];

/// Names of the MOO T-state values.
const T_STATE_NAMES: [&str; 6] = ["Ti", "T1", "T2", "T3", "T4", "Tw"];

/// Names of the MOO segment status values.
const SEGMENT_NAMES: [&str; 5] = ["ES", "SS", "CS", "DS", "--"];

/// Letters of the MOO queue operation values.
const QUEUE_OPERATION_LETTERS: [char; 4] = ['-', 'F', 'E', 'S'];

/// Names of the 16 FLAGS bits.
const FLAG_NAMES: [&str; 16] = [
    "CF", "B1", "PF", "B3", "AF", "B5", "ZF", "SF", "TF", "IF", "DF", "OF", "B12", "B13", "B14",
    "B15",
];

/// Signals of one clock in MOO numbering.
#[derive(Debug, Clone, Copy)]
struct TraceCycle {
    /// ALE pin.
    ale: bool,
    /// INTR input.
    intr: bool,
    /// NMI input.
    nmi: bool,
    /// Multiplexed address and data bus.
    address: u32,
    /// Segment status S4:S3, 4 when not valid.
    segment: u8,
    /// Memory status: read in bit 2, advanced write in bit 1, write in bit 0.
    memory: u8,
    /// I/O status: read in bit 2, advanced write in bit 1, write in bit 0.
    io: u8,
    /// BHE pin level.
    bhe: bool,
    /// The clock completes a transfer.
    data_valid: bool,
    /// Data of the completed transfer, zero on every other clock.
    data: u16,
    /// Bus status in MOO numbering.
    bus_status: u8,
    /// T-state in MOO numbering.
    t_state: u8,
    /// Queue operation in MOO numbering.
    queue_operation: u8,
    /// Byte taken from the queue, the last byte taken on a flush clock, else zero.
    queue_byte: u8,
}

impl TraceCycle {
    /// Converts the pins of one clock. The harness drives INTR and NMI low.
    fn from_snapshot(snapshot: &CycleSnapshot) -> Self {
        let data_valid = snapshot.data_valid();
        Self {
            ale: snapshot.ale,
            intr: false,
            nmi: false,
            address: snapshot.address,
            segment: snapshot.segment,
            memory: snapshot.memory,
            io: snapshot.io,
            bhe: snapshot.bhe,
            data_valid,
            data: if data_valid { snapshot.data } else { 0 },
            bus_status: MOO_BUS_STATUS[usize::from(snapshot.status as u8 & 7)],
            t_state: snapshot.t_state as u8,
            queue_operation: snapshot.queue_status() as u8,
            queue_byte: snapshot.queue_byte,
        }
    }

    /// Converts one MOO record for display. The data field counts as valid.
    fn from_moo(cycle: &MooCycle) -> Self {
        Self {
            ale: cycle.ale(),
            intr: cycle.intr(),
            nmi: cycle.nmi(),
            address: cycle.address,
            segment: cycle.segment,
            memory: cycle.memory,
            io: cycle.io,
            bhe: cycle.bhe(),
            data_valid: true,
            data: cycle.data,
            bus_status: cycle.bus_status,
            t_state: cycle.t_state,
            queue_operation: cycle.queue_operation,
            queue_byte: cycle.queue_byte,
        }
    }
}

/// Signal category of a trace comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    /// T-state and clock count.
    Timing,
    /// Pins, status lines, address and data.
    Bus,
    /// Queue status and queue byte.
    Queue,
}

/// One compared signal of a clock: category, name, expected and recorded value.
type SignalCheck = (Category, &'static str, u32, u32);

/// Number of signals compared on every clock.
const SIGNAL_COUNT: usize = 14;

/// Returns every compared signal of one clock in comparison order.
///
/// Every column of the MOO record is compared on every clock except the address column. The
/// address column is compared on an ALE clock, where it holds the address. The data column
/// holds the transferred data on the T3 or Tw clock that completes a transfer and zero on every
/// other clock. The queue byte column holds the byte taken from the queue on a first or
/// subsequent byte clock, the last byte taken on a flush clock and zero on every other clock.
fn signal_checks(expected: &MooCycle, actual: &TraceCycle) -> [SignalCheck; SIGNAL_COUNT] {
    let address = if expected.ale() && actual.ale {
        actual.address
    } else {
        expected.address
    };
    let data_valid = !expects_data(expected) || actual.data_valid;
    [
        (
            Category::Timing,
            "T-state",
            u32::from(expected.t_state),
            u32::from(actual.t_state),
        ),
        (
            Category::Bus,
            "ALE",
            u32::from(expected.ale()),
            u32::from(actual.ale),
        ),
        (
            Category::Bus,
            "INTR",
            u32::from(expected.intr()),
            u32::from(actual.intr),
        ),
        (
            Category::Bus,
            "NMI",
            u32::from(expected.nmi()),
            u32::from(actual.nmi),
        ),
        (
            Category::Bus,
            "BHE",
            u32::from(expected.bhe()),
            u32::from(actual.bhe),
        ),
        (
            Category::Bus,
            "S2:S0",
            u32::from(expected.bus_status),
            u32::from(actual.bus_status),
        ),
        (
            Category::Bus,
            "S4:S3",
            u32::from(expected.segment),
            u32::from(actual.segment),
        ),
        (
            Category::Bus,
            "MRDC/AMWC/MWTC",
            u32::from(expected.memory),
            u32::from(actual.memory),
        ),
        (
            Category::Bus,
            "IORC/AIOWC/IOWC",
            u32::from(expected.io),
            u32::from(actual.io),
        ),
        (Category::Bus, "address", expected.address, address),
        (Category::Bus, "data valid", 1, u32::from(data_valid)),
        (
            Category::Bus,
            "data",
            u32::from(expected.data),
            u32::from(actual.data),
        ),
        (
            Category::Queue,
            "QS1:QS0",
            u32::from(expected.queue_operation),
            u32::from(actual.queue_operation),
        ),
        (
            Category::Queue,
            "queue byte",
            u32::from(expected.queue_byte),
            u32::from(actual.queue_byte),
        ),
    ]
}

/// Result of clocking one test instruction.
struct StepResult {
    /// The first byte of the next instruction left the queue within the clock limit.
    completed: bool,
    /// Clocks before the first byte of the test instruction left the queue.
    leading_clocks: usize,
    /// Signals of every clock from the first byte of the test instruction on.
    trace: Vec<TraceCycle>,
}

/// First difference of each signal category of the trace comparison.
#[derive(Default)]
struct TraceComparison {
    /// First difference of the T-state or the clock count.
    timing: Option<String>,
    /// First difference of the pins, status lines, address or data.
    bus: Option<String>,
    /// First difference of the queue status or the queue byte.
    queue: Option<String>,
}

/// Failure counts of one suite file, in total and per category.
#[derive(Default)]
struct FailureCounts {
    /// Failed tests.
    failed: usize,
    /// Tests with a differing register other than IP and FLAGS.
    registers: usize,
    /// Tests with a differing IP.
    ip: usize,
    /// Tests with a differing FLAGS word.
    flags: usize,
    /// Tests with a differing final RAM byte.
    memory: usize,
    /// Tests with a differing T-state or clock count.
    timing: usize,
    /// Tests with a differing bus signal or transfer.
    bus: usize,
    /// Tests with a differing queue status, queue byte or final queue.
    queue: usize,
    /// Tests without a first byte of the next instruction within the clock limit.
    timeout: usize,
}

/// Returns the directory of the suite of `model`.
fn suite_directory(model: Intel808xModel) -> PathBuf {
    let (suite, version) = match model {
        Intel808xModel::I8086 => ("8086", "v1_binary"),
        Intel808xModel::I8088 => ("8088", "v2_binary"),
    };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/SingleStepTests")
        .join(suite)
        .join(version)
}

/// Returns true when the CPU name of a MOO header belongs to `model`.
fn cpu_name_matches(model: Intel808xModel, cpu_name: &str) -> bool {
    match model {
        Intel808xModel::I8086 => cpu_name == "8086",
        Intel808xModel::I8088 => cpu_name == "8088" || cpu_name == "88  ",
    }
}

/// Returns the index field that the test at `position` of a suite file of `model` carries.
/// The 8086 suite sets the field to zero in every test.
fn expected_test_index(model: Intel808xModel, position: usize) -> usize {
    match model {
        Intel808xModel::I8086 => 0,
        Intel808xModel::I8088 => position,
    }
}

/// Returns true when the model has a 16-bit data bus.
fn word_bus(model: Intel808xModel) -> bool {
    match model {
        Intel808xModel::I8086 => true,
        Intel808xModel::I8088 => false,
    }
}

/// Asserts that the suite directory of `model` holds exactly the files listed in `stems`.
pub fn check_suite_listing(model: Intel808xModel, stems: &[&str]) {
    let directory = suite_directory(model);
    let mut on_disk: Vec<String> = fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("{}: {error}", directory.display()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter_map(|name| name.strip_suffix(SUITE_FILE_SUFFIX).map(str::to_owned))
        .collect();
    on_disk.sort();
    let missing: Vec<&str> = on_disk
        .iter()
        .map(String::as_str)
        .filter(|stem| !stems.contains(stem))
        .collect();
    let extra: Vec<&str> = stems
        .iter()
        .copied()
        .filter(|stem| !on_disk.iter().any(|name| name == stem))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "suite files without a test function: [{}]; test functions without a suite file: [{}]",
        missing.join(", "),
        extra.join(", ")
    );
}

/// Runs every test of the suite file `stem` on a CPU of `model` and panics with a report when
/// a test fails.
pub fn run_suite_file(model: Intel808xModel, stem: &str) {
    let file_name = format!("{stem}{SUITE_FILE_SUFFIX}");
    let path = suite_directory(model).join(&file_name);
    let file = MooFile::open(&path);
    assert!(
        cpu_name_matches(model, &file.cpu_name),
        "{file_name}: CPU {:?} does not match the model {model:?}",
        file.cpu_name
    );
    assert!(file.test_count > 0, "{file_name}: no tests");

    let mut cpu = Intel808x::new(model);
    let mut bus = SingleStepBus::new();
    let mut counts = FailureCounts::default();
    let mut details = Vec::new();
    let mut total = 0;
    for (position, test) in file.tests().enumerate() {
        let expected_index = expected_test_index(model, position);
        assert_eq!(
            test.index as usize, expected_index,
            "{file_name}: test {position} carries the index {}, expected {expected_index}",
            test.index
        );
        total += 1;
        if let Some(report) = run_test(&mut cpu, &mut bus, &test, &mut counts)
            && details.len() < DETAIL_LIMIT
        {
            let hash = test
                .hash_hex()
                .map(|hash| format!(" hash {hash}"))
                .unwrap_or_default();
            details.push(format!(
                "{file_name} test {position} \"{}\" bytes [{}]{hash}\n{report}",
                test.name,
                hex_bytes(&test.bytes),
            ));
        }
    }

    if counts.failed > 0 {
        let mut message = format!(
            "{file_name}: {} of {total} tests failed (registers {}, ip {}, flags {}, memory {}, \
             timing {}, bus {}, queue {}, timeout {})\n",
            counts.failed,
            counts.registers,
            counts.ip,
            counts.flags,
            counts.memory,
            counts.timing,
            counts.bus,
            counts.queue,
            counts.timeout
        );
        for detail in &details {
            message.push('\n');
            message.push_str(detail);
        }
        panic!("{message}");
    }
}

/// Runs one test and returns the failure report, or `None` when the test passes.
fn run_test(
    cpu: &mut Intel808x,
    bus: &mut SingleStepBus,
    test: &MooTest,
    counts: &mut FailureCounts,
) -> Option<String> {
    cpu.reset();
    bus.reset();
    for (index, register) in MOO_REGISTERS.iter().enumerate() {
        cpu.set_register(*register, test.initial_register(index));
    }
    for &(address, value) in &test.initial.ram {
        bus.set_memory(address, value);
    }
    let prefetched = test.bytes.len().min(test.initial.queue.len());
    bus.set_instruction_stream(&test.bytes, prefetched);
    cpu.set_prefetch_queue(&test.initial.queue);
    let seed_difference = seed_bhe_latch(cpu, test);

    let step = run_single_step(cpu, bus, test.bytes.len());
    let word_bus = word_bus(cpu.model());

    let mut comparison = compare_trace(&test.cycles, &step.trace);
    if test.cycles.is_empty() {
        comparison.timing = Some("the test has no cycle trace".to_owned());
    }
    let leading_difference = (!test.initial.queue.is_empty()
        && step.leading_clocks != PRELOADED_LEADING_CLOCKS)
        .then(|| {
            format!(
                "{} clocks before the first byte of a test with a preloaded queue, expected \
                 {PRELOADED_LEADING_CLOCKS}",
                step.leading_clocks
            )
        });
    let access_difference = compare_accesses(&test.cycles, bus.accesses(), word_bus);
    let final_queue = final_queue(cpu, &step.trace, word_bus);
    let queue_difference = (final_queue != test.final_state.queue).then(|| {
        format!(
            "final queue: expected [{}], got [{}]",
            hex_bytes(&test.final_state.queue),
            hex_bytes(&final_queue)
        )
    });

    let mut report = String::new();
    if !step.completed {
        let _ = writeln!(
            report,
            "  no first byte of the next instruction within {CLOCK_LIMIT} clocks"
        );
    }
    for message in [
        &leading_difference,
        &comparison.timing,
        &comparison.bus,
        &access_difference,
        &seed_difference,
        &comparison.queue,
        &queue_difference,
    ]
    .into_iter()
    .flatten()
    {
        let _ = writeln!(report, "  {message}");
    }

    let mut register_failed = false;
    let mut ip_failed = false;
    let mut flags_failed = false;
    for (index, register) in MOO_REGISTERS.iter().enumerate() {
        let expected = test.final_register(index);
        let actual = if index == REGISTER_IP {
            cpu.current_instruction_pointer()
        } else {
            cpu.register(*register)
        };
        if expected == actual {
            continue;
        }
        let name = REGISTER_NAMES[index];
        if index == REGISTER_FLAGS {
            flags_failed = true;
            let _ = writeln!(
                report,
                "  {name}: expected {expected:04X}, got {actual:04X} ({})",
                flag_difference(expected, actual)
            );
        } else {
            if index == REGISTER_IP {
                ip_failed = true;
            } else {
                register_failed = true;
            }
            let _ = writeln!(
                report,
                "  {name}: expected {expected:04X}, got {actual:04X}"
            );
        }
    }

    let mut memory_differences = 0;
    for &(address, expected) in &test.final_state.ram {
        let actual = bus.memory(address);
        if actual != expected {
            if memory_differences < RAM_DIFFERENCE_LIMIT {
                let _ = writeln!(
                    report,
                    "  ram[{address:05X}]: expected {expected:02X}, got {actual:02X}"
                );
            }
            memory_differences += 1;
        }
    }
    if memory_differences > RAM_DIFFERENCE_LIMIT {
        let _ = writeln!(
            report,
            "  ... {} more RAM differences",
            memory_differences - RAM_DIFFERENCE_LIMIT
        );
    }

    let bus_failed =
        comparison.bus.is_some() || access_difference.is_some() || seed_difference.is_some();
    let queue_failed = comparison.queue.is_some() || queue_difference.is_some();
    let trace_differs =
        comparison.timing.is_some() || comparison.bus.is_some() || comparison.queue.is_some();
    let timing_failed = comparison.timing.is_some() || leading_difference.is_some();
    let failed = !step.completed
        || timing_failed
        || register_failed
        || ip_failed
        || flags_failed
        || memory_differences > 0
        || trace_differs
        || bus_failed
        || queue_failed;
    if !failed {
        return None;
    }

    counts.failed += 1;
    counts.registers += usize::from(register_failed);
    counts.ip += usize::from(ip_failed);
    counts.flags += usize::from(flags_failed);
    counts.memory += usize::from(memory_differences > 0);
    counts.timing += usize::from(timing_failed);
    counts.bus += usize::from(bus_failed);
    counts.queue += usize::from(queue_failed);
    counts.timeout += usize::from(!step.completed);

    if trace_differs {
        report.push_str(&trace_window(&test.cycles, &step.trace));
    }
    Some(report)
}

/// Returns the queue contents in the view of the capture at the end of a test.
///
/// The capture adds a fetched byte to its queue on the clock after the T4 of the fetch. The
/// core takes the bytes into its queue in the T3. The view therefore holds the queued bytes
/// without the bytes of a fetch whose T3 ends the trace. Then the clock that ends the test is
/// the T4. A fetch transfers two bytes on a word bus at an even address, else one byte. The
/// suites exercise the rule with traces that end on a T3, with one-byte fetches on the byte bus
/// and with two-byte fetches at even addresses on the word bus.
fn final_queue(cpu: &Intel808x, trace: &[TraceCycle], word_bus: bool) -> Vec<u8> {
    let mut fetch = false;
    let mut fetch_bytes = 0;
    let mut ends_with_fetch_t3 = false;
    for cycle in trace {
        if cycle.ale {
            fetch = cycle.bus_status == MOO_CODE_STATUS;
            fetch_bytes = if word_bus && cycle.address & 1 == 0 {
                2
            } else {
                1
            };
        }
        ends_with_fetch_t3 = fetch && cycle.t_state == MOO_T3;
    }
    let queue = cpu.prefetch_queue();
    let length = if ends_with_fetch_t3 {
        queue.len().saturating_sub(fetch_bytes)
    } else {
        queue.len()
    };
    (0..length).map(|index| queue.entry(index).data).collect()
}

/// Seeds the BHE latch of an 8086 from bit 0 of the initial DI and returns a report when a
/// leading idle clock of the test expects another BHE level. The 8088 has no BHE pin and is
/// not seeded.
///
/// The capture shows on the clocks before the first ALE of a test the BHE level that the
/// setup code of the test generator left. The initial state of a test does not record that
/// level. In all 1,931,384 such clocks of the 8086 suite it equals bit 0 of the initial DI.
fn seed_bhe_latch(cpu: &mut Intel808x, test: &MooTest) -> Option<String> {
    if !word_bus(cpu.model()) {
        return None;
    }
    let level = test.initial_register(REGISTER_DI) & 1 != 0;
    cpu.set_bhe_pin(level);
    test.cycles
        .iter()
        .take_while(|cycle| !cycle.ale())
        .position(|cycle| cycle.bhe() != level)
        .map(|clock| {
            format!(
                "BHE seed rule: clock {clock} expects BHE {}, bit 0 of the initial DI is {}",
                u8::from(!level),
                u8::from(level)
            )
        })
}

/// Clocks the CPU from the first byte of the test instruction to the first byte of the next
/// instruction and records the trace in between.
///
/// Prefixes also report a first byte. The run therefore ends at the first byte that follows
/// all `instruction_bytes` bytes of the test instruction.
fn run_single_step(
    cpu: &mut Intel808x,
    bus: &mut SingleStepBus,
    instruction_bytes: usize,
) -> StepResult {
    let mut trace = Vec::new();
    let mut bytes_read = 0;
    let mut started = false;
    let mut leading_clocks = 0;
    for _ in 0..CLOCK_LIMIT {
        let snapshot = cpu.clock_with_cycles(bus);
        let status = cpu.queue_status();
        if status == QueueReadState::FirstByte && bytes_read >= instruction_bytes {
            return StepResult {
                completed: true,
                leading_clocks,
                trace,
            };
        }
        if status == QueueReadState::FirstByte {
            started = true;
        }
        if started {
            trace.push(TraceCycle::from_snapshot(&snapshot));
        } else {
            leading_clocks += 1;
        }
        if matches!(
            status,
            QueueReadState::FirstByte | QueueReadState::SubsequentByte
        ) {
            bytes_read += 1;
        }
    }
    StepResult {
        completed: false,
        leading_clocks,
        trace,
    }
}

/// Returns true when the MOO record holds the data of a completing read or write transfer.
fn expects_data(expected: &MooCycle) -> bool {
    (expected.t_state == MOO_T3 || expected.t_state == MOO_TW)
        && ((expected.memory | expected.io) & 6) != 0
}

/// Returns a description of the lowest pin column bit without a defined meaning that the MOO
/// record sets, or `None` when it sets none.
fn undefined_pin_bit(cycle: &MooCycle) -> Option<String> {
    [
        ("first", cycle.pins & !DEFINED_PINS),
        ("second", cycle.pins_high & !DEFINED_PINS_HIGH),
    ]
    .into_iter()
    .find(|&(_, undefined)| undefined != 0)
    .map(|(column, undefined)| {
        format!(
            "bit {} of the {column} pin column is set and has no defined meaning",
            undefined.trailing_zeros()
        )
    })
}

/// Returns a report on the first MOO record that sets a pin column bit without a defined
/// meaning.
fn undefined_pin(cycles: &[MooCycle]) -> Option<String> {
    cycles.iter().enumerate().find_map(|(index, cycle)| {
        undefined_pin_bit(cycle).map(|text| format!("clock {index} {text}"))
    })
}

/// Compares the recorded trace with the MOO trace and returns the first difference of each
/// signal category.
fn compare_trace(expected: &[MooCycle], actual: &[TraceCycle]) -> TraceComparison {
    let mut result = TraceComparison {
        bus: undefined_pin(expected),
        ..TraceComparison::default()
    };
    if expected.len() != actual.len() {
        result.timing = Some(format!(
            "clock count: expected {}, got {}",
            expected.len(),
            actual.len()
        ));
    }
    for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        for (category, name, want, got) in signal_checks(expected, actual) {
            let message = match category {
                Category::Timing => &mut result.timing,
                Category::Bus => &mut result.bus,
                Category::Queue => &mut result.queue,
            };
            if want != got && message.is_none() {
                *message = Some(format!(
                    "clock {index} {name}: expected {want:#x}, got {got:#x}"
                ));
            }
        }
    }
    result
}

/// Returns the name of the first compared signal of the clock that differs, in the order of
/// `signal_checks`.
fn first_signal_difference(expected: &MooCycle, actual: &TraceCycle) -> Option<&'static str> {
    signal_checks(expected, actual)
        .into_iter()
        .find_map(|(_, name, want, got)| (want != got).then_some(name))
}

/// Derives the ordered operand and I/O byte transfers from the MOO trace and compares them
/// with the transfers of the bus.
fn compare_accesses(cycles: &[MooCycle], actual: &[BusAccess], word_bus: bool) -> Option<String> {
    let mut expected = Vec::new();
    let mut address = 0u32;
    let mut status = 7u8;
    let mut high_enabled = false;
    for cycle in cycles {
        if cycle.ale() {
            address = cycle.address;
            status = cycle.bus_status;
            high_enabled = !cycle.bhe();
        }
        if cycle.t_state == MOO_T3 && (1..=4).contains(&status) {
            let port = status <= 2;
            let write = status == 2 || status == 4;
            let lanes = if word_bus && address & 1 == 0 && high_enabled {
                2
            } else {
                1
            };
            let shift = if word_bus && address & 1 != 0 { 8 } else { 0 };
            let mask = if port { 0xFFFF } else { 0xF_FFFF };
            for lane in 0..lanes {
                expected.push(BusAccess {
                    address: address.wrapping_add(lane) & mask,
                    value: (cycle.data >> (shift + lane * 8)) as u8,
                    write,
                    port,
                });
            }
        }
    }
    if actual.len() != expected.len() {
        return Some(format!(
            "operand and I/O transfer count: expected {}, got {} (expected {}, got {})",
            expected.len(),
            actual.len(),
            format_accesses(&expected),
            format_accesses(actual)
        ));
    }
    expected
        .iter()
        .zip(actual)
        .position(|(expected, actual)| expected != actual)
        .map(|index| {
            format!(
                "operand and I/O transfer {index}: expected {}, got {}",
                format_access(&expected[index]),
                format_access(&actual[index])
            )
        })
}

/// Formats one transfer.
fn format_access(access: &BusAccess) -> String {
    format!(
        "{} {} {:05X}={:02X}",
        if access.port { "I/O" } else { "RAM" },
        if access.write { "write" } else { "read" },
        access.address,
        access.value
    )
}

/// Formats a list of transfers.
fn format_accesses(accesses: &[BusAccess]) -> String {
    let parts: Vec<String> = accesses.iter().map(format_access).collect();
    format!("[{}]", parts.join(", "))
}

/// Formats the ALE, INTR and NMI pins of one clock.
fn pin_letters(cycle: &TraceCycle) -> String {
    [(cycle.ale, 'A'), (cycle.intr, 'I'), (cycle.nmi, 'N')]
        .iter()
        .map(|&(level, letter)| if level { letter } else { '-' })
        .collect()
}

/// Formats the status letters of a memory or I/O status field.
fn status_letters(status: u8) -> String {
    [(4, 'R'), (2, 'A'), (1, 'W')]
        .iter()
        .map(|&(bit, letter)| if status & bit != 0 { letter } else { '-' })
        .collect()
}

/// Formats the signals of one clock in the column order of the MOO record.
fn format_cycle(cycle: &TraceCycle) -> String {
    format!(
        "{} {:05X} {} {} {} {} {:04X} {:<4} {:<2} {} {:02X}",
        pin_letters(cycle),
        cycle.address,
        SEGMENT_NAMES
            .get(usize::from(cycle.segment))
            .unwrap_or(&"??"),
        status_letters(cycle.memory),
        status_letters(cycle.io),
        u8::from(cycle.bhe),
        cycle.data,
        BUS_STATUS_NAMES[usize::from(cycle.bus_status & 7)],
        T_STATE_NAMES
            .get(usize::from(cycle.t_state))
            .unwrap_or(&"??"),
        QUEUE_OPERATION_LETTERS[usize::from(cycle.queue_operation & 3)],
        cycle.queue_byte,
    )
}

/// Formats the expected and recorded clocks around the first differing clock, with the
/// first differing signal or undefined pin bit named and its clock marked by `>`.
fn trace_window(expected: &[MooCycle], actual: &[TraceCycle]) -> String {
    let common = expected.len().min(actual.len());
    let difference = expected.iter().enumerate().find_map(|(index, cycle)| {
        if let Some(text) = undefined_pin_bit(cycle) {
            return Some((index, text));
        }
        let signal = first_signal_difference(cycle, actual.get(index)?)?;
        Some((index, format!("signal {signal}")))
    });
    let (first, mut text) = match difference {
        Some((index, cause)) => (
            index,
            format!("  first difference: clock {index}, {cause}\n"),
        ),
        None => (
            common,
            format!(
                "  first difference: clock {common}, clock count (expected {}, recorded {})\n",
                expected.len(),
                actual.len()
            ),
        ),
    };
    text.push_str(
        "  columns: ALE/INTR/NMI address S4:S3 MEM IO BHE data S2:S0 T QS byte, address \
         compared on ALE clocks\n",
    );
    let start = first.saturating_sub(TRACE_CONTEXT);
    let end = (first + TRACE_CONTEXT + 1).min(expected.len().max(actual.len()));
    for index in start..end {
        let marker = if index == first { '>' } else { ' ' };
        let expected_line = expected.get(index).map_or_else(
            || "(none)".to_owned(),
            |cycle| format_cycle(&TraceCycle::from_moo(cycle)),
        );
        let actual_line = actual
            .get(index)
            .map_or_else(|| "(none)".to_owned(), format_cycle);
        let _ = writeln!(text, "  {marker}{index:4} expected {expected_line}");
        let _ = writeln!(text, "  {marker}{index:4} actual   {actual_line}");
    }
    text
}

/// Lists the FLAGS bits that differ.
fn flag_difference(expected: u16, actual: u16) -> String {
    let parts: Vec<String> = (0..16)
        .filter(|bit| (expected ^ actual) & (1 << bit) != 0)
        .map(|bit| {
            format!(
                "{} expected {} got {}",
                FLAG_NAMES[bit],
                (expected >> bit) & 1,
                (actual >> bit) & 1
            )
        })
        .collect();
    parts.join(", ")
}

/// Formats bytes as space separated hex.
fn hex_bytes(bytes: &[u8]) -> String {
    let parts: Vec<String> = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    parts.join(" ")
}
