//! Implements the Zilog Z80 emulation.
//!
//! Following references were used to write the emulator:
//!
//! - Zilog, "Z80 CPU User Manual".
//! - MAME Z80 emulator (`devices/cpu/z80/`).

mod alu;
mod execute;
mod execute_cb;
mod execute_ed;
mod execute_xy;
mod flags;
mod interrupt;
mod state;

use core::ops::{Deref, DerefMut};

use common::CpuZ80;
pub use flags::Z80Flags;
pub use state::Z80State;

/// Default Z80 clock frequency used by verification tests.
pub const DEFAULT_CLOCK_HZ: u32 = 4_000_000;

/// Process technology of the emulated Z80. It selects the behaviour that differs between
/// NMOS and CMOS parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Z80Model {
    /// NMOS Z80. A maskable interrupt accepted right after LD A,I or LD A,R clears P/V.
    #[default]
    Nmos,
    /// CMOS Z80.
    Cmos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexMode {
    HL,
    IX,
    IY,
}

/// Zilog Z80 CPU emulator.
pub struct Z80 {
    /// Embedded state for save/restore.
    pub state: Z80State,

    clock_hz: u32,
    model: Z80Model,
    /// Set while the instruction of an IM0 interrupt response executes: opcode bytes come
    /// from acknowledge cycles and PC stays at the interrupted address.
    interrupt_mode_0_response: bool,
    cycles_remaining: i64,
    /// Bus cycle at the start of the running `run_for` or `step` call.
    run_start_cycle: u64,
    /// Cycle budget of the running `run_for` or `step` call.
    run_budget: i64,
}

impl Deref for Z80 {
    type Target = Z80State;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for Z80 {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl Default for Z80 {
    fn default() -> Self {
        Self::new(DEFAULT_CLOCK_HZ)
    }
}

impl Z80 {
    /// Creates a new NMOS Z80 CPU in its reset state.
    pub fn new(clock_hz: u32) -> Self {
        Self::with_model(clock_hz, Z80Model::Nmos)
    }

    /// Creates a new Z80 CPU of the given model in its reset state.
    pub fn with_model(clock_hz: u32, model: Z80Model) -> Self {
        let mut cpu = Self {
            state: Z80State::default(),
            clock_hz,
            model,
            interrupt_mode_0_response: false,
            cycles_remaining: 0,
            run_start_cycle: 0,
            run_budget: 0,
        };
        cpu.reset();
        cpu
    }

    /// Returns the model of the CPU.
    pub const fn model(&self) -> Z80Model {
        self.model
    }

    #[inline(always)]
    pub(crate) fn clk(&mut self, cycles: i32) {
        self.cycles_remaining -= i64::from(cycles);
    }

    /// Bus cycle of the current T-state.
    #[inline(always)]
    fn current_cycle(&self) -> u64 {
        self.run_start_cycle + (self.run_budget - self.cycles_remaining) as u64
    }

    /// Advances to the T-state that samples the bus and publishes its cycle.
    #[inline(always)]
    pub(crate) fn begin_access(&mut self, bus: &mut impl common::Bus, sample_offset: i32) {
        self.clk(sample_offset);
        bus.set_current_cycle(self.current_cycle());
    }

    /// Charges the wait states the bus reports. A negative wait counts as zero.
    #[inline(always)]
    fn charge_wait(&mut self, bus: &mut impl common::Bus) {
        self.cycles_remaining -= bus.drain_wait_cycles().max(0);
    }

    /// Charges the wait states of the access and finishes its machine cycle.
    #[inline(always)]
    pub(crate) fn finish_access(&mut self, bus: &mut impl common::Bus, remaining_cycles: i32) {
        self.charge_wait(bus);
        self.clk(remaining_cycles);
    }

    #[inline(always)]
    pub(crate) fn read_byte(&mut self, bus: &mut impl common::Bus, address: u16) -> u8 {
        self.begin_access(bus, 1);
        let value = bus.read_byte(u32::from(address));
        self.finish_access(bus, 2);
        value
    }

    #[inline(always)]
    pub(crate) fn write_byte(&mut self, bus: &mut impl common::Bus, address: u16, value: u8) {
        self.begin_access(bus, 1);
        bus.write_byte(u32::from(address), value);
        self.finish_access(bus, 2);
    }

    #[inline(always)]
    pub(crate) fn fetch_u8(&mut self, bus: &mut impl common::Bus) -> u8 {
        let value = self.read_byte(bus, self.pc);
        if !self.interrupt_mode_0_response {
            self.pc = self.pc.wrapping_add(1);
        }
        value
    }

    #[inline(always)]
    pub(crate) fn fetch_u16(&mut self, bus: &mut impl common::Bus) -> u16 {
        let low = u16::from(self.fetch_u8(bus));
        let high = u16::from(self.fetch_u8(bus));
        low | (high << 8)
    }

    #[inline(always)]
    pub(crate) fn fetch_m1(&mut self, bus: &mut impl common::Bus) -> u8 {
        if self.interrupt_mode_0_response {
            return self.acknowledge_interrupt(bus);
        }
        self.begin_access(bus, 1);
        let value = bus.fetch_opcode_byte(u32::from(self.pc));
        self.pc = self.pc.wrapping_add(1);
        self.increment_r();
        self.finish_access(bus, 3);
        value
    }

    /// Runs an interrupt acknowledge cycle: an M1 cycle with two automatic wait clocks whose
    /// data is the byte `acknowledge_irq` returns.
    pub(crate) fn acknowledge_interrupt(&mut self, bus: &mut impl common::Bus) -> u8 {
        self.begin_access(bus, 3);
        let value = bus.acknowledge_irq();
        self.increment_r();
        self.finish_access(bus, 3);
        value
    }

    /// Runs the M1 cycle of a halted CPU: an opcode fetch at PC whose data is ignored.
    fn fetch_halted_opcode(&mut self, bus: &mut impl common::Bus) {
        self.begin_access(bus, 1);
        bus.fetch_opcode_byte(u32::from(self.pc));
        self.increment_r();
        self.finish_access(bus, 3);
    }

    #[inline(always)]
    pub(crate) fn read_port(&mut self, bus: &mut impl common::Bus, port: u16) -> u8 {
        self.begin_access(bus, 2);
        let value = bus.io_read_byte(port);
        self.finish_access(bus, 2);
        value
    }

    #[inline(always)]
    pub(crate) fn write_port(&mut self, bus: &mut impl common::Bus, port: u16, value: u8) {
        self.begin_access(bus, 2);
        bus.io_write_byte(port, value);
        self.finish_access(bus, 2);
    }

    pub(crate) fn push(&mut self, bus: &mut impl common::Bus, value: u16) {
        self.sp = self.sp.wrapping_sub(1);
        self.write_byte(bus, self.sp, (value >> 8) as u8);
        self.sp = self.sp.wrapping_sub(1);
        self.write_byte(bus, self.sp, value as u8);
    }

    pub(crate) fn pop(&mut self, bus: &mut impl common::Bus) -> u16 {
        let low = u16::from(self.read_byte(bus, self.sp));
        self.sp = self.sp.wrapping_add(1);
        let high = u16::from(self.read_byte(bus, self.sp));
        self.sp = self.sp.wrapping_add(1);
        low | (high << 8)
    }

    #[inline(always)]
    pub(crate) fn set_q_latch(&mut self, value: bool) {
        self.q_latch = value;
    }

    pub(crate) fn finish_q(&mut self) {
        self.q = if self.q_latch {
            self.flags.compress()
        } else {
            0
        };
    }

    pub(crate) fn execute_one(&mut self, bus: &mut impl common::Bus) {
        self.charge_wait(bus);
        if self.pending_irq != 0 {
            self.check_interrupts(bus);
        }
        self.ei = 0;
        if self.halted {
            self.fetch_halted_opcode(bus);
            return;
        }
        self.p = 0;
        self.set_q_latch(false);

        let opcode = self.fetch_m1(bus);
        self.execute_opcode(opcode, bus);
        self.finish_q();
    }

    /// Executes the instruction that starts with the fetched `first_opcode`.
    pub(crate) fn execute_opcode(&mut self, first_opcode: u8, bus: &mut impl common::Bus) {
        let mut mode = IndexMode::HL;
        let mut xy_prefix = false;
        let mut opcode = first_opcode;
        loop {
            match opcode {
                0xDD => {
                    mode = IndexMode::IX;
                    xy_prefix = true;
                    opcode = self.fetch_m1(bus);
                }
                0xFD => {
                    mode = IndexMode::IY;
                    xy_prefix = true;
                    opcode = self.fetch_m1(bus);
                }
                _ => break,
            }
        }

        match opcode {
            0xCB if mode != IndexMode::HL => {
                let displacement = self.fetch_u8(bus) as i8;
                let address = self
                    .current_hl(mode)
                    .wrapping_add_signed(i16::from(displacement));
                self.wz = address;
                let cb_opcode = self.fetch_u8(bus);
                self.clk(2);
                self.execute_cb_indexed(cb_opcode, address, bus);
            }
            0xCB => {
                let cb_opcode = self.fetch_m1(bus);
                self.execute_cb(cb_opcode, bus);
            }
            0xED => {
                let ed_opcode = self.fetch_m1(bus);
                self.execute_ed(ed_opcode, bus);
            }
            _ => self.execute_base(opcode, mode, xy_prefix, bus),
        }
    }

    /// Loads complete CPU state without resetting execution latches.
    pub fn load_state(&mut self, state: &Z80State) {
        self.state = state.clone();
    }

    /// Clones the authoritative state at an instruction boundary.
    pub fn capture_state(&self) -> Z80State {
        self.state.clone()
    }

    /// Validates and replaces the authoritative state transactionally.
    pub fn restore_state(
        &mut self,
        state: Z80State,
    ) -> Result<(), save_state::StateValidationError> {
        save_state::restore_root(self, state, &())
    }

    /// Executes one instruction or halted M1 cycle, servicing pending interrupts first.
    /// This entry point should only be used in tests.
    pub fn step(&mut self, bus: &mut impl common::Bus) {
        self.run_start_cycle = bus.current_cycle();
        self.run_budget = i64::MAX;
        self.cycles_remaining = i64::MAX;
        self.execute_one(bus);
        self.charge_wait(bus);
        bus.set_current_cycle(self.current_cycle());
        bus.on_instruction_end();
        self.charge_wait(bus);
        bus.set_current_cycle(self.current_cycle());
    }

    /// Returns the number of T-states consumed by the last `step()` call.
    pub fn cycles_consumed(&self) -> u64 {
        (i64::MAX - self.cycles_remaining) as u64
    }
}

impl CpuZ80 for Z80 {
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl common::Bus) -> u64 {
        self.run_start_cycle = bus.current_cycle();
        self.run_budget = cycles_to_run as i64;
        self.cycles_remaining = self.run_budget;

        while self.cycles_remaining > 0 {
            if self.halted {
                if bus.has_nmi() {
                    self.pending_irq |= crate::PENDING_NMI;
                }
                if self.iff1 && bus.has_irq() {
                    self.pending_irq |= crate::PENDING_IRQ;
                } else {
                    self.pending_irq &= !crate::PENDING_IRQ;
                }
            }

            self.execute_one(bus);
            self.charge_wait(bus);
            bus.set_current_cycle(self.current_cycle());

            bus.on_instruction_end();
            self.charge_wait(bus);
            bus.set_current_cycle(self.current_cycle());

            if bus.has_nmi() {
                self.pending_irq |= crate::PENDING_NMI;
            }
            if bus.has_irq() {
                self.pending_irq |= crate::PENDING_IRQ;
            } else {
                self.pending_irq &= !crate::PENDING_IRQ;
            }

            if bus.reset_pending() || bus.cpu_should_yield() {
                break;
            }
        }

        bus.set_current_cycle(self.current_cycle());
        (self.run_budget - self.cycles_remaining) as u64
    }

    fn reset(&mut self) {
        self.state = Z80State::default();
        self.clock_hz = self.clock_hz.max(1);
        self.halted = false;
        self.pending_irq = 0;
        self.q_latch = false;
    }

    fn halted(&self) -> bool {
        self.halted
    }

    fn clock_hz(&self) -> u32 {
        self.clock_hz
    }

    fn set_clock_hz(&mut self, clock_hz: u32) {
        self.clock_hz = clock_hz.max(1);
    }

    fn pc(&self) -> u16 {
        self.state.pc
    }

    fn set_pc(&mut self, value: u16) {
        self.state.pc = value;
    }

    fn sp(&self) -> u16 {
        self.state.sp
    }

    fn set_sp(&mut self, value: u16) {
        self.state.sp = value;
    }

    fn af(&self) -> u16 {
        self.state.af()
    }

    fn set_af(&mut self, value: u16) {
        self.state.set_af(value);
    }

    fn bc(&self) -> u16 {
        self.state.bc()
    }

    fn set_bc(&mut self, value: u16) {
        self.state.set_bc(value);
    }

    fn de(&self) -> u16 {
        self.state.de()
    }

    fn set_de(&mut self, value: u16) {
        self.state.set_de(value);
    }

    fn hl(&self) -> u16 {
        self.state.hl()
    }

    fn set_hl(&mut self, value: u16) {
        self.state.set_hl(value);
    }

    fn ix(&self) -> u16 {
        self.state.ix
    }

    fn set_ix(&mut self, value: u16) {
        self.state.ix = value;
    }

    fn iy(&self) -> u16 {
        self.state.iy
    }

    fn set_iy(&mut self, value: u16) {
        self.state.iy = value;
    }

    fn i(&self) -> u8 {
        self.state.i
    }

    fn set_i(&mut self, value: u8) {
        self.state.i = value;
    }

    fn r(&self) -> u8 {
        self.state.r()
    }

    fn set_r(&mut self, value: u8) {
        self.state.set_r(value);
    }

    fn iff1(&self) -> bool {
        self.state.iff1
    }

    fn set_iff1(&mut self, value: bool) {
        self.state.iff1 = value;
    }

    fn iff2(&self) -> bool {
        self.state.iff2
    }

    fn set_iff2(&mut self, value: bool) {
        self.state.iff2 = value;
    }

    fn im(&self) -> u8 {
        self.state.im
    }

    fn set_im(&mut self, value: u8) {
        self.state.im = value & 0x03;
    }
}

impl save_state::AfterRestore for Z80 {
    fn after_restore(&mut self) {
        self.cycles_remaining = 0;
    }
}

impl save_state::RestoreTarget for Z80 {
    type State = Z80State;
    type ValidationContext = ();

    fn replace_state(&mut self, state: Self::State) {
        self.state = state;
    }
}
