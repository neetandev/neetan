//! SingleStepTests runner with cycle trace validation.
//!
//! The runner follows the cycle mode of the test runner of the reference core: it loads the
//! initial registers, RAM and queue into a reset CPU, clocks the CPU until the first byte of
//! the instruction after the test instruction leaves the queue, and compares the final
//! registers with the full FLAGS word, the final RAM, the ordered operand and I/O transfers
//! and the trace of every clock from the first byte of the test instruction on.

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
    t_state: u8,
    ale: bool,
    bhe: bool,
    address: u32,
    bus_status: u8,
    segment: u8,
    memory: u8,
    io: u8,
    data_valid: bool,
    data: u16,
    queue_operation: u8,
    queue_byte: u8,
}

impl TraceCycle {
    /// Converts the pins of one clock.
    fn from_snapshot(snapshot: &CycleSnapshot) -> Self {
        Self {
            t_state: snapshot.t_state as u8,
            ale: snapshot.ale,
            bhe: snapshot.bhe,
            address: snapshot.address,
            bus_status: MOO_BUS_STATUS[usize::from(snapshot.status as u8 & 7)],
            segment: snapshot.segment,
            memory: snapshot.memory,
            io: snapshot.io,
            data_valid: snapshot.data_valid(),
            data: snapshot.data,
            queue_operation: snapshot.queue_status() as u8,
            queue_byte: snapshot.queue_byte,
        }
    }

    /// Converts one MOO record for display. The data field always counts as valid.
    fn from_moo(cycle: &MooCycle) -> Self {
        Self {
            t_state: cycle.t_state,
            ale: cycle.ale(),
            bhe: cycle.bhe(),
            address: cycle.address,
            bus_status: cycle.bus_status,
            segment: cycle.segment,
            memory: cycle.memory,
            io: cycle.io,
            data_valid: true,
            data: cycle.data,
            queue_operation: cycle.queue_operation,
            queue_byte: cycle.queue_byte,
        }
    }
}

/// Result of clocking one test instruction.
struct StepResult {
    completed: bool,
    trace: Vec<TraceCycle>,
}

/// First difference of each signal category of the trace comparison.
#[derive(Default)]
struct TraceComparison {
    timing: Option<String>,
    bus: Option<String>,
    queue: Option<String>,
}

/// Failure counts of one suite file, in total and per category.
#[derive(Default)]
struct FailureCounts {
    failed: usize,
    registers: usize,
    ip: usize,
    flags: usize,
    memory: usize,
    timing: usize,
    bus: usize,
    queue: usize,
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

    let mut comparison = compare_trace(&test.cycles, &step.trace, word_bus);
    if test.cycles.is_empty() {
        comparison.timing = Some("the test has no cycle trace".to_owned());
    }
    let access_difference = compare_accesses(&test.cycles, bus.accesses(), word_bus);

    let mut report = String::new();
    if !step.completed {
        let _ = writeln!(
            report,
            "  no first byte of the next instruction within {CLOCK_LIMIT} clocks"
        );
    }
    for message in [
        &comparison.timing,
        &comparison.bus,
        &access_difference,
        &seed_difference,
        &comparison.queue,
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
        let mask = if index != REGISTER_FLAGS && test.final_state.masks.has(index) {
            test.final_state.masks.values[index]
        } else {
            0xFFFF
        };
        if (expected ^ actual) & mask == 0 {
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
    let trace_differs =
        comparison.timing.is_some() || comparison.bus.is_some() || comparison.queue.is_some();
    let failed = !step.completed
        || register_failed
        || ip_failed
        || flags_failed
        || memory_differences > 0
        || trace_differs
        || bus_failed;
    if !failed {
        return None;
    }

    counts.failed += 1;
    counts.registers += usize::from(register_failed);
    counts.ip += usize::from(ip_failed);
    counts.flags += usize::from(flags_failed);
    counts.memory += usize::from(memory_differences > 0);
    counts.timing += usize::from(comparison.timing.is_some());
    counts.bus += usize::from(bus_failed);
    counts.queue += usize::from(comparison.queue.is_some());
    counts.timeout += usize::from(!step.completed);

    if trace_differs {
        report.push_str(&trace_window(&test.cycles, &step.trace, word_bus));
    }
    Some(report)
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
    for _ in 0..CLOCK_LIMIT {
        let snapshot = cpu.clock_with_cycles(bus);
        let status = cpu.queue_status();
        if status == QueueReadState::FirstByte && bytes_read >= instruction_bytes {
            return StepResult {
                completed: true,
                trace,
            };
        }
        if status == QueueReadState::FirstByte {
            started = true;
        }
        if started {
            trace.push(TraceCycle::from_snapshot(&snapshot));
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
        trace,
    }
}

/// Returns true when the MOO record holds the data of a completing read or write transfer.
fn expects_data(expected: &MooCycle) -> bool {
    (expected.t_state == 3 || expected.t_state == 5) && ((expected.memory | expected.io) & 6) != 0
}

/// Returns true when the MOO record reports a byte taken from the queue.
fn expects_queue_byte(expected: &MooCycle) -> bool {
    expected.queue_operation == 1 || expected.queue_operation == 3
}

/// Compares the recorded trace with the MOO trace and returns the first difference of each
/// signal category.
fn compare_trace(expected: &[MooCycle], actual: &[TraceCycle], word_bus: bool) -> TraceComparison {
    let mut result = TraceComparison::default();
    if expected.len() != actual.len() {
        result.timing = Some(format!(
            "clock count: expected {}, got {}",
            expected.len(),
            actual.len()
        ));
    }
    for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        let check = |message: &mut Option<String>, field: &str, want: u32, got: u32| {
            if want != got && message.is_none() {
                *message = Some(format!(
                    "clock {index} {field}: expected {want:#x}, got {got:#x}"
                ));
            }
        };
        check(
            &mut result.timing,
            "T-state",
            u32::from(expected.t_state),
            u32::from(actual.t_state),
        );
        check(
            &mut result.bus,
            "ALE",
            u32::from(expected.ale()),
            u32::from(actual.ale),
        );
        if word_bus {
            check(
                &mut result.bus,
                "BHE",
                u32::from(expected.bhe()),
                u32::from(actual.bhe),
            );
        }
        check(
            &mut result.bus,
            "S2:S0",
            u32::from(expected.bus_status),
            u32::from(actual.bus_status),
        );
        check(
            &mut result.bus,
            "S4:S3",
            u32::from(expected.segment),
            u32::from(actual.segment),
        );
        check(
            &mut result.bus,
            "MRDC/AMWC/MWTC",
            u32::from(expected.memory),
            u32::from(actual.memory),
        );
        check(
            &mut result.bus,
            "IORC/AIOWC/IOWC",
            u32::from(expected.io),
            u32::from(actual.io),
        );
        if expected.ale() && actual.ale {
            check(&mut result.bus, "address", expected.address, actual.address);
        }
        if expects_data(expected) {
            check(
                &mut result.bus,
                "data valid",
                1,
                u32::from(actual.data_valid),
            );
            if actual.data_valid {
                check(
                    &mut result.bus,
                    "data",
                    u32::from(expected.data),
                    u32::from(actual.data),
                );
            }
        }
        check(
            &mut result.queue,
            "QS1:QS0",
            u32::from(expected.queue_operation),
            u32::from(actual.queue_operation),
        );
        if expects_queue_byte(expected) {
            check(
                &mut result.queue,
                "queue byte",
                u32::from(expected.queue_byte),
                u32::from(actual.queue_byte),
            );
        }
    }
    result
}

/// Returns the name of the first compared signal of the clock that differs, in the order of
/// `compare_trace`.
fn first_signal_difference(
    expected: &MooCycle,
    actual: &TraceCycle,
    word_bus: bool,
) -> Option<&'static str> {
    [
        ("T-state", expected.t_state != actual.t_state),
        ("ALE", expected.ale() != actual.ale),
        ("BHE", word_bus && expected.bhe() != actual.bhe),
        ("S2:S0", expected.bus_status != actual.bus_status),
        ("S4:S3", expected.segment != actual.segment),
        ("MRDC/AMWC/MWTC", expected.memory != actual.memory),
        ("IORC/AIOWC/IOWC", expected.io != actual.io),
        (
            "address",
            expected.ale() && actual.ale && expected.address != actual.address,
        ),
        ("data valid", expects_data(expected) && !actual.data_valid),
        (
            "data",
            expects_data(expected) && actual.data_valid && expected.data != actual.data,
        ),
        (
            "QS1:QS0",
            expected.queue_operation != actual.queue_operation,
        ),
        (
            "queue byte",
            expects_queue_byte(expected) && expected.queue_byte != actual.queue_byte,
        ),
    ]
    .into_iter()
    .find_map(|(name, differs)| differs.then_some(name))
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
        if cycle.t_state == 3 && (1..=4).contains(&status) {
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

/// Formats the status letters of a memory or I/O status field.
fn status_letters(status: u8) -> String {
    [(4, 'R'), (2, 'A'), (1, 'W')]
        .iter()
        .map(|&(bit, letter)| if status & bit != 0 { letter } else { '-' })
        .collect()
}

/// Columns of one clock that the trace comparison checks. The other columns are shown in
/// brackets.
#[derive(Debug, Clone, Copy)]
struct ComparedColumns {
    signals: bool,
    bhe: bool,
    address: bool,
    data: bool,
    queue_byte: bool,
}

impl ComparedColumns {
    /// Columns of a clock that exists on one side only. The comparison checks only the clock
    /// count, so no column of such a clock is compared.
    const NONE: Self = Self {
        signals: false,
        bhe: false,
        address: false,
        data: false,
        queue_byte: false,
    };

    /// Returns the compared columns of a clock that exists on both sides. ALE, the segment,
    /// memory, I/O and bus status, the T-state and the queue status are always compared.
    fn of(expected: &MooCycle, actual: &TraceCycle, word_bus: bool) -> Self {
        Self {
            signals: true,
            bhe: word_bus,
            address: expected.ale() && actual.ale,
            data: expects_data(expected),
            queue_byte: expects_queue_byte(expected),
        }
    }
}

/// Formats `text` as is when `compared`, else in brackets.
fn column(text: String, compared: bool) -> String {
    if compared { text } else { format!("[{text}]") }
}

/// Formats the signals of one clock in the column order of the MOO record. Uncompared values
/// are in brackets. A compared data field without valid data shows `----`.
fn format_cycle(cycle: &TraceCycle, compared: ComparedColumns) -> String {
    let data = if compared.data && !cycle.data_valid {
        "----".to_owned()
    } else {
        column(format!("{:04X}", cycle.data), compared.data)
    };
    let signals = compared.signals;
    format!(
        "{} {} {} {} {} {} {data} {} {} {} {}",
        column(if cycle.ale { "A" } else { "-" }.to_owned(), signals),
        column(format!("{:05X}", cycle.address), compared.address),
        column(
            SEGMENT_NAMES
                .get(usize::from(cycle.segment))
                .unwrap_or(&"??")
                .to_string(),
            signals
        ),
        column(status_letters(cycle.memory), signals),
        column(status_letters(cycle.io), signals),
        column(u8::from(cycle.bhe).to_string(), compared.bhe),
        column(
            format!("{:<4}", BUS_STATUS_NAMES[usize::from(cycle.bus_status & 7)]),
            signals
        ),
        column(
            format!(
                "{:<2}",
                T_STATE_NAMES
                    .get(usize::from(cycle.t_state))
                    .unwrap_or(&"??")
            ),
            signals
        ),
        column(
            QUEUE_OPERATION_LETTERS[usize::from(cycle.queue_operation & 3)].to_string(),
            signals
        ),
        column(format!("{:02X}", cycle.queue_byte), compared.queue_byte),
    )
}

/// Formats the expected and recorded clocks around the first differing clock, with the
/// first differing signal named and its clock marked by `>`.
fn trace_window(expected: &[MooCycle], actual: &[TraceCycle], word_bus: bool) -> String {
    let common = expected.len().min(actual.len());
    let difference = (0..common).find_map(|index| {
        first_signal_difference(&expected[index], &actual[index], word_bus)
            .map(|signal| (index, signal))
    });
    let (first, mut text) = match difference {
        Some((index, signal)) => (
            index,
            format!("  first difference: clock {index}, signal {signal}\n"),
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
        "  columns: ALE address S4:S3 MEM IO BHE data S2:S0 T QS byte, [..] not compared\n",
    );
    let start = first.saturating_sub(TRACE_CONTEXT);
    let end = (first + TRACE_CONTEXT + 1).min(expected.len().max(actual.len()));
    for index in start..end {
        let marker = if index == first { '>' } else { ' ' };
        let expected_cycle = expected.get(index);
        let actual_cycle = actual.get(index);
        let compared = match (expected_cycle, actual_cycle) {
            (Some(expected), Some(actual)) => ComparedColumns::of(expected, actual, word_bus),
            _ => ComparedColumns::NONE,
        };
        let expected_line = expected_cycle.map_or_else(
            || "(none)".to_owned(),
            |cycle| format_cycle(&TraceCycle::from_moo(cycle), compared),
        );
        let actual_line = actual_cycle.map_or_else(
            || "(none)".to_owned(),
            |cycle| format_cycle(cycle, compared),
        );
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
