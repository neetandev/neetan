//! SingleStepTests runner with cycle trace validation.
//!
//! The runner loads the initial registers, RAM and queue into a reset CPU and clocks the CPU
//! up to the clock that ends the trace of the test, which reports a first byte. It drives the
//! INTR, NMI and TEST inputs with the levels of the trace. It compares the final registers with the
//! full FLAGS word, the final RAM, the ordered operand and I/O transfers and the trace of every
//! clock from the first byte of the test instruction on. A suite is a directory of MOO files
//! below the SingleStepTests submodule.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use cpu_808x::{BusStatus, CycleSnapshot, Intel808x, Intel808xModel, QueueReadState, Register};

use super::{
    moo::{
        MooCycle, MooFile, MooMetadata, MooTest, MooVersion, REGISTER_COUNT, REGISTER_DI,
        REGISTER_FLAGS, REGISTER_IP, REGISTER_NAMES,
    },
    single_step_bus::{BusAccess, CodeSource, SingleStepBus},
};

/// Clock limit of one test.
const CLOCK_LIMIT: u32 = 1_000_000;

/// Clocks before the queue status reports the first byte of a test with a preloaded queue.
/// The core takes the first byte in the first clock. The queue status reports it in the next
/// clock.
const PRELOADED_LEADING_CLOCKS: usize = 1;

/// Clocks before the T1 of the first code fetch of a test without a `QUEU` chunk. The BIU
/// schedules the fetch in the first clock and starts it after one more clock.
const FETCH_LEADING_CLOCKS: usize = 2;

/// Clocks before the queue status reports the first byte of a test with an empty queue: the
/// two clocks before the first code fetch, its four T-states and the clock in which the loader
/// takes the byte.
const EMPTY_QUEUE_LEADING_CLOCKS: usize = 7;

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

/// META CPU type of the 8088.
const META_CPU_TYPE_8088: u8 = 0;

/// META CPU type of the 8086.
const META_CPU_TYPE_8086: u8 = 1;

/// META CPU mode of real mode tests.
const META_REAL_MODE: u8 = 0;

/// Bits of the 20-bit address column.
const FULL_ADDRESS_BITS: u32 = 0xF_FFFF;

/// Bits A19:A16 of the address column.
const HIGH_ADDRESS_BITS: u32 = 0xF_0000;

/// Low byte lane of the data column.
const LOW_LANE: u16 = 0x00FF;

/// High byte lane of the data column.
const HIGH_LANE: u16 = 0xFF00;

/// Read and advanced write command bits of the memory and I/O status fields.
const TRANSFER_COMMANDS: u8 = 6;

/// MOO number of the T2 state.
const MOO_T2: u8 = 2;

/// MOO number of the T3 state.
const MOO_T3: u8 = 3;

/// MOO number of the T4 state.
const MOO_T4: u8 = 4;

/// MOO number of the flush queue operation.
const MOO_QUEUE_FLUSH: u8 = 2;

/// MOO number of the Tw state.
const MOO_TW: u8 = 5;

/// Names of the S2:S0 bus status values.
const BUS_STATUS_NAMES: [&str; 8] = ["INTA", "IOR", "IOW", "HALT", "CODE", "MEMR", "MEMW", "PASV"];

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

/// Signals of one clock in MOO numbering. The pin fields hold the pin levels, true is the high
/// level.
#[derive(Debug, Clone, Copy)]
struct TraceCycle {
    /// ALE pin.
    ale: bool,
    /// READY input, `None` when the MOO record lacks it.
    ready: Option<bool>,
    /// LOCK pin, `None` when the MOO record lacks it.
    lock: Option<bool>,
    /// INTR input.
    intr: bool,
    /// NMI input.
    nmi: bool,
    /// BUSY input, `None` when the MOO record lacks it.
    busy: Option<bool>,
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
    /// Bus status S2:S0.
    bus_status: u8,
    /// T-state in MOO numbering.
    t_state: u8,
    /// Queue operation in MOO numbering.
    queue_operation: u8,
    /// Byte taken from the queue, the last byte taken on a flush clock, else zero.
    queue_byte: u8,
}

impl TraceCycle {
    /// Converts the pins of one clock in which the harness drives INTR, NMI and TEST with
    /// `pins`. The data counts as valid on the clock that completes a transfer with a
    /// memory or I/O command or an interrupt acknowledge cycle, `acknowledge` marks the
    /// latter.
    fn from_snapshot(snapshot: &CycleSnapshot, pins: InputPins, acknowledge: bool) -> Self {
        let data_valid = snapshot.data_valid()
            && (acknowledge || (snapshot.memory | snapshot.io) & TRANSFER_COMMANDS != 0);
        Self {
            ale: snapshot.ale,
            ready: Some(snapshot.ready),
            lock: Some(!snapshot.lock),
            intr: pins.intr,
            nmi: pins.nmi,
            busy: Some(pins.test),
            address: snapshot.address,
            segment: snapshot.segment,
            memory: snapshot.memory,
            io: snapshot.io,
            bhe: snapshot.bhe,
            data_valid,
            data: if data_valid { snapshot.data } else { 0 },
            bus_status: snapshot.status as u8,
            t_state: snapshot.t_state as u8,
            queue_operation: snapshot.queue_status() as u8,
            queue_byte: snapshot.queue_byte,
        }
    }

    /// Converts one MOO record for display. The data field counts as valid.
    fn from_moo(cycle: &MooCycle) -> Self {
        Self {
            ale: cycle.ale,
            ready: cycle.ready,
            lock: cycle.lock,
            intr: cycle.intr,
            nmi: cycle.nmi,
            busy: cycle.busy,
            address: cycle.address,
            segment: cycle.segment,
            memory: cycle.memory,
            io: cycle.io,
            bhe: cycle.bhe,
            data_valid: true,
            data: cycle.data,
            bus_status: cycle.bus_status,
            t_state: cycle.t_state,
            queue_operation: cycle.queue_operation,
            queue_byte: cycle.queue_byte,
        }
    }
}

/// Levels of the INTR, NMI and TEST inputs in one clock.
#[derive(Debug, Clone, Copy, Default)]
struct InputPins {
    /// INTR input.
    intr: bool,
    /// NMI input.
    nmi: bool,
    /// TEST input, recorded in the BUSY column.
    test: bool,
}

/// Returns the INTR, NMI and TEST levels of record `record` of `cycles`. Before the first record
/// all inputs are low. Past the last record they keep the levels of the last record. A record
/// without a BUSY column drives TEST low.
fn input_pins(cycles: &[MooCycle], record: Option<usize>) -> InputPins {
    let Some(record) = record else {
        return InputPins::default();
    };
    cycles
        .get(record)
        .or(cycles.last())
        .map_or_else(InputPins::default, |cycle| InputPins {
            intr: cycle.intr,
            nmi: cycle.nmi,
            test: cycle.busy.unwrap_or(false),
        })
}

/// Returns the clocks before the first record of the trace of `test`. The trace starts at the
/// T1 of the first bus cycle in a test without a `QUEU` chunk, else at the first byte of the
/// test instruction.
fn expected_leading_clocks(test: &MooTest) -> usize {
    match test.initial.queue.as_deref() {
        None => FETCH_LEADING_CLOCKS,
        Some([]) => EMPTY_QUEUE_LEADING_CLOCKS,
        Some(_) => PRELOADED_LEADING_CLOCKS,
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
const SIGNAL_COUNT: usize = 17;

/// Returns the expected and the recorded level of a pin that a MOO record may lack. A pin
/// without an expected level compares equal.
fn optional_pin(expected: Option<bool>, actual: Option<bool>) -> (u32, u32) {
    let actual = u32::from(actual.unwrap_or(false));
    (expected.map_or(actual, u32::from), actual)
}

/// Returns every compared signal of one clock in comparison order.
///
/// The address column is compared on an ALE clock, where it holds the address, in the bits
/// that `compared_address_bits` selects. On the T3 or Tw clock that completes a transfer the
/// data column is compared in the byte lanes of `lanes`, on an interrupt acknowledge cycle in
/// the low lane that carries the vector byte. The data valid check requires that
/// the CPU completes a transfer on exactly these clocks. The queue byte column holds the byte
/// taken from the queue on a first or subsequent byte clock and zero on a clock without a
/// queue operation. READY, LOCK and BUSY are compared when the record holds them. The capture
/// format `version` selects the clocks of the segment column, of the data column outside a
/// transfer and of the queue byte column on a flush, see `compares_segment`,
/// `compares_idle_data` and `compares_flush_queue_byte`. INTR, NMI and BUSY hold the levels
/// that the harness drives. Every other column is compared on every clock.
fn signal_checks(
    expected: &MooCycle,
    actual: &TraceCycle,
    lanes: TransferLanes,
    version: MooVersion,
) -> [SignalCheck; SIGNAL_COUNT] {
    let address = if expected.ale && actual.ale {
        let compared = compared_address_bits(version, expected);
        (actual.address & compared) | (expected.address & !compared)
    } else {
        expected.address
    };
    let segment = if compares_segment(version, expected) {
        actual.segment
    } else {
        expected.segment
    };
    let transfer = expects_data(expected, lanes);
    let (expected_data, data) = if transfer {
        (expected.data & lanes.mask, actual.data & lanes.mask)
    } else if compares_idle_data(version) {
        (expected.data, actual.data)
    } else {
        (expected.data, expected.data)
    };
    let queue_byte =
        if expected.queue_operation != MOO_QUEUE_FLUSH || compares_flush_queue_byte(version) {
            actual.queue_byte
        } else {
            expected.queue_byte
        };
    let (ready_expected, ready_actual) = optional_pin(expected.ready, actual.ready);
    let (lock_expected, lock_actual) = optional_pin(expected.lock, actual.lock);
    let (busy_expected, busy_actual) = optional_pin(expected.busy, actual.busy);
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
            u32::from(expected.ale),
            u32::from(actual.ale),
        ),
        (Category::Bus, "READY", ready_expected, ready_actual),
        (Category::Bus, "LOCK", lock_expected, lock_actual),
        (
            Category::Bus,
            "INTR",
            u32::from(expected.intr),
            u32::from(actual.intr),
        ),
        (
            Category::Bus,
            "NMI",
            u32::from(expected.nmi),
            u32::from(actual.nmi),
        ),
        (Category::Bus, "BUSY", busy_expected, busy_actual),
        (
            Category::Bus,
            "BHE",
            u32::from(expected.bhe),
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
            u32::from(segment),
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
        (
            Category::Bus,
            "data valid",
            u32::from(transfer),
            u32::from(actual.data_valid),
        ),
        (
            Category::Bus,
            "data",
            u32::from(expected_data),
            u32::from(data),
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
            u32::from(queue_byte),
        ),
    ]
}

/// Result of clocking one test instruction.
struct StepResult {
    /// How the run ended.
    end: StepEnd,
    /// Clocks before the first byte of the test instruction left the queue.
    leading_clocks: usize,
    /// Signals of every clock from the first byte of the test instruction on.
    trace: Vec<TraceCycle>,
}

/// End of the run of one test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepEnd {
    /// The clock at the index of the clock count of the MOO trace reported a first byte.
    FirstByte,
    /// The clock at the index of the clock count of the MOO trace reported this queue status.
    OtherQueueStatus(QueueReadState),
    /// The trace did not reach the clock count of the MOO trace within the clock limit.
    ClockLimit,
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
    /// Tests whose register differences lie only in register bits that the register masks
    /// of the test mark undefined.
    undefined: usize,
    /// Tests with a differing final RAM byte.
    memory: usize,
    /// Tests with a differing T-state or clock count.
    timing: usize,
    /// Tests with a differing bus signal or transfer.
    bus: usize,
    /// Tests with a differing queue status, queue byte or final queue.
    queue: usize,
    /// Tests whose trace does not reach the clock count of the MOO trace within the clock limit.
    timeout: usize,
}

/// Returns the path of the suite `suite`, a directory relative to the SingleStepTests
/// submodule.
fn suite_directory(suite: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/SingleStepTests")
        .join(suite)
}

/// Returns true when the CPU name of a MOO header belongs to `model`.
fn cpu_name_matches(model: Intel808xModel, cpu_name: &str) -> bool {
    match model {
        Intel808xModel::I8086 => cpu_name == "8086",
        Intel808xModel::I8088 => cpu_name == "8088" || cpu_name == "88  ",
    }
}

/// Returns the META CPU type of `model`.
fn meta_cpu_type(model: Intel808xModel) -> u8 {
    match model {
        Intel808xModel::I8086 => META_CPU_TYPE_8086,
        Intel808xModel::I8088 => META_CPU_TYPE_8088,
    }
}

/// Returns the opcode and the opcode group extension that the stem of a suite file names,
/// for example opcode 0x80 and extension 1 for `80.1`.
fn stem_opcode(stem: &str) -> (u32, Option<u8>) {
    let (opcode, extension) = match stem.split_once('.') {
        Some((opcode, extension)) => (opcode, Some(extension)),
        None => (stem, None),
    };
    let opcode = u32::from_str_radix(opcode, 16)
        .unwrap_or_else(|error| panic!("suite file stem {stem:?}: {error}"));
    let extension = extension.map(|extension| {
        extension
            .parse()
            .unwrap_or_else(|error| panic!("suite file stem {stem:?}: {error}"))
    });
    (opcode, extension)
}

/// Asserts that the metadata of a suite file names the CPU `model`, real mode and the opcode
/// of the file stem `stem`.
fn check_metadata(model: Intel808xModel, file_name: &str, stem: &str, metadata: &MooMetadata) {
    assert_eq!(
        metadata.cpu_type,
        meta_cpu_type(model),
        "{file_name}: META CPU type does not match the model {model:?}"
    );
    assert_eq!(
        metadata.cpu_mode, META_REAL_MODE,
        "{file_name}: META CPU mode is not real mode"
    );
    assert_eq!(
        (metadata.opcode, metadata.extension),
        stem_opcode(stem),
        "{file_name}: META opcode and extension do not match the file name"
    );
}

/// Returns true when the model has a 16-bit data bus.
fn word_bus(model: Intel808xModel) -> bool {
    match model {
        Intel808xModel::I8086 => true,
        Intel808xModel::I8088 => false,
    }
}

/// Asserts that the directory of the suite `suite` holds exactly the files listed in `stems`.
pub fn check_suite_listing(suite: &str, stems: &[&str]) {
    let directory = suite_directory(suite);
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

/// Runs every test of the suite file `stem` of the suite `suite` on a CPU of `model` and
/// panics with a report when a test fails.
pub fn run_suite_file(model: Intel808xModel, suite: &str, stem: &str) {
    let file_name = format!("{stem}{SUITE_FILE_SUFFIX}");
    let path = suite_directory(suite).join(&file_name);
    let file = MooFile::open(&path);
    assert!(
        cpu_name_matches(model, &file.cpu_name),
        "{file_name}: CPU {:?} does not match the model {model:?}",
        file.cpu_name
    );
    assert!(file.test_count > 0, "{file_name}: no tests");
    if let Some(metadata) = &file.metadata {
        check_metadata(model, &file_name, stem, metadata);
    }

    let mut cpu = Intel808x::new(model);
    let mut bus = SingleStepBus::new();
    let mut counts = FailureCounts::default();
    let mut details = Vec::new();
    let mut total = 0;
    for (position, test) in file.tests().enumerate() {
        assert_eq!(
            test.index as usize, position,
            "{file_name}: test {position} carries the index {}",
            test.index
        );
        total += 1;
        if let Some(report) = run_test(&mut cpu, &mut bus, &test, file.version, &mut counts)
            && details.len() < DETAIL_LIMIT
        {
            details.push(format!(
                "{file_name} test {position} \"{}\" bytes [{}]\n{}{report}",
                test.name,
                hex_bytes(&test.bytes),
                test_context(&test),
            ));
        }
    }

    if counts.failed > 0 {
        let description = file
            .metadata
            .as_ref()
            .map(|metadata| format!(" ({})", metadata.describe()))
            .unwrap_or_default();
        let mut message = format!(
            "{file_name}{description}: {} of {total} tests failed (registers {}, ip {}, flags \
             {}, only undefined register bits {}, memory {}, timing {}, bus {}, queue {}, \
             timeout {})\n",
            counts.failed,
            counts.registers,
            counts.ip,
            counts.flags,
            counts.undefined,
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

/// Returns the generator data, the interrupt and the effective address of a test as report
/// lines, one per item the test holds.
fn test_context(test: &MooTest) -> String {
    let mut text = String::new();
    if let Some(hash) = test.hash_hex() {
        let _ = writeln!(text, "  hash {hash}");
    }
    if let Some(generator) = test.generator {
        let _ = writeln!(
            text,
            "  generator seed {:#018X}, {} attempts",
            generator.seed, generator.attempts
        );
    }
    if let Some(exception) = test.exception {
        let _ = writeln!(
            text,
            "  interrupt {}, FLAGS pushed at {:05X}",
            exception.number, exception.flags_address
        );
    }
    if let Some(address) = test.initial.effective_address {
        let _ = writeln!(text, "  effective address {}", address.describe());
    }
    text
}

/// Runs one test of a file of `version` and returns the failure report, or `None` when the
/// test passes.
fn run_test(
    cpu: &mut Intel808x,
    bus: &mut SingleStepBus,
    test: &MooTest,
    version: MooVersion,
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
    let initial_queue = test.initial.queue.as_deref().unwrap_or_default();
    let prefetched = test.bytes.len().min(initial_queue.len());
    bus.set_code(code_source(version), &test.bytes, prefetched);
    cpu.set_prefetch_queue(initial_queue);
    let seed_difference = seed_bhe_latch(cpu, test);

    let leading_clocks = expected_leading_clocks(test);
    let step = run_single_step(cpu, bus, test, leading_clocks);
    let word_bus = word_bus(cpu.model());

    let mut comparison = compare_trace(&test.cycles, &step.trace, word_bus, version);
    if test.cycles.is_empty() {
        comparison.timing = Some("the test has no cycle trace".to_owned());
    }
    let leading_difference = (step.leading_clocks != leading_clocks).then(|| {
        format!(
            "{} clocks before the first record of the trace, expected {leading_clocks}",
            step.leading_clocks
        )
    });
    let access_difference = compare_accesses(&test.cycles, bus.accesses(), word_bus);
    let queue_difference = test.final_state.queue.as_ref().and_then(|expected| {
        let final_queue = final_queue(cpu, &step.trace, word_bus);
        (final_queue != *expected).then(|| {
            format!(
                "final queue: expected [{}], got [{}]",
                hex_bytes(expected),
                hex_bytes(&final_queue)
            )
        })
    });

    let end_difference = match step.end {
        StepEnd::FirstByte => None,
        StepEnd::OtherQueueStatus(status) => Some(format!(
            "clock {}: expected the first byte that ends the test, got the queue status \
             {status:?}",
            test.cycles.len()
        )),
        StepEnd::ClockLimit => Some(format!(
            "the trace does not reach clock {} within {CLOCK_LIMIT} clocks",
            test.cycles.len()
        )),
    };
    let timed_out = step.end == StepEnd::ClockLimit;

    let mut report = String::new();
    for message in [
        &end_difference,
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
    let mut defined_bits_differ = false;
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
        let defined_bits = test.defined_register_bits(index);
        defined_bits_differ |= (expected ^ actual) & defined_bits != 0;
        let undefined_note = if defined_bits == u16::MAX {
            String::new()
        } else {
            format!(", defined bits {defined_bits:04X}")
        };
        let name = REGISTER_NAMES[index];
        if index == REGISTER_FLAGS {
            flags_failed = true;
            let _ = writeln!(
                report,
                "  {name}: expected {expected:04X}, got {actual:04X} ({}){undefined_note}",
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
                "  {name}: expected {expected:04X}, got {actual:04X}{undefined_note}"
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
    let timing_failed =
        comparison.timing.is_some() || leading_difference.is_some() || end_difference.is_some();
    let failed = timing_failed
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
    counts.undefined +=
        usize::from((register_failed || ip_failed || flags_failed) && !defined_bits_differ);
    counts.memory += usize::from(memory_differences > 0);
    counts.timing += usize::from(timing_failed);
    counts.bus += usize::from(bus_failed);
    counts.queue += usize::from(queue_failed);
    counts.timeout += usize::from(timed_out);

    if trace_differs {
        report.push_str(&trace_window(&test.cycles, &step.trace, word_bus, version));
    }
    Some(report)
}

/// Returns the queue contents in the view of the capture at the end of a test.
///
/// The capture adds a fetched byte to its queue on the clock after the T4 of the fetch. The
/// core takes the bytes into its queue in the T3. The view therefore holds the queued bytes
/// without the bytes of a fetch whose T3 ends the trace. Then the clock that ends the test is
/// the T4. A fetch transfers two bytes on a word bus at an even address, else one byte. The
/// 8088 suite exercises the rule with traces that end on a T3. The 8086 v2 suites record no
/// final queue.
fn final_queue(cpu: &Intel808x, trace: &[TraceCycle], word_bus: bool) -> Vec<u8> {
    let mut fetch = false;
    let mut fetch_bytes = 0;
    let mut ends_with_fetch_t3 = false;
    for cycle in trace {
        if cycle.ale {
            fetch = cycle.bus_status == BusStatus::InstructionFetch as u8;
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
/// level. In all 4,145,670 such clocks of the 8086 v2 core suite it equals bit 0 of the
/// initial DI.
fn seed_bhe_latch(cpu: &mut Intel808x, test: &MooTest) -> Option<String> {
    if !word_bus(cpu.model()) {
        return None;
    }
    let level = test.initial_register(REGISTER_DI) & 1 != 0;
    cpu.set_bhe_pin(level);
    test.cycles
        .iter()
        .take_while(|cycle| !cycle.ale)
        .position(|cycle| cycle.bhe != level)
        .map(|clock| {
            format!(
                "BHE seed rule: clock {clock} expects BHE {}, bit 0 of the initial DI is {}",
                u8::from(!level),
                u8::from(level)
            )
        })
}

/// Clocks the CPU of `test` from the first byte of the test instruction to the clock that
/// ends the test and records the trace in between. A test without a `QUEU` chunk starts after
/// a jump to CS:IP. Its trace starts at the T1 of the first bus cycle and holds the fetches
/// before the first byte of the test instruction.
///
/// The capture stops before it records the clock in which the queue status reports the first
/// byte of the instruction that ends the test. The generator of the test chooses that
/// instruction. The run therefore ends at the clock whose trace index equals the clock count
/// of the MOO trace, and that clock must report a first byte.
///
/// The record of clock `n` of the trace belongs to run clock `n + expected_leading`. The
/// capture records the INTR and NMI levels after the falling clock edge, and the CPU samples
/// them at the rising edge that starts the next clock. The core samples the INTR input at the
/// end of a clock and acts on it from the next clock on. The bus carries the INTR level of a
/// record in the clock of the record. An NMI level takes effect in the core from the clock
/// after `set_nmi_line`, and the runner sets the NMI level of a record after the clock of the
/// record. The BUSY column records the level of the TEST input under the same capture rule.
/// The WAIT microcode reads the TEST input in the clock in which it runs. The runner therefore
/// drives the TEST level of a record in the clock after the record.
fn run_single_step(
    cpu: &mut Intel808x,
    bus: &mut SingleStepBus,
    test: &MooTest,
    expected_leading: usize,
) -> StepResult {
    let from_first_fetch = test.initial.queue.is_none();
    let mut trace = Vec::new();
    let mut started = false;
    let mut leading_clocks = 0;
    let mut previous_pins = InputPins::default();
    let mut acknowledge = false;
    for clock in 0..CLOCK_LIMIT as usize {
        let pins = input_pins(&test.cycles, clock.checked_sub(expected_leading));
        cpu.set_nmi_line(previous_pins.nmi);
        cpu.set_test_pin(previous_pins.test);
        bus.set_interrupt_request(pins.intr);
        let snapshot = cpu.clock_with_cycles(bus);
        previous_pins = pins;
        if snapshot.ale {
            acknowledge = snapshot.status == BusStatus::InterruptAcknowledge;
        }
        let status = cpu.queue_status();
        if status == QueueReadState::FirstByte || (from_first_fetch && snapshot.ale) {
            started = true;
        }
        if !started {
            leading_clocks += 1;
            continue;
        }
        if trace.len() == test.cycles.len() {
            let end = if status == QueueReadState::FirstByte {
                StepEnd::FirstByte
            } else {
                StepEnd::OtherQueueStatus(status)
            };
            return StepResult {
                end,
                leading_clocks,
                trace,
            };
        }
        trace.push(TraceCycle::from_snapshot(&snapshot, pins, acknowledge));
    }
    StepResult {
        end: StepEnd::ClockLimit,
        leading_clocks,
        trace,
    }
}

/// Returns the source of the code fetches of a test of a file of `version`.
///
/// The `RAM ` chunk of a MOO 1.2 test holds every byte that the code fetches of the trace
/// read, also on a fetch after a queue flush that reads the instruction again. In all files of
/// the 8086 v2 suites each fetched byte equals the memory byte at its address. A MOO 1.0 test
/// lacks most of the fetched NOP bytes in its `RAM ` chunk.
fn code_source(version: MooVersion) -> CodeSource {
    match version {
        MooVersion::Version1_0 => CodeSource::InstructionStream,
        MooVersion::Version1_2 => CodeSource::Memory,
    }
}

/// Returns true when the segment column of the MOO record of a file of `version` is compared.
///
/// MOO 1.0 records S4:S3 on the T2, T3, T4 and Tw clocks and 4 on every other clock. The
/// column is compared on every clock. MOO 1.2 records the level of the AD17:AD16 pins on every
/// clock. The pins carry S4:S3 on the T2, T3, T4 and Tw clocks, where the column is compared.
fn compares_segment(version: MooVersion, expected: &MooCycle) -> bool {
    match version {
        MooVersion::Version1_0 => true,
        MooVersion::Version1_2 => matches!(expected.t_state, MOO_T2 | MOO_T3 | MOO_T4 | MOO_TW),
    }
}

/// Returns the bits of the address column of the ALE clock `expected` of a file of `version`
/// that are compared.
///
/// MOO 1.2 records on the T1 of an interrupt acknowledge cycle the AD15:AD0 level that the
/// capture board holds, because the CPU drives no address on that clock. Only A19:A16 are
/// compared there. Every other ALE clock compares the whole address.
fn compared_address_bits(version: MooVersion, expected: &MooCycle) -> u32 {
    match version {
        MooVersion::Version1_0 => FULL_ADDRESS_BITS,
        MooVersion::Version1_2 if expected.bus_status == BusStatus::InterruptAcknowledge as u8 => {
            HIGH_ADDRESS_BITS
        }
        MooVersion::Version1_2 => FULL_ADDRESS_BITS,
    }
}

/// Returns true when the data column of a file of `version` is compared on a clock without a
/// completed transfer.
///
/// MOO 1.0 records zero on these clocks. MOO 1.2 records the level of the AD15:AD0 pins in
/// the byte lanes of the last transfer, which the core does not model.
fn compares_idle_data(version: MooVersion) -> bool {
    match version {
        MooVersion::Version1_0 => true,
        MooVersion::Version1_2 => false,
    }
}

/// Returns true when the queue byte column of a file of `version` is compared on a flush
/// clock.
///
/// MOO 1.0 records the last byte taken from the queue on a flush clock, the same byte the core
/// reports. MOO 1.2 records zero on a flush clock.
fn compares_flush_queue_byte(version: MooVersion) -> bool {
    match version {
        MooVersion::Version1_0 => true,
        MooVersion::Version1_2 => false,
    }
}

/// Returns true when the MOO record holds the data of a completing read, write or interrupt
/// acknowledge transfer. `lanes` describes the bus cycle of the record.
fn expects_data(expected: &MooCycle, lanes: TransferLanes) -> bool {
    (expected.t_state == MOO_T3 || expected.t_state == MOO_TW)
        && (lanes.acknowledge || ((expected.memory | expected.io) & TRANSFER_COMMANDS) != 0)
}

/// Data bus lanes of the bus cycle of one clock.
#[derive(Debug, Clone, Copy)]
struct TransferLanes {
    /// Mask of the compared bits of the data column.
    mask: u16,
    /// The bus cycle is an interrupt acknowledge cycle.
    acknowledge: bool,
}

/// Returns the data bus lanes of the bus cycle of each clock of a MOO trace. The bus status,
/// the address and the BHE level of the last ALE clock select the lanes. An interrupt
/// acknowledge cycle carries the vector byte in the low lane. Otherwise a word bus enables the
/// low lane at an even address and the high lane while BHE is low, and a byte bus compares the
/// whole data column, its high byte is zero.
///
/// The completing clock of every interrupt acknowledge cycle of the 8086 v2 suites, 105,380
/// clocks, records the vector 20h in the low lane.
fn data_lanes(cycles: &[MooCycle], word_bus: bool) -> Vec<TransferLanes> {
    let mut lanes = TransferLanes {
        mask: 0xFFFF,
        acknowledge: false,
    };
    cycles
        .iter()
        .map(|cycle| {
            if cycle.ale {
                let acknowledge = cycle.bus_status == BusStatus::InterruptAcknowledge as u8;
                let mask = if acknowledge {
                    LOW_LANE
                } else if !word_bus {
                    0xFFFF
                } else {
                    let low = if cycle.address & 1 == 0 { LOW_LANE } else { 0 };
                    let high = if cycle.bhe { 0 } else { HIGH_LANE };
                    low | high
                };
                lanes = TransferLanes { mask, acknowledge };
            }
            lanes
        })
        .collect()
}

/// Compares the recorded trace with the MOO trace and returns the first difference of each
/// signal category.
fn compare_trace(
    expected: &[MooCycle],
    actual: &[TraceCycle],
    word_bus: bool,
    version: MooVersion,
) -> TraceComparison {
    let mut result = TraceComparison::default();
    if expected.len() != actual.len() {
        result.timing = Some(format!(
            "clock count: expected {}, got {}",
            expected.len(),
            actual.len()
        ));
    }
    let lanes = data_lanes(expected, word_bus);
    for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        for (category, name, want, got) in signal_checks(expected, actual, lanes[index], version) {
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
fn first_signal_difference(
    expected: &MooCycle,
    actual: &TraceCycle,
    lanes: TransferLanes,
    version: MooVersion,
) -> Option<&'static str> {
    signal_checks(expected, actual, lanes, version)
        .into_iter()
        .find_map(|(_, name, want, got)| (want != got).then_some(name))
}

/// Derives the ordered operand and I/O byte transfers from the MOO trace and compares them
/// with the transfers of the bus.
fn compare_accesses(cycles: &[MooCycle], actual: &[BusAccess], word_bus: bool) -> Option<String> {
    let mut expected = Vec::new();
    let mut address = 0u32;
    let mut status = BusStatus::Passive as u8;
    let mut high_enabled = false;
    for cycle in cycles {
        if cycle.ale {
            address = cycle.address;
            status = cycle.bus_status;
            high_enabled = !cycle.bhe;
        }
        let port = status == BusStatus::IoRead as u8 || status == BusStatus::IoWrite as u8;
        let memory =
            status == BusStatus::MemoryRead as u8 || status == BusStatus::MemoryWrite as u8;
        if cycle.t_state == MOO_T3 && (port || memory) {
            let write =
                status == BusStatus::IoWrite as u8 || status == BusStatus::MemoryWrite as u8;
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

/// Formats the ALE, READY, LOCK, INTR, NMI and BUSY pins of one clock: the letter of an
/// active pin, `-` for an inactive pin and `.` for a pin the MOO record lacks. LOCK is active
/// at the low level, the other pins at the high level.
fn pin_letters(cycle: &TraceCycle) -> String {
    [
        (Some(cycle.ale), 'A'),
        (cycle.ready, 'R'),
        (cycle.lock.map(|level| !level), 'L'),
        (Some(cycle.intr), 'I'),
        (Some(cycle.nmi), 'N'),
        (cycle.busy, 'B'),
    ]
    .iter()
    .map(|&(active, letter)| match active {
        Some(true) => letter,
        Some(false) => '-',
        None => '.',
    })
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
/// first differing signal named and its clock marked by `>`.
fn trace_window(
    expected: &[MooCycle],
    actual: &[TraceCycle],
    word_bus: bool,
    version: MooVersion,
) -> String {
    let common = expected.len().min(actual.len());
    let lanes = data_lanes(expected, word_bus);
    let difference = expected.iter().enumerate().find_map(|(index, cycle)| {
        let signal = first_signal_difference(cycle, actual.get(index)?, lanes[index], version)?;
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
        "  columns: ALE/READY/LOCK/INTR/NMI/BUSY address S4:S3 MEM IO BHE data S2:S0 T QS \
         byte, address compared on ALE clocks\n",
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
