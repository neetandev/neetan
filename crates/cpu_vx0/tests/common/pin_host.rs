//! Flat memory host with an INTR line, a READY line and a fixed number of wait states.

use cpu_vx0::{BusStatus, CycleSnapshot, Host, NecVx0, NecVx0Model, Register};

/// Physical address of the test program at 1000:0000.
pub const PROGRAM: usize = 0x10000;
/// Physical address of the data segment at 2000:0000.
pub const DATA: usize = 0x20000;
/// Physical address of the stack segment at 3000:0000.
pub const STACK: usize = 0x30000;

/// Flat 1 MiB memory host.
pub struct PinHost {
    /// 1 MiB of memory.
    pub memory: Vec<u8>,
    /// INTR level. The second interrupt acknowledge cycle clears it.
    pub interrupt: bool,
    /// READY level.
    pub ready: bool,
    /// Wait states of every bus cycle.
    pub wait_states: u32,
    /// Vector of the interrupt acknowledge.
    pub vector: u8,
    /// Number of interrupt acknowledge cycles.
    pub acknowledges: u32,
    /// LOCK output.
    pub locked: bool,
    /// READY samples of the bus cycle that still read low.
    waits_left: u32,
}

impl PinHost {
    /// Writes `bytes` to memory at `address`.
    pub fn put(&mut self, address: usize, bytes: &[u8]) {
        self.memory[address..address + bytes.len()].copy_from_slice(bytes);
    }

    /// Sets the interrupt vector `vector` to `segment`:`offset`.
    pub fn set_vector(&mut self, vector: usize, segment: u16, offset: u16) {
        self.put(vector * 4, &offset.to_le_bytes());
        self.put(vector * 4 + 2, &segment.to_le_bytes());
    }

    /// Returns the stack word at `pointer`.
    pub fn stack_word(&self, pointer: u16) -> u16 {
        let address = STACK + usize::from(pointer);
        u16::from_le_bytes([self.memory[address], self.memory[address + 1]])
    }
}

impl Host for PinHost {
    fn tick(&mut self) {}

    fn set_lock(&mut self, locked: bool) {
        self.locked = locked;
    }

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        self.interrupt
    }

    fn ready(&mut self) -> bool {
        if self.waits_left != 0 {
            self.waits_left -= 1;
            return false;
        }
        self.ready
    }

    fn start_access(&mut self, _address: u32, _status: BusStatus, _width: u8) {
        self.waits_left = self.wait_states;
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self, address: u32, _status: BusStatus, width: u8) -> u16 {
        let address = address as usize;
        let high = if width == 2 {
            self.memory[address + 1]
        } else {
            0
        };
        u16::from_le_bytes([self.memory[address], high])
    }

    fn write(&mut self, address: u32, value: u16, _status: BusStatus, width: u8) {
        let address = address as usize;
        self.memory[address..address + usize::from(width)]
            .copy_from_slice(&value.to_le_bytes()[..usize::from(width)]);
    }

    fn acknowledge(&mut self) -> u16 {
        self.acknowledges += 1;
        if self.acknowledges.is_multiple_of(2) {
            self.interrupt = false;
        }
        u16::from(self.vector)
    }
}

/// Creates a CPU with FLAGS `flags`, an empty queue and `program` at 1000:0000.
pub fn setup(model: NecVx0Model, flags: u16, program: &[u8]) -> (NecVx0, PinHost) {
    let mut host = PinHost {
        memory: vec![0; 1 << 20],
        interrupt: false,
        ready: true,
        wait_states: 0,
        vector: 0x20,
        acknowledges: 0,
        locked: false,
        waits_left: 0,
    };
    host.put(PROGRAM, program);
    let mut cpu = NecVx0::new(model);
    for (register, value) in [
        (Register::Cs, 0x1000),
        (Register::Ds, 0x2000),
        (Register::Es, 0x2000),
        (Register::Ss, 0x3000),
        (Register::Sp, 0x1000),
        (Register::Flags, flags),
    ] {
        cpu.set_register(register, value);
    }
    cpu.set_register(Register::Pc, 0);
    cpu.set_prefetch_queue(&[]);
    (cpu, host)
}

/// Runs `clocks` clocks.
pub fn run(cpu: &mut NecVx0, host: &mut PinHost, clocks: u32) {
    for _ in 0..clocks {
        cpu.clock(host);
    }
}

/// Runs at most `limit` clocks until `stop` accepts the snapshot of a clock.
pub fn run_until(
    cpu: &mut NecVx0,
    host: &mut PinHost,
    limit: u32,
    mut stop: impl FnMut(&NecVx0, &mut PinHost, &CycleSnapshot) -> bool,
) -> bool {
    (0..limit).any(|_| {
        let snapshot = cpu.clock_with_cycles(host);
        stop(cpu, host, &snapshot)
    })
}
