//! Test bus of the SingleStepTests harness: 16 MB of memory, I/O reads of all ones, the HLT
//! injection of the test board and an 82288 bus controller model that derives the command
//! outputs.

use cpu_286::{BusStatus, Host, TState};

use super::halt_injection::HaltInjector;

/// Size of the 24-bit address space.
const MEMORY_SIZE: usize = 1 << 24;

/// Value of an I/O read in the test setup.
const IO_READ_VALUE: u16 = 0xFFFF;

/// Read command bit of the memory and I/O command columns.
pub const COMMAND_READ: u8 = 0b100;

/// Write command bit of the memory and I/O command columns.
pub const COMMAND_WRITE: u8 = 0b001;

/// 82288 bus controller model that derives the command outputs from the T-state and status.
#[derive(Default)]
pub struct BusController {
    /// Status of the cycle latched in Ts.
    latched_status: Option<BusStatus>,
}

impl BusController {
    /// Returns the memory and I/O command columns of a clock: the command of the latched cycle
    /// is active in Tc.
    pub fn commands(&mut self, t_state: TState, bus_status: u8) -> (u8, u8) {
        match t_state {
            TState::Ts => {
                self.latched_status = decode_status(bus_status);
                (0, 0)
            }
            TState::Tc => match self.latched_status.take() {
                Some(BusStatus::CodeRead | BusStatus::MemoryRead) => (COMMAND_READ, 0),
                Some(BusStatus::MemoryWrite) => (COMMAND_WRITE, 0),
                Some(BusStatus::IoRead) => (0, COMMAND_READ),
                Some(BusStatus::IoWrite) => (0, COMMAND_WRITE),
                Some(BusStatus::HaltOrShutdown | BusStatus::InterruptAcknowledge) | None => (0, 0),
            },
            TState::Ti | TState::Th => (0, 0),
        }
    }
}

/// Memory, I/O and bus controller of one test run.
pub struct TestBus {
    /// Memory bytes.
    memory: Vec<u8>,
    /// Addresses written since the last reset.
    touched: Vec<u32>,
    /// Bus controller.
    controller: BusController,
    /// HLT injection of the test board.
    injector: HaltInjector,
}

impl TestBus {
    /// Creates a bus with cleared memory.
    pub fn new() -> Self {
        Self {
            memory: vec![0; MEMORY_SIZE],
            touched: Vec::new(),
            controller: BusController::default(),
            injector: HaltInjector::default(),
        }
    }

    /// Clears the memory written since the last reset and the bus controller, and starts the HLT
    /// injection for a test. `exception` is true for a test that records an exception.
    pub fn reset(&mut self, exception: bool) {
        for address in self.touched.drain(..) {
            self.memory[address as usize] = 0;
        }
        self.controller = BusController::default();
        self.injector = HaltInjector::new(exception);
    }

    /// Sets a memory byte.
    pub fn set(&mut self, address: u32, value: u8) {
        let address = address & (MEMORY_SIZE as u32 - 1);
        self.memory[address as usize] = value;
        self.touched.push(address);
    }

    /// Returns a memory byte.
    pub fn get(&self, address: u32) -> u8 {
        self.memory[(address & (MEMORY_SIZE as u32 - 1)) as usize]
    }

    /// Returns the memory and I/O command columns of a clock.
    pub fn commands(&mut self, t_state: TState, bus_status: u8) -> (u8, u8) {
        self.controller.commands(t_state, bus_status)
    }
}

/// Returns the cycle kind of a status nibble.
fn decode_status(bus_status: u8) -> Option<BusStatus> {
    match bus_status & 0x0F {
        0x0 => Some(BusStatus::InterruptAcknowledge),
        0x4 => Some(BusStatus::HaltOrShutdown),
        0x5 => Some(BusStatus::MemoryRead),
        0x6 => Some(BusStatus::MemoryWrite),
        0x9 => Some(BusStatus::IoRead),
        0xA => Some(BusStatus::IoWrite),
        0xD => Some(BusStatus::CodeRead),
        _ => None,
    }
}

impl Host for TestBus {
    /// Holds RESET low.
    fn reset_active(&mut self) -> bool {
        false
    }

    fn start_cycle(&mut self, _address: u32, _status: BusStatus, _bhe_active: bool) {}

    /// Ends every bus cycle without a wait state.
    fn ready_active(&mut self) -> bool {
        true
    }

    fn read(&mut self, address: u32, status: BusStatus, _bhe_active: bool) -> u16 {
        if matches!(status, BusStatus::IoRead) {
            return IO_READ_VALUE;
        }
        let even = address & !1;
        let word = u16::from_le_bytes([self.get(even), self.get(even + 1)]);
        if matches!(status, BusStatus::CodeRead) {
            self.injector.code_fetch(address, word)
        } else {
            word
        }
    }

    fn write(&mut self, address: u32, value: u16, status: BusStatus, bhe_active: bool) {
        if matches!(status, BusStatus::IoWrite) {
            return;
        }
        let even = address & !1;
        if address & 1 == 0 {
            self.set(even, value as u8);
        }
        if bhe_active {
            self.set(even + 1, (value >> 8) as u8);
        }
    }

    /// Holds BUSY# inactive. The suite names no processor extension.
    fn busy_active(&mut self) -> bool {
        false
    }

    /// Holds ERROR# inactive.
    fn error_active(&mut self) -> bool {
        false
    }

    /// Holds INTR low.
    fn interrupt_request(&mut self) -> bool {
        false
    }

    /// Holds NMI low.
    fn nmi_active(&mut self) -> bool {
        false
    }

    /// Holds HOLD low.
    fn hold_request(&mut self) -> bool {
        false
    }

    fn tick(&mut self) {}
}
