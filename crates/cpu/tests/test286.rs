//! End-to-end CPU verification using the test286.asm self-test ROM.
//!
//! The Makefile in `test286/` assembles `test286/test286.bin` from the
//! test286.asm git submodule at `test286/upstream/` and copies the POST 0xEE
//! reference output next to it. The test reads only the checked-in files
//! beside the Makefile. The 64KB ROM runs the test phases across real mode,
//! the RESET continuation after two triple faults, protected mode, ring 3
//! and 286 task switches. It then prints the POST 0xEE observation stream
//! and HLTs with POST code 0xFF on success. The test286.asm README lists the
//! POST codes.

use common::{Bus, Cpu};
use cpu::I286;

const ROM_BYTES: &[u8] = include_bytes!("test286/test286.bin");
const EE_REFERENCE: &str = include_str!("test286/test286-EE-reference.txt");

/// Size of the 24-bit physical address space.
const MEMORY_SIZE: usize = 0x0100_0000;
/// Mask of the 24 physical address lines.
const ADDRESS_MASK: u32 = 0x00FF_FFFF;
/// Size of the ROM image.
const ROM_SIZE: usize = 0x0001_0000;
/// Physical address of the ROM at the top of the first megabyte.
const ROM_BASE: usize = 0x000F_0000;
/// Physical address of the ROM alias at the top of the 24-bit address space.
const ROM_ALIAS_BASE: usize = 0x00FF_0000;
/// Physical address of the six byte RESET continuation record of the ROM.
const RESET_RECORD_BASE: usize = 0x0000_0580;
/// Size of the RESET continuation record.
const RESET_RECORD_SIZE: usize = 6;

/// Diagnostic port of the POST codes. Matches `POST_PORT` in the Makefile.
const POST_PORT: u16 = 0x0190;
/// ASCII output port. Matches `OUT_PORT` in the Makefile.
const OUT_PORT: u16 = 0x0191;

/// Number of triple fault RESETs the POST 0x07 phase triggers.
const EXPECTED_RESETS: u32 = 2;
/// Text the ROM prints before the EE stream in the IOPL test.
const IOPL_TEST_MARKER: &str = ".";
/// Final text of a successful run.
const PASS_MESSAGE: &[u8] = b"PASS\r\n";

const MAX_STEPS: u64 = 500_000_000;

struct TestBus {
    memory: Vec<u8>,
    post_history: Vec<u8>,
    last_post: Option<u8>,
    ascii_output: Vec<u8>,
}

impl TestBus {
    fn new() -> Self {
        assert_eq!(ROM_BYTES.len(), ROM_SIZE, "test286.bin must be 64KB");
        let mut memory = vec![0u8; MEMORY_SIZE];
        memory[ROM_BASE..ROM_BASE + ROM_SIZE].copy_from_slice(ROM_BYTES);
        memory[ROM_ALIAS_BASE..ROM_ALIAS_BASE + ROM_SIZE].copy_from_slice(ROM_BYTES);
        // An independent run starts with a cleared RESET continuation record.
        memory[RESET_RECORD_BASE..RESET_RECORD_BASE + RESET_RECORD_SIZE].fill(0);
        Self {
            memory,
            post_history: Vec::new(),
            last_post: None,
            ascii_output: Vec::new(),
        }
    }

    /// Returns whether the physical address lies in the ROM or its alias.
    fn is_rom(address: usize) -> bool {
        (ROM_BASE..ROM_BASE + ROM_SIZE).contains(&address)
            || (ROM_ALIAS_BASE..ROM_ALIAS_BASE + ROM_SIZE).contains(&address)
    }
}

impl Bus for TestBus {
    fn read_byte(&mut self, address: u32) -> u8 {
        self.memory[(address & ADDRESS_MASK) as usize]
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = (address & ADDRESS_MASK) as usize;
        if !Self::is_rom(address) {
            self.memory[address] = value;
        }
    }

    fn io_read_byte(&mut self, _port: u16) -> u8 {
        0xFF
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        match port {
            POST_PORT => {
                self.post_history.push(value);
                self.last_post = Some(value);
            }
            OUT_PORT => {
                self.ascii_output.push(value);
            }
            _ => {}
        }
    }

    fn has_irq(&self) -> bool {
        false
    }

    fn acknowledge_irq(&mut self) -> u8 {
        0
    }

    fn has_nmi(&self) -> bool {
        false
    }

    fn acknowledge_nmi(&mut self) {}

    fn current_cycle(&self) -> u64 {
        0
    }

    fn set_current_cycle(&mut self, _cycle: u64) {}
}

/// Result of one ROM run.
struct RunOutcome {
    cpu: I286,
    bus: TestBus,
    steps: u64,
    resets: u32,
}

impl RunOutcome {
    /// Describes the run state for assertion messages.
    fn describe(&self) -> String {
        format!(
            "after {} steps and {} RESETs; last POST: {:?}, history: [{}], \
             ASCII tail: {:?}",
            self.steps,
            self.resets,
            self.bus.last_post,
            format_post_history(&self.bus.post_history),
            ascii_tail(&self.bus.ascii_output),
        )
    }
}

/// Runs the ROM from RESET until it halts. A shutdown asserts RESET and keeps RAM.
fn run_rom() -> RunOutcome {
    let mut cpu = I286::new();
    let mut bus = TestBus::new();
    let mut steps = 0u64;
    let mut resets = 0u32;
    while steps < MAX_STEPS {
        if cpu.shutdown() {
            cpu.reset();
            resets += 1;
            continue;
        }
        if cpu.halted() {
            break;
        }
        cpu.step(&mut bus);
        steps += 1;
    }
    RunOutcome {
        cpu,
        bus,
        steps,
        resets,
    }
}

/// Runs the ROM and asserts that it halted with POST 0xFF.
fn run_rom_to_post_ff() -> RunOutcome {
    let outcome = run_rom();
    assert!(
        outcome.cpu.halted(),
        "CPU did not HLT within {MAX_STEPS} steps {}",
        outcome.describe(),
    );
    assert_eq!(
        outcome.bus.last_post,
        Some(0xFF),
        "test286.asm failed {}; consult the POST table of the test286.asm \
         README and crates/cpu/tests/test286/test286.lst",
        outcome.describe(),
    );
    outcome
}

fn format_post_history(history: &[u8]) -> String {
    history
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the last bytes of the ASCII output as text.
fn ascii_tail(output: &[u8]) -> String {
    const TAIL_LENGTH: usize = 80;
    let start = output.len().saturating_sub(TAIL_LENGTH);
    String::from_utf8_lossy(&output[start..]).into_owned()
}

#[test]
fn test286_reaches_post_ff() {
    let outcome = run_rom_to_post_ff();
    assert_eq!(
        outcome.resets,
        EXPECTED_RESETS,
        "the POST 0x07 phase must trigger exactly two triple fault RESETs {}",
        outcome.describe(),
    );
}

#[test]
fn test286_ascii_output_ends_with_pass() {
    let outcome = run_rom_to_post_ff();
    assert!(
        outcome.bus.ascii_output.ends_with(PASS_MESSAGE),
        "ASCII output must end with PASS and CRLF {}",
        outcome.describe(),
    );
}

#[test]
fn test286_ee_output_matches_reference() {
    let outcome = run_rom_to_post_ff();

    let output = std::str::from_utf8(&outcome.bus.ascii_output)
        .expect("EE output must be valid UTF-8 (ROM emits ASCII only)");
    let produced = output.strip_prefix(IOPL_TEST_MARKER).unwrap_or_else(|| {
        panic!(
            "ASCII output must start with the IOPL test marker {IOPL_TEST_MARKER:?}; \
             starts with {:?}",
            &output[..output.len().min(40)],
        )
    });

    // `str::lines` strips both LF and CRLF. This covers the CRLF of the final
    // PASS and a CRLF checkout of the reference. Trailing spaces stay intact.
    if produced.lines().eq(EE_REFERENCE.lines()) {
        return;
    }

    let mismatch = produced
        .lines()
        .zip(EE_REFERENCE.lines())
        .enumerate()
        .find(|(_, (got, want))| got != want);

    match mismatch {
        Some((line_index, (got, want))) => panic!(
            "EE output diverges at line {}:\n  got:  {got:?}\n  want: {want:?}",
            line_index + 1,
        ),
        None => {
            let produced_lines = produced.lines().count();
            let expected_lines = EE_REFERENCE.lines().count();
            panic!(
                "EE output length differs: produced {produced_lines} lines, \
                 expected {expected_lines} lines",
            );
        }
    }
}
