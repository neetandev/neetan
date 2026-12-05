#![cfg(feature = "verification")]
//! The test286.asm self-test ROM on the clocked core, read from `tests/test286`.
//!
//! One run starts with RESET and covers the real mode POST codes, the two RESETs of POST 07
//! through the shutdown and the reset routine, protected mode, ring 3 and the task switches. It
//! ends with the EE observation stream, the text PASS and a HLT after POST FF.

use cpu_286::{BusStatus, Host, Intel286};

/// The 64 KiB ROM image.
const ROM_BYTES: &[u8] = include_bytes!("test286/test286.bin");
/// Expected EE observation stream.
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
/// Diagnostic port of the POST codes.
const POST_PORT: u16 = 0x0190;
/// ASCII output port.
const OUT_PORT: u16 = 0x0191;
/// Clock budget of a run.
const CLOCK_BUDGET: u64 = 100_000_000;
/// POST codes of the run in order. The RESETs of POST 07 resume without a POST code.
const POST_HISTORY: [u8; 31] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x1D, 0x1E, 0x1F, 0x23, 0x07, 0x08, 0x09, 0x20, 0x22,
    0x0B, 0x0C, 0x0D, 0x0F, 0x10, 0x12, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0xEE, 0xFF,
];
/// Text that POST 20 writes at ring 3 with IOPL 3 before the EE stream.
const IOPL_TEST_MARKER: &str = ".";
/// Final text of a successful run.
const PASS_MESSAGE: &[u8] = b"PASS\r\n";
/// Number of RESETs of POST 07: one for each of its two register patterns.
const POST_07_RESETS: usize = 2;
/// Address of the RESET record of POST 07: magic word, magic word and state.
const RESET_RECORD: usize = 0x0580;

/// A1 of a halt cycle: high for HLT, low for the shutdown, [PRM] p.11-7.
const HALT_ADDRESS_A1: u32 = 1 << 1;
/// Clocks of a RESET pulse, the minimum of [HRM87] p.3-67.
const RESET_PULSE_CLOCKS: u32 = 16;

/// Host with 16 MiB of memory, the ROM read only at F0000 and FF0000, and the POST and ASCII
/// output ports. It answers every shutdown cycle with a RESET pulse. READY# stays active, and
/// BUSY#, ERROR#, INTR, NMI and HOLD stay inactive.
struct TestBus {
    /// Memory bytes.
    memory: Vec<u8>,
    /// POST codes in write order.
    post_history: Vec<u8>,
    /// Bytes written to the ASCII output port.
    ascii_output: Vec<u8>,
    /// Clocks left of the current RESET pulse.
    reset_clocks: u32,
    /// RESET pulses that answered a shutdown.
    resets: usize,
    /// True after a halt cycle of HLT.
    halted: bool,
}

impl TestBus {
    /// Returns a bus with the ROM at both addresses and cleared RAM.
    fn new() -> Self {
        assert_eq!(ROM_BYTES.len(), ROM_SIZE, "test286.bin must be 64 KiB");
        let mut memory = vec![0; MEMORY_SIZE];
        memory[ROM_BASE..ROM_BASE + ROM_SIZE].copy_from_slice(ROM_BYTES);
        memory[ROM_ALIAS_BASE..ROM_ALIAS_BASE + ROM_SIZE].copy_from_slice(ROM_BYTES);
        Self {
            memory,
            post_history: Vec::new(),
            ascii_output: Vec::new(),
            reset_clocks: RESET_PULSE_CLOCKS,
            resets: 0,
            halted: false,
        }
    }

    /// Returns true for an address in the ROM or its alias.
    fn is_rom(address: usize) -> bool {
        (ROM_BASE..ROM_BASE + ROM_SIZE).contains(&address)
            || (ROM_ALIAS_BASE..ROM_ALIAS_BASE + ROM_SIZE).contains(&address)
    }

    /// Writes a byte to memory outside the ROM.
    fn write_byte(&mut self, address: usize, value: u8) {
        if !Self::is_rom(address) {
            self.memory[address] = value;
        }
    }
}

impl Host for TestBus {
    fn reset_active(&mut self) -> bool {
        self.reset_clocks > 0
    }

    fn start_cycle(&mut self, address: u32, status: BusStatus, _bhe_active: bool) {
        if status == BusStatus::HaltOrShutdown {
            if address & HALT_ADDRESS_A1 == 0 {
                self.reset_clocks = RESET_PULSE_CLOCKS;
                self.resets += 1;
            } else {
                self.halted = true;
            }
        }
    }

    fn ready_active(&mut self) -> bool {
        true
    }

    fn read(&mut self, address: u32, status: BusStatus, _bhe_active: bool) -> u16 {
        if matches!(status, BusStatus::IoRead) {
            return 0xFFFF;
        }
        let even = (address & ADDRESS_MASK & !1) as usize;
        u16::from_le_bytes([self.memory[even], self.memory[even + 1]])
    }

    fn write(&mut self, address: u32, value: u16, status: BusStatus, bhe_active: bool) {
        let [low, high] = value.to_le_bytes();
        if matches!(status, BusStatus::IoWrite) {
            let port = address as u16;
            let byte = if port & 1 == 0 { low } else { high };
            match port {
                POST_PORT => self.post_history.push(byte),
                OUT_PORT => self.ascii_output.push(byte),
                _ => {}
            }
            return;
        }
        let address = (address & ADDRESS_MASK) as usize;
        if address & 1 == 0 {
            self.write_byte(address, low);
            if bhe_active {
                self.write_byte(address + 1, high);
            }
        } else {
            self.write_byte(address, high);
        }
    }

    fn busy_active(&mut self) -> bool {
        false
    }

    fn error_active(&mut self) -> bool {
        false
    }

    fn interrupt_request(&mut self) -> bool {
        false
    }

    fn nmi_active(&mut self) -> bool {
        false
    }

    fn hold_request(&mut self) -> bool {
        false
    }

    /// Counts down the RESET pulse.
    fn tick(&mut self) {
        self.reset_clocks = self.reset_clocks.saturating_sub(1);
    }
}

/// Result of a run of the ROM.
struct Run {
    /// Core at the end of the run.
    cpu: Intel286,
    /// Bus at the end of the run.
    bus: TestBus,
    /// Clocks of the run.
    clocks: u64,
}

/// Starts with a RESET pulse and runs the ROM until it halts, the core stops or the clock budget
/// ends. The test system answers every shutdown with a RESET pulse and keeps RAM, which the
/// RESET test of POST 07 needs: the INT3 of POST 07 uses an interrupt table with the limit 0,
/// and the interrupt, the #GP and the double fault fail. Each RESET enters the ROM at
/// F000:FFF0, and the ROM chooses its path from the record at 0580: the first RESET repeats the
/// protected mode entry with the complement pattern, the second clears the record and continues
/// at POST 08.
fn run_rom() -> Run {
    let mut bus = TestBus::new();
    let mut cpu = Intel286::new();
    let mut clocks = 0;
    while cpu.stop_reason().is_none() && !bus.halted && clocks < CLOCK_BUDGET {
        cpu.clock(&mut bus);
        clocks += 1;
    }
    Run { cpu, bus, clocks }
}

/// Returns the first line of the EE stream that differs from the reference, or a line count
/// difference.
fn first_ee_difference(produced: &str) -> Option<String> {
    let mismatch = produced
        .lines()
        .zip(EE_REFERENCE.lines())
        .enumerate()
        .find(|(_, (got, want))| got != want);
    match mismatch {
        Some((index, (got, want))) => {
            Some(format!("line {}: got {got:?}, want {want:?}", index + 1))
        }
        None => {
            let produced_lines = produced.lines().count();
            let expected_lines = EE_REFERENCE.lines().count();
            (produced_lines != expected_lines)
                .then(|| format!("produced {produced_lines} lines, expected {expected_lines}"))
        }
    }
}

#[test]
fn rom_reaches_post_ff_with_the_reference_ee_stream() {
    let run = run_rom();
    assert_eq!(run.cpu.stop_reason(), None, "after {} clocks", run.clocks);
    assert!(run.bus.halted, "no HLT within {} clocks", run.clocks);
    assert_eq!(run.bus.post_history, POST_HISTORY);
    assert_eq!(run.bus.resets, POST_07_RESETS);
    assert!(
        run.bus.memory[RESET_RECORD..RESET_RECORD + 6]
            .iter()
            .all(|&byte| byte == 0)
    );
    assert!(run.bus.ascii_output.ends_with(PASS_MESSAGE));
    let output = std::str::from_utf8(&run.bus.ascii_output).expect("the ROM writes ASCII only");
    let produced = output
        .strip_prefix(IOPL_TEST_MARKER)
        .expect("the output starts with the IOPL test marker");
    assert_eq!(first_ee_difference(produced), None);
}
