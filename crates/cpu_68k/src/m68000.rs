//! Motorola 68000 CPU core.
//!
//! The instruction bodies are generated from MAME's compact MC68000 decode
//! and microcode tables. This file provides the Rust shell, public state
//! surface, ALU helpers, and bus facade used by that checked-in generated code.

#[cfg(feature = "verification")]
use alloc::vec::Vec;
use alloc::{boxed::Box, vec};
use core::ops::{Deref, DerefMut};

use common::{
    Bus, CpuM68000, M68000AccessSize, M68000BusAccess, M68000BusError, M68000CycleKind,
    M68000FunctionCode,
};
use save_state::{StateValidationError, ValidateState};

/// Default Sharp X68000 68000 input clock in Hz.
pub const M68000_DEFAULT_CLOCK_HZ: u32 = 10_000_000;

const ADDRESS_MASK: u32 = 0x00FF_FFFF;
/// Largest cycle budget of one run call.
const RUN_BUDGET: i32 = 1 << 28;
/// Largest number of handler dispatches between two entry points. It ends a
/// state machine that no longer reaches an instruction boundary.
const MAX_DISPATCHES_BETWEEN_ENTRY_POINTS: usize = 4096;

/// Number of entries in the opcode decode table, one for each 16-bit opcode.
const DECODE_TABLE_SIZE: usize = 0x10000;

const S_RESET: u32 = 0;
const S_BUS_ERROR: u32 = 1;
const S_ADDRESS_ERROR: u32 = 2;
const S_DOUBLE_FAULT: u32 = 3;
const S_INTERRUPT: u32 = 4;
const S_TRACE: u32 = 5;
const S_ILLEGAL: u32 = 6;
const S_PRIVILEDGE: u32 = 7;
#[allow(dead_code)]
const S_LINEA: u32 = 8;
#[allow(dead_code)]
const S_LINEF: u32 = 9;
const S_FIRST_INSTRUCTION: u32 = S_ILLEGAL;

const SR_C: u32 = 0x0001;
const SR_V: u32 = 0x0002;
const SR_Z: u32 = 0x0004;
const SR_N: u32 = 0x0008;
const SR_X: u32 = 0x0010;
const SR_I: u32 = 0x0700;
const SR_S: u32 = 0x2000;
const SR_T: u32 = 0x8000;
const SR_CCR: u32 = SR_C | SR_V | SR_Z | SR_N | SR_X;
const SR_SR: u32 = SR_I | SR_S | SR_T;

const SSW_DATA: u32 = 0x01;
const SSW_PROGRAM: u32 = 0x02;
const SSW_CPU: u32 = 0x03;
const SSW_S: u32 = 0x04;
const SSW_N: u32 = 0x08;
const SSW_R: u32 = 0x10;
const SSW_CRITICAL: u32 = 0x20;

const PR_NONE: u32 = 0;
const PR_BERR: u32 = 1;

/// Exception vector taken when a bus error terminates an interrupt
/// acknowledge cycle.
const SPURIOUS_INTERRUPT_VECTOR: u16 = 0x18;

/// Number of reset-vector word reads at addresses 0, 2, 4, and 6.
const RESET_VECTOR_READ_COUNT: u32 = 4;

/// End condition of one run call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunLimit {
    /// Stops at the first stop point after the cycle budget is spent.
    Budget,
    /// Stops at the next instruction boundary.
    NextBoundary,
}

/// Packed 68000 status register flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct M68000Flags {
    bits: u16,
}

impl M68000Flags {
    /// Creates flags from a packed status register value.
    pub const fn from_bits(bits: u16) -> Self {
        Self { bits }
    }

    /// Returns the packed status register value.
    pub const fn bits(self) -> u16 {
        self.bits
    }
}

/// Motorola 68000 bus cycle direction used by verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M68000BusDirection {
    /// Memory or CPU-space read.
    Read,
    /// Memory write.
    Write,
}

/// Motorola 68000 bus cycle transfer size used by verification.
pub use common::M68000AccessSize as M68000BusSize;

/// Motorola 68000 bus cycle observed by the MOO verification corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct M68000BusCycle {
    /// Cycle timestamp relative to the current instruction.
    pub cycle: u32,
    /// Transfer direction.
    pub direction: M68000BusDirection,
    /// Transfer size.
    pub size: M68000BusSize,
    /// 24-bit physical address.
    pub address: u32,
    /// Data value on the 16-bit data bus.
    pub data: u16,
    /// 68000 function code.
    pub function_code: u8,
    /// Four-byte status tag used by the MOO verification corpus.
    pub status: [u8; 4],
}

/// Public Motorola 68000 CPU state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct M68000State {
    /// Data registers D0-D7.
    pub data: [u32; 8],
    /// Address registers A0-A6. A7 is selected from USP/SSP by SR.S.
    pub address: [u32; 7],
    /// User stack pointer.
    pub usp: u32,
    /// Supervisor stack pointer.
    pub ssp: u32,
    /// Instruction program counter.
    pub pc: u32,
    /// Status register.
    pub sr: u16,
    /// Prefetched instruction word.
    pub ir: u16,
    /// Prefetched extension word.
    pub irc: u16,
}

impl Default for M68000State {
    fn default() -> Self {
        Self {
            data: [0; 8],
            address: [0; 7],
            usp: 0,
            ssp: 0,
            pc: 0,
            sr: 0x2700,
            ir: 0,
            irc: 0,
        }
    }
}

save_state::runtime_state! {
    /// Complete MC68000 microcoded runtime state at a resumable boundary.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct M68000RuntimeState {
        stopped: bool,
        m_da: [u32; 17],
        m_ipc: u32,
        m_pc: u32,
        m_au: u32,
        m_at: u32,
        m_aob: u32,
        m_dt: u32,
        m_int_vector: u32,
        m_sp: usize,
        m_t: u32,
        m_movems: usize,
        m_isr: u32,
        m_sr: u32,
        m_new_sr: u32,
        m_dbin: u32,
        m_dbout: u32,
        m_edb: u32,
        m_irc: u32,
        m_ir: u32,
        m_ird: u32,
        m_ftu: u32,
        m_aluo: u32,
        m_alue: u32,
        m_alub: u32,
        m_movemr: u32,
        m_irdi: u32,
        m_base_ssw: u32,
        m_ssw: u32,
        m_dcr: u32,
        m_virq_state: u32,
        m_nmi_pending: u32,
        m_int_level: u32,
        m_int_next_state: u32,
        m_inst_state: u32,
        m_inst_substate: u32,
        m_next_state: u32,
        m_post_run: u32,
        m_post_run_cycles: i32,
        m_reset_vector_reads_remaining: u32,
    }
}

impl Default for M68000RuntimeState {
    fn default() -> Self {
        Self {
            stopped: false,
            m_da: [0; 17],
            m_ipc: 0,
            m_pc: 0,
            m_au: 0,
            m_at: 0,
            m_aob: 0,
            m_dt: 0,
            m_int_vector: 0,
            m_sp: 16,
            m_t: 0,
            m_movems: 0,
            m_isr: 0,
            m_sr: SR_S | SR_I,
            m_new_sr: 0,
            m_dbin: 0,
            m_dbout: 0,
            m_edb: 0,
            m_irc: 0,
            m_ir: 0,
            m_ird: 0,
            m_ftu: 0,
            m_aluo: 0,
            m_alue: 0,
            m_alub: 0,
            m_movemr: 0,
            m_irdi: 0,
            m_base_ssw: 0,
            m_ssw: 0,
            m_dcr: 0,
            m_virq_state: 0,
            m_nmi_pending: 0,
            m_int_level: 0,
            m_int_next_state: 0,
            m_inst_state: S_RESET,
            m_inst_substate: 0,
            m_next_state: 0,
            m_post_run: PR_NONE,
            m_post_run_cycles: 0,
            m_reset_vector_reads_remaining: RESET_VECTOR_READ_COUNT,
        }
    }
}

impl ValidateState<()> for M68000RuntimeState {
    fn validate_state(&self, _context: &()) -> Result<(), StateValidationError> {
        if !matches!(self.m_sp, 15 | 16) || self.m_movems > 16 {
            return Err(StateValidationError::new(
                "MC68000 register selection state is invalid",
            ));
        }
        if self.m_sr & !(SR_SR | SR_CCR) != 0
            || self.m_sp != if self.m_sr & SR_S != 0 { 16 } else { 15 }
        {
            return Err(StateValidationError::new(
                "MC68000 status register state is invalid",
            ));
        }
        if self.m_int_level > 7
            || self.m_nmi_pending > 1
            || self.m_reset_vector_reads_remaining > RESET_VECTOR_READ_COUNT
        {
            return Err(StateValidationError::new(
                "MC68000 interrupt or reset state is invalid",
            ));
        }
        if !matches!(self.m_post_run, PR_NONE | PR_BERR) {
            return Err(StateValidationError::new(
                "MC68000 post-run state is invalid",
            ));
        }
        let largest_substate = MAX_RESUME_SUBSTATE
            .get((self.m_inst_state & 0xFFFF) as usize)
            .copied()
            .unwrap_or(MAX_RESUME_SUBSTATE[S_ILLEGAL as usize]);
        if !self.m_inst_substate.is_multiple_of(2) || self.m_inst_substate > largest_substate {
            return Err(StateValidationError::new(
                "MC68000 instruction substate is invalid",
            ));
        }
        Ok(())
    }
}

/// Motorola 68000 CPU core.
pub struct M68000 {
    clock_hz: u32,
    last_cycles: u64,
    /// Opcode to entry state map. The 256 KiB table lives on the heap to keep
    /// the core small on the stack.
    m_decode_table: Box<[u32; DECODE_TABLE_SIZE]>,
    /// Authoritative microcoded execution state.
    pub state: M68000RuntimeState,
    m_icount: i32,
    /// Bus cycle at the start of the running run call.
    call_start_cycle: u64,
    /// Cycle budget of the running run call.
    call_budget: i32,
    /// Bus cycle at the start of the running instruction.
    #[cfg(feature = "verification")]
    instruction_start_cycle: u64,
    #[cfg(feature = "verification")]
    bus_cycles: Vec<M68000BusCycle>,
}

/// Allocates an opcode decode table on the heap with every entry illegal.
fn new_decode_table() -> Box<[u32; DECODE_TABLE_SIZE]> {
    vec![S_ILLEGAL; DECODE_TABLE_SIZE]
        .into_boxed_slice()
        .try_into()
        .expect("decode table has DECODE_TABLE_SIZE entries")
}

impl Deref for M68000 {
    type Target = M68000RuntimeState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for M68000 {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl Default for M68000 {
    fn default() -> Self {
        Self::new(M68000_DEFAULT_CLOCK_HZ)
    }
}

impl M68000 {
    /// Creates a new 68000 core with the given input clock.
    pub fn new(clock_hz: u32) -> Self {
        let mut cpu = Self {
            clock_hz,
            last_cycles: 0,
            m_decode_table: new_decode_table(),
            state: M68000RuntimeState::default(),
            m_icount: 0,
            call_start_cycle: 0,
            call_budget: 0,
            #[cfg(feature = "verification")]
            instruction_start_cycle: 0,
            #[cfg(feature = "verification")]
            bus_cycles: Vec::new(),
        };
        cpu.init_decode_table();
        cpu.update_user_super();
        cpu
    }

    /// Loads an architectural test state and primes the prefetch queue.
    pub fn load_state(&mut self, state: M68000State) {
        self.state.m_da[..8].copy_from_slice(&state.data);
        self.state.m_da[8..15].copy_from_slice(&state.address);
        self.state.m_da[15] = state.usp;
        self.state.m_da[16] = state.ssp;
        self.state.m_sr = u32::from(state.sr) & (SR_SR | SR_CCR);
        self.update_user_super();
        self.prime_prefetch(state.pc, state.ir, state.irc);
        self.stopped = false;
    }

    /// Saves the public CPU state. Inside an instruction the program counter
    /// and the prefetch words show the progress of the running instruction.
    pub fn save_state(&self) -> M68000State {
        let mut data = [0; 8];
        let mut address = [0; 7];
        data.copy_from_slice(&self.state.m_da[..8]);
        address.copy_from_slice(&self.state.m_da[8..15]);
        M68000State {
            data,
            address,
            usp: self.state.m_da[15],
            ssp: self.state.m_da[16],
            pc: self.state.m_pc.wrapping_sub(2) & ADDRESS_MASK,
            sr: self.state.m_sr as u16,
            ir: self.state.m_ir as u16,
            irc: self.state.m_irc as u16,
        }
    }

    /// Clones the complete authoritative microcoded runtime state.
    pub fn capture_state(&self) -> M68000RuntimeState {
        self.state.clone()
    }

    /// Validates and replaces the complete microcoded runtime state.
    pub fn restore_state(
        &mut self,
        state: M68000RuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        save_state::restore_root(self, state, &())
    }

    /// Primes MAME's internal prefetch latches for a known instruction boundary.
    pub fn prime_prefetch(&mut self, pc: u32, ir: u16, irc: u16) {
        self.state.m_ipc = pc & ADDRESS_MASK;
        self.state.m_pc = pc.wrapping_add(2) & ADDRESS_MASK;
        self.state.m_au = pc.wrapping_add(4) & ADDRESS_MASK;
        self.state.m_ir = u32::from(ir);
        self.state.m_ird = u32::from(ir);
        self.state.m_irdi = u32::from(ir);
        self.state.m_irc = u32::from(irc);
        self.state.m_dbin = u32::from(irc);
        self.set_ftu_const();
        self.state.m_inst_state = self.m_decode_table[self.state.m_ird as usize];
        self.state.m_inst_substate = 0;
        self.state.m_next_state = 0;
        self.state.m_reset_vector_reads_remaining = 0;
    }

    /// Returns the cycle count consumed by the last `step` or `run_for` call,
    /// without the wait cycles that `step` drains after the instruction.
    pub const fn cycles_consumed(&self) -> u64 {
        self.last_cycles
    }

    /// Returns `true` when no instruction or exception is in progress.
    pub fn at_instruction_boundary(&self) -> bool {
        self.state.m_inst_substate == 0 && self.state.m_inst_state & 0xFFFF >= S_FIRST_INSTRUCTION
    }

    /// Returns the bus cycles of the running or last instruction since its
    /// last instruction boundary, stamped relative to the instruction start.
    #[cfg(feature = "verification")]
    pub fn bus_cycles(&self) -> &[M68000BusCycle] {
        &self.bus_cycles
    }

    fn init_decode_table(&mut self) {
        self.m_decode_table.fill(S_ILLEGAL);
        for &(value, mask, state) in PACKED_DECODE_TABLE {
            let mut cvalue = 0u16;
            loop {
                let opcode = value | cvalue;
                if self.m_decode_table[opcode as usize] == S_ILLEGAL {
                    self.m_decode_table[opcode as usize] = state;
                }
                cvalue = ((cvalue | mask).wrapping_add(1)) & !mask;
                if cvalue == 0 {
                    break;
                }
            }
        }
    }

    /// Returns `true` at an entry point. An entry point is the place where a
    /// new instruction or the reset sequence starts.
    fn at_entry_point(&self) -> bool {
        let state = self.state.m_inst_state & 0xFFFF;
        self.state.m_inst_substate == 0 && (state >= S_FIRST_INSTRUCTION || state == S_RESET)
    }

    /// Runs the core from its saved microstate with the given cycle budget
    /// until `limit` ends the call. Returns the consumed cycles, which exceed
    /// the budget by the overrun of the last bus cycle.
    fn execute(&mut self, bus: &mut impl Bus, budget: i32, limit: RunLimit) -> u64 {
        self.call_start_cycle = bus.current_cycle();
        self.call_budget = budget;
        self.m_icount = budget;
        let resumes = !self.at_entry_point() && self.state.m_inst_state & 0xFFFF != S_DOUBLE_FAULT;
        if resumes {
            self.charge_transfer_wait(bus);
        }
        let mut boundary_count = 0;
        let mut dispatch_count = 0;
        loop {
            // The core keeps the state in a 16-bit field: an interrupt dispatch
            // assigns (level << 24) | S_INTERRUPT and relies on truncation,
            // with the level carried separately in the 32-bit m_next_state.
            self.state.m_inst_state &= 0xFFFF;
            if self.state.m_inst_state == S_DOUBLE_FAULT {
                self.stopped = true;
                break;
            }
            if limit == RunLimit::Budget && self.m_icount <= 0 {
                break;
            }
            if self.at_entry_point() {
                let boundary = self.state.m_inst_state >= S_FIRST_INSTRUCTION;
                if boundary {
                    boundary_count += 1;
                    if limit == RunLimit::NextBoundary && (boundary_count == 2 || resumes) {
                        break;
                    }
                }
                let cycle = self.call_start_cycle + self.elapsed_cycles();
                bus.set_current_cycle(cycle);
                if (boundary_count > 1 || resumes)
                    && (bus.reset_pending() || bus.cpu_should_yield())
                {
                    break;
                }
                #[cfg(feature = "verification")]
                {
                    self.bus_cycles.clear();
                    self.instruction_start_cycle = cycle;
                }
                self.poll_interrupts(bus);
                if self.stopped {
                    if self.state.m_int_next_state == 0 {
                        break;
                    }
                    self.stopped = false;
                }
                self.charge_transfer_wait(bus);
                if boundary {
                    self.state.m_ipc = self.state.m_pc.wrapping_sub(2) & ADDRESS_MASK;
                    self.state.m_irdi = self.state.m_ird;
                }
                dispatch_count = 0;
            }
            dispatch_count += 1;
            if dispatch_count > MAX_DISPATCHES_BETWEEN_ENTRY_POINTS {
                break;
            }
            let state = self.state.m_inst_state;
            self.dispatch(bus, state);
            self.finish_dispatch();
        }
        let consumed = self.elapsed_cycles();
        bus.set_current_cycle(self.call_start_cycle + consumed);
        self.last_cycles = consumed;
        consumed
    }

    /// Ends a handler dispatch. It takes a bus error that the dispatch
    /// raised, and it turns an address error that the dispatch raised inside
    /// group 0 exception processing into a double fault.
    fn finish_dispatch(&mut self) {
        if self.state.m_post_run != PR_NONE {
            self.do_post_run();
        } else if self.state.m_inst_state == S_ADDRESS_ERROR
            && self.state.m_inst_substate == 0
            && self.state.m_base_ssw & SSW_CRITICAL != 0
        {
            self.state.m_inst_state = S_DOUBLE_FAULT;
        }
    }

    fn poll_interrupts(&mut self, bus: &mut impl Bus) {
        let level = bus.m68000_interrupt_level().min(7) as u32;
        if self.state.m_int_level != level {
            if self.state.m_int_level != 7 && level == 7 {
                self.state.m_nmi_pending = 1;
            }
            self.state.m_int_level = level;
            self.update_interrupt();
        }
    }

    fn read_program(&mut self, bus: &mut impl Bus, address: u32, mem_mask: u32) -> u32 {
        let cycle_kind = if self.state.m_inst_state == S_RESET
            && self.state.m_reset_vector_reads_remaining > 0
        {
            self.state.m_reset_vector_reads_remaining -= 1;
            M68000CycleKind::ResetVector
        } else {
            M68000CycleKind::Normal
        };
        self.read_space(bus, address, mem_mask, SSW_PROGRAM, cycle_kind, *b"r-p-")
    }

    fn read_data(&mut self, bus: &mut impl Bus, address: u32, mem_mask: u32) -> u32 {
        self.read_space(
            bus,
            address,
            mem_mask,
            SSW_DATA,
            M68000CycleKind::Normal,
            *b"r-d-",
        )
    }

    fn read_cpu(&mut self, bus: &mut impl Bus, address: u32, mem_mask: u32) -> u32 {
        let access = M68000BusAccess {
            address: address & ADDRESS_MASK,
            size: M68000AccessSize::Byte,
            function_code: M68000FunctionCode::CpuSpace,
            cycle_kind: M68000CycleKind::Normal,
        };
        self.publish_transfer_cycle(bus);
        let vector = match bus.m68000_read(access) {
            Ok(value) => value & 0xFF,
            Err(M68000BusError) => SPURIOUS_INTERRUPT_VECTOR,
        };
        self.record_bus_cycle(M68000BusCycle {
            cycle: 0,
            direction: M68000BusDirection::Read,
            size: M68000BusSize::Byte,
            address,
            data: vector,
            function_code: M68000FunctionCode::CpuSpace.bits(),
            status: *b"r-c-",
        });
        self.charge_transfer_wait(bus);
        if mem_mask == 0xFF00 {
            u32::from(vector) << 8
        } else {
            u32::from(vector)
        }
    }

    fn read_space(
        &mut self,
        bus: &mut impl Bus,
        address: u32,
        mem_mask: u32,
        space: u32,
        cycle_kind: M68000CycleKind,
        status: [u8; 4],
    ) -> u32 {
        let address = address & ADDRESS_MASK;
        let function_code = self.function_code(space);
        let (size, access_address) = match mem_mask {
            0xFFFF => (M68000AccessSize::Word, address),
            0xFF00 => (M68000AccessSize::Byte, address),
            _ => (M68000AccessSize::Byte, address | 1),
        };
        let access = M68000BusAccess {
            address: access_address,
            size,
            function_code,
            cycle_kind,
        };
        self.publish_transfer_cycle(bus);
        let value = match bus.m68000_read(access) {
            Ok(value) => value,
            Err(M68000BusError) => {
                self.charge_transfer_wait(bus);
                if !self.address_error_pending(mem_mask) {
                    self.abort_access(PR_BERR);
                }
                return 0;
            }
        };
        let cycle_data = match mem_mask {
            0xFFFF => value,
            _ => value & 0xFF,
        };
        self.record_bus_cycle(M68000BusCycle {
            cycle: 0,
            direction: M68000BusDirection::Read,
            size,
            address: access_address,
            data: cycle_data,
            function_code: function_code.bits(),
            status,
        });
        self.charge_transfer_wait(bus);
        match mem_mask {
            0xFFFF => u32::from(value),
            0xFF00 => u32::from(value & 0xFF) << 8,
            _ => u32::from(value & 0xFF),
        }
    }

    fn write_data(&mut self, bus: &mut impl Bus, address: u32, data: u32, mem_mask: u32) {
        self.write_space(bus, address, data, mem_mask);
    }

    fn write_tas_data(&mut self, bus: &mut impl Bus, address: u32, data: u32) {
        let address = address & ADDRESS_MASK;
        let value = if address & 1 == 0 {
            ((data >> 8) & 0xFF) as u16
        } else {
            (data & 0xFF) as u16
        };
        let function_code = self.function_code(SSW_DATA);
        let access = M68000BusAccess {
            address,
            size: M68000AccessSize::Byte,
            function_code,
            cycle_kind: M68000CycleKind::Normal,
        };
        self.publish_transfer_cycle(bus);
        if bus.m68000_write(access, value).is_err() {
            self.charge_transfer_wait(bus);
            self.abort_access(PR_BERR);
            return;
        }
        self.record_bus_cycle(M68000BusCycle {
            cycle: 0,
            direction: M68000BusDirection::Write,
            size: M68000BusSize::Byte,
            address,
            data: value,
            function_code: function_code.bits(),
            status: *b"-wd-",
        });
        self.charge_transfer_wait(bus);
    }

    fn write_space(&mut self, bus: &mut impl Bus, address: u32, data: u32, mem_mask: u32) {
        let address = address & ADDRESS_MASK;
        let function_code = self.function_code(SSW_DATA);
        let (size, access_address, value) = match mem_mask {
            0xFFFF => (M68000AccessSize::Word, address, data as u16),
            0xFF00 => (M68000AccessSize::Byte, address, ((data >> 8) & 0xFF) as u16),
            _ => (M68000AccessSize::Byte, address | 1, (data & 0xFF) as u16),
        };
        let access = M68000BusAccess {
            address: access_address,
            size,
            function_code,
            cycle_kind: M68000CycleKind::Normal,
        };
        self.publish_transfer_cycle(bus);
        if bus.m68000_write(access, value).is_err() {
            self.charge_transfer_wait(bus);
            if !self.address_error_pending(mem_mask) {
                self.abort_access(PR_BERR);
            }
            return;
        }
        self.record_bus_cycle(M68000BusCycle {
            cycle: 0,
            direction: M68000BusDirection::Write,
            size,
            address: access_address,
            data: value,
            function_code: function_code.bits(),
            status: *b"-wd-",
        });
        self.charge_transfer_wait(bus);
    }

    /// Elapsed cycles of the running run call, clamped at zero.
    fn elapsed_cycles(&self) -> u64 {
        (i64::from(self.call_budget) - i64::from(self.m_icount)).max(0) as u64
    }

    /// Sets the bus cycle to the start of the bus transfer that follows.
    fn publish_transfer_cycle(&self, bus: &mut impl Bus) {
        bus.set_current_cycle(self.call_start_cycle + self.elapsed_cycles());
    }

    /// Drains the pending wait cycles of the bus and stretches the running
    /// instruction by them. A negative wait counts as zero.
    fn charge_transfer_wait(&mut self, bus: &mut impl Bus) {
        let wait = bus.drain_wait_cycles().clamp(0, i64::from(i32::MAX)) as i32;
        self.m_icount = self.m_icount.saturating_sub(wait);
    }

    /// Records a bus cycle stamped relative to the instruction start.
    #[cfg(feature = "verification")]
    fn record_bus_cycle(&mut self, mut cycle: M68000BusCycle) {
        let now = self.call_start_cycle + self.elapsed_cycles();
        cycle.cycle = now.saturating_sub(self.instruction_start_cycle) as u32;
        cycle.address &= ADDRESS_MASK;
        self.bus_cycles.push(cycle);
    }

    #[cfg(not(feature = "verification"))]
    fn record_bus_cycle(&mut self, _cycle: M68000BusCycle) {}

    fn function_code(&self, space: u32) -> M68000FunctionCode {
        match space & 3 {
            SSW_PROGRAM => {
                if self.state.m_sr & SR_S != 0 {
                    M68000FunctionCode::SupervisorProgram
                } else {
                    M68000FunctionCode::UserProgram
                }
            }
            SSW_CPU => M68000FunctionCode::CpuSpace,
            _ => {
                if self.state.m_sr & SR_S != 0 {
                    M68000FunctionCode::SupervisorData
                } else {
                    M68000FunctionCode::UserData
                }
            }
        }
    }

    /// Returns `true` if the current word access targets an odd address, so
    /// the generated address-error guard fires right after the access. A bus
    /// fault on such a doomed access is discarded: the CPU-generated address
    /// error takes precedence.
    fn address_error_pending(&self, mem_mask: u32) -> bool {
        mem_mask == 0xFFFF && self.state.m_aob & 1 != 0
    }

    fn abort_access(&mut self, reason: u32) {
        self.state.m_post_run = reason;
        self.state.m_post_run_cycles = self.m_icount;
        self.m_icount = 0;
    }

    fn do_post_run(&mut self) {
        self.m_icount = self.state.m_post_run_cycles;
        self.state.m_post_run_cycles = 0;
        if self.state.m_post_run == PR_BERR {
            self.state.m_inst_state = if self.state.m_base_ssw & SSW_CRITICAL != 0 {
                S_DOUBLE_FAULT
            } else {
                S_BUS_ERROR
            };
            self.state.m_inst_substate = 0;
            self.m_icount -= 10;
        }
        self.state.m_post_run = PR_NONE;
    }

    fn start_interrupt_vector_lookup(&mut self) {
        let level = self.state.m_next_state >> 24;
        if level == 7 {
            self.state.m_nmi_pending = 0;
            self.update_interrupt();
        }
    }

    fn end_interrupt_vector_lookup(&mut self) {
        self.state.m_int_vector = (self.state.m_edb & 0xFF) << 2;
        self.state.m_int_next_state = 0;
    }

    fn update_user_super(&mut self) {
        self.state.m_sp = if self.state.m_sr & SR_S != 0 { 16 } else { 15 };
    }

    fn update_interrupt(&mut self) {
        if self.state.m_nmi_pending != 0 {
            self.state.m_int_next_state = (7 << 24) | S_INTERRUPT;
        } else if self.state.m_int_level > ((self.state.m_sr >> 8) & 7) {
            self.state.m_int_next_state = (self.state.m_int_level << 24) | S_INTERRUPT;
        } else {
            self.state.m_int_next_state = 0;
        }
    }

    fn step_movem(&mut self) {
        let mut register = self.state.m_movemr.trailing_zeros() as usize;
        if register > 15 {
            register = 0;
        }
        self.state.m_movems = self.map_sp(register as u32);
        self.state.m_movemr &= !(1u32 << register);
    }

    fn step_movem_predec(&mut self) {
        let mut register = self.state.m_movemr.trailing_zeros() as usize;
        if register > 15 {
            register = 0;
        }
        self.state.m_movems = self.map_sp((register ^ 0x0F) as u32);
        self.state.m_movemr &= !(1u32 << register);
    }

    fn map_sp(&self, register: u32) -> usize {
        if register == 15 {
            self.state.m_sp
        } else {
            register as usize
        }
    }

    fn set_ftu_const(&mut self) {
        match self.state.m_ird >> 12 {
            0x4 => self.state.m_ftu = 0x80,
            0x5 | 0xE => {
                self.state.m_ftu = (self.state.m_ird >> 9) & 7;
                if self.state.m_ftu == 0 {
                    self.state.m_ftu = 8;
                }
            }
            0x6 | 0x7 => self.state.m_ftu = s8(self.state.m_ird),
            0x8 | 0xC => self.state.m_ftu = 0x0F,
            _ => self.state.m_ftu = 0,
        }
    }

    fn debugger_exception_hook(&mut self, _vector: u32) {}

    /// Parks the CPU when the STOP microcode re-dispatches to itself.
    ///
    /// The STOP microstate ends with `m_inst_state = m_next_state` when an
    /// interrupt or trace is pending and with the STOP decode entry otherwise.
    /// Only the latter is the idle self-loop that may sleep; parking on the
    /// wake pass would leave the CPU stopped after the interrupt dispatched.
    fn debugger_wait_hook(&mut self) {
        if self.state.m_next_state == 0 {
            self.stopped = true;
        }
    }

    fn cmpild_instr_callback(&mut self, _bus: &mut impl Bus, _register: usize, _value: u32) {}

    fn rte_instr_callback(&mut self, _bus: &mut impl Bus, _asserted: bool) {}

    fn alu_add(&mut self, a: u32, b: u32) {
        let a = a & 0xFFFF;
        let b = b & 0xFFFF;
        let r = b.wrapping_add(a);
        self.state.m_isr = 0;
        if r & 0xFFFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x10000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & a & !r) | ((!b) & (!a) & r)) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_add8(&mut self, a: u32, b: u32) {
        let a = a & 0xFF;
        let b = b & 0xFF;
        let r = b.wrapping_add(a);
        self.state.m_isr = 0;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x100 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & a & !r) | ((!b) & (!a) & r)) & 0x80 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_addc(&mut self, a: u32, b: u32) {
        let a = a & 0xFFFF;
        let b = b & 0xFFFF;
        let r = b
            .wrapping_add(a)
            .wrapping_add(u32::from(self.state.m_isr & SR_C != 0));
        self.state.m_isr = 0;
        if r & 0xFFFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x10000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & a & !r) | ((!b) & (!a) & r)) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_addx(&mut self, a: u32, b: u32) {
        let a = a & 0xFFFF;
        let b = b & 0xFFFF;
        let r = b
            .wrapping_add(a)
            .wrapping_add(u32::from(self.state.m_sr & SR_X != 0));
        self.state.m_isr = 0;
        if r & 0xFFFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x10000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & a & !r) | ((!b) & (!a) & r)) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_addx8(&mut self, a: u32, b: u32) {
        let a = a & 0xFF;
        let b = b & 0xFF;
        let r = b
            .wrapping_add(a)
            .wrapping_add(u32::from(self.state.m_sr & SR_X != 0));
        self.state.m_isr = 0;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x100 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & a & !r) | ((!b) & (!a) & r)) & 0x80 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_and(&mut self, a: u32, b: u32) {
        let r = (b & a) & 0xFFFF;
        self.state.m_isr = self.state.m_sr & SR_X;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_andx(&mut self, a: u32, b: u32) {
        self.alu_and(a, b);
        self.state.m_isr =
            (self.state.m_isr & !SR_C) | if self.state.m_sr & SR_X != 0 { SR_C } else { 0 };
    }

    fn alu_and8(&mut self, a: u32, b: u32) {
        let r = (b & a) & 0xFFFF;
        self.state.m_isr = self.state.m_sr & SR_X;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_and8x(&mut self, a: u32, b: u32) {
        self.alu_and8(a, b);
        self.state.m_isr =
            (self.state.m_isr & !SR_C) | if self.state.m_sr & SR_X != 0 { SR_C } else { 0 };
    }

    fn alu_or(&mut self, a: u32, b: u32) {
        let r = (b | a) & 0xFFFF;
        self.state.m_isr = self.state.m_sr & SR_X;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_or8(&mut self, a: u32, b: u32) {
        let r = (b | a) & 0xFF;
        self.state.m_isr = self.state.m_sr & SR_X;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_eor(&mut self, a: u32, b: u32) {
        self.alu_or(a ^ b, 0);
    }

    fn alu_eor8(&mut self, a: u32, b: u32) {
        self.alu_or8(a ^ b, 0);
    }

    fn alu_ext(&mut self, a: u32) {
        let r = s8(a) & 0xFFFF;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_not(&mut self, a: u32) {
        self.alu_and(!a, 0xFFFF);
    }

    fn alu_not8(&mut self, a: u32) {
        self.alu_and8(!a, 0xFF);
    }

    fn alu_sub(&mut self, a: u32, b: u32) {
        let a = a & 0xFFFF;
        let b = b & 0xFFFF;
        let r = b.wrapping_sub(a);
        self.state.m_isr = 0;
        if r & 0xFFFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x10000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & !a & !r) | ((!b) & a & r)) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_sub8(&mut self, a: u32, b: u32) {
        let a = a & 0xFF;
        let b = b & 0xFF;
        let r = b.wrapping_sub(a);
        self.state.m_isr = 0;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x100 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & !a & !r) | ((!b) & a & r)) & 0x80 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_subc(&mut self, a: u32, b: u32) {
        let a = a & 0xFFFF;
        let b = b & 0xFFFF;
        let r = b
            .wrapping_sub(a)
            .wrapping_sub(u32::from(self.state.m_isr & SR_C != 0));
        self.state.m_isr = 0;
        if r & 0xFFFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x10000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & !a & !r) | ((!b) & a & r)) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_subx(&mut self, a: u32, b: u32) {
        let a = a & 0xFFFF;
        let b = b & 0xFFFF;
        let r = b
            .wrapping_sub(a)
            .wrapping_sub(u32::from(self.state.m_sr & SR_X != 0));
        self.state.m_isr = 0;
        if r & 0xFFFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x10000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & !a & !r) | ((!b) & a & r)) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_subx8(&mut self, a: u32, b: u32) {
        let a = a & 0xFF;
        let b = b & 0xFF;
        let r = b
            .wrapping_sub(a)
            .wrapping_sub(u32::from(self.state.m_sr & SR_X != 0));
        self.state.m_isr = 0;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x100 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if ((b & !a & !r) | ((!b) & a & r)) & 0x80 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_abcd8(&mut self, a: u32, b: u32) {
        let a = a & 0xFF;
        let b = b & 0xFF;
        let carry = u32::from(self.state.m_sr & SR_X != 0);
        let half = (b & 0x0F).wrapping_add(a & 0x0F).wrapping_add(carry);
        let low_correction = half > 9;
        let r1 = b.wrapping_add(a).wrapping_add(carry);
        let mut r = r1.wrapping_add(if low_correction { 6 } else { 0 });
        if r > 0x9F {
            r = r.wrapping_add(0x60);
        }
        self.state.m_isr = 0;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x300 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x80 != 0 && r1 & 0x80 == 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_sbcd8(&mut self, a: u32, b: u32) {
        let a = a & 0xFF;
        let b = b & 0xFF;
        let carry = u32::from(self.state.m_sr & SR_X != 0);
        let half = (b & 0x0F).wrapping_sub(a & 0x0F).wrapping_sub(carry);
        let low_correction = half & 0x10 != 0;
        let r1 = b.wrapping_sub(a).wrapping_sub(carry);
        let mut r = r1.wrapping_sub(if low_correction { 6 } else { 0 });
        if r1 & 0x100 != 0 {
            r = r.wrapping_sub(0x60);
        }
        self.state.m_isr = 0;
        if r & 0xFF == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0x300 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x80 == 0 && r1 & 0x80 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_sla0(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = (a << 17) | (self.state.m_alue << 1);
        self.state.m_isr = self.state.m_sr & SR_X;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if a & 0x8000 != 0 {
            self.state.m_isr |= SR_C;
        }
        self.state.m_alue = r & 0xFFFF;
        self.state.m_aluo = (r >> 16) & 0xFFFF;
    }

    fn alu_sla1(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = (a << 17) | (self.state.m_alue << 1) | 1;
        self.state.m_isr = self.state.m_sr & SR_X;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if a & 0x8000 != 0 {
            self.state.m_isr |= SR_C;
        }
        self.state.m_alue = r & 0xFFFF;
        self.state.m_aluo = (r >> 16) & 0xFFFF;
    }

    fn alu_over(&mut self, a: u32) {
        self.state.m_isr = SR_V | SR_N;
        self.state.m_aluo = s8(a) & 0xFFFF;
    }

    fn alu_asl(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = (a << 1) & 0xFFFF;
        self.state.m_isr = self.state.m_sr & SR_V;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if a & 0x8000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if (r ^ a) & 0x8000 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_asl8(&mut self, a: u32) {
        let a = a & 0xFF;
        let r = (a << 1) & 0xFF;
        self.state.m_isr = self.state.m_sr & SR_V;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if a & 0x80 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if (r ^ a) & 0x80 != 0 {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_asl32(&mut self, a: u32) {
        let old_high = self.state.m_alue & 0xFFFF;
        let r = (old_high << 17) | ((a & 0xFFFF) << 1);
        self.state.m_isr = self.state.m_sr & SR_V;
        self.finish_shift32(
            r,
            old_high & 0x8000 != 0,
            ((r >> 16) ^ old_high) & 0x8000 != 0,
            true,
        );
    }

    fn alu_asr(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let mut r = a >> 1;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if a & 0x8000 != 0 {
            r |= 0x8000;
            self.state.m_isr |= SR_N;
        }
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_asr8(&mut self, a: u32) {
        let a = a & 0xFF;
        let mut r = a >> 1;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if a & 0x80 != 0 {
            r |= 0x80;
            self.state.m_isr |= SR_N;
        }
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_asr32(&mut self, a: u32) {
        let high = self.state.m_alue & 0xFFFF;
        let mut r = (high << 15) | ((a & 0xFFFF) >> 1);
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if high & 0x8000 != 0 {
            r |= 0x8000_0000;
            self.state.m_isr |= SR_N;
        }
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn alu_lsl(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = (a << 1) & 0xFFFF;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if a & 0x8000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_lsl8(&mut self, a: u32) {
        let a = a & 0xFF;
        let r = (a << 1) & 0xFF;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if a & 0x80 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_lsl32(&mut self, a: u32) {
        let old_high = self.state.m_alue & 0xFFFF;
        let r = (old_high << 17) | ((a & 0xFFFF) << 1);
        self.finish_shift32(r, old_high & 0x8000 != 0, false, false);
    }

    fn alu_lsr(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = a >> 1;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_lsr8(&mut self, a: u32) {
        let a = a & 0xFF;
        let r = a >> 1;
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_lsr32(&mut self, a: u32) {
        let r = ((self.state.m_alue & 0xFFFF) << 15) | ((a & 0xFFFF) >> 1);
        self.state.m_isr = 0;
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn alu_rol(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let mut r = (a << 1) & 0xFFFF;
        self.state.m_isr = 0;
        if a & 0x8000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
            r |= 1;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_rol8(&mut self, a: u32) {
        let a = a & 0xFF;
        let mut r = (a << 1) & 0xFF;
        self.state.m_isr = 0;
        if a & 0x80 != 0 {
            self.state.m_isr |= SR_X | SR_C;
            r |= 1;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_rol32(&mut self, a: u32) {
        let high = self.state.m_alue & 0xFFFF;
        let mut r = (high << 17) | ((a & 0xFFFF) << 1);
        self.state.m_isr = 0;
        if high & 0x8000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
            r |= 1;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn alu_ror(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let mut r = a >> 1;
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C | SR_N;
            r |= 0x8000;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_ror8(&mut self, a: u32) {
        let a = a & 0xFF;
        let mut r = a >> 1;
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C | SR_N;
            r |= 0x80;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_ror32(&mut self, a: u32) {
        let mut r = ((self.state.m_alue & 0xFFFF) << 15) | ((a & 0xFFFF) >> 1);
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C | SR_N;
            r |= 0x8000_0000;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn alu_roxl(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = ((a << 1) | u32::from(self.state.m_sr & SR_X != 0)) & 0xFFFF;
        self.state.m_isr = 0;
        if a & 0x8000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_roxl8(&mut self, a: u32) {
        let a = a & 0xFF;
        let r = ((a << 1) | u32::from(self.state.m_sr & SR_X != 0)) & 0xFF;
        self.state.m_isr = 0;
        if a & 0x80 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_roxl32(&mut self, a: u32) {
        let high = self.state.m_alue & 0xFFFF;
        let r = (high << 17) | ((a & 0xFFFF) << 1) | u32::from(self.state.m_sr & SR_X != 0);
        self.state.m_isr = 0;
        if high & 0x8000 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn alu_roxr(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = (a >> 1)
            | if self.state.m_sr & SR_X != 0 {
                0x8000
            } else {
                0
            };
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x8000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_roxr8(&mut self, a: u32) {
        let a = a & 0xFF;
        let r = (a >> 1) | if self.state.m_sr & SR_X != 0 { 0x80 } else { 0 };
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x80 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
    }

    fn alu_roxr32(&mut self, a: u32) {
        let a = a & 0xFFFF;
        let r = ((self.state.m_alue & 0xFFFF) << 15)
            | (a >> 1)
            | if self.state.m_sr & SR_X != 0 {
                0x8000_0000
            } else {
                0
            };
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X | SR_C;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn alu_roxr32ms(&mut self, a: u32) {
        let carry_in = ((self.state.m_isr & (SR_N | SR_V)) == SR_N)
            || ((self.state.m_isr & (SR_N | SR_V)) == SR_V);
        let r = ((a & 0xFFFF) << 15)
            | ((self.state.m_alue & 0xFFFF) >> 1)
            | if carry_in { 0x8000_0000 } else { 0 };
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0xFFFF_0000 == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = (r >> 16) & 0xFFFF;
        self.state.m_alue = r & 0xFFFF;
    }

    fn alu_roxr32mu(&mut self, a: u32) {
        let r = ((a & 0xFFFF) << 15)
            | ((self.state.m_alue & 0xFFFF) >> 1)
            | if self.state.m_isr & SR_C != 0 {
                0x8000_0000
            } else {
                0
            };
        self.state.m_isr = 0;
        if a & 1 != 0 {
            self.state.m_isr |= SR_X;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if r & 0xFFFF_0000 == 0 {
            self.state.m_isr |= SR_Z;
        }
        self.state.m_aluo = (r >> 16) & 0xFFFF;
        self.state.m_alue = r & 0xFFFF;
    }

    fn finish_shift32(&mut self, r: u32, carry: bool, overflow: bool, preserve_v: bool) {
        self.state.m_isr = if preserve_v {
            self.state.m_sr & SR_V
        } else {
            0
        };
        if r == 0 {
            self.state.m_isr |= SR_Z;
        }
        if r & 0x8000_0000 != 0 {
            self.state.m_isr |= SR_N;
        }
        if carry {
            self.state.m_isr |= SR_X | SR_C;
        }
        if overflow {
            self.state.m_isr |= SR_V;
        }
        self.state.m_aluo = r & 0xFFFF;
        self.state.m_alue = (r >> 16) & 0xFFFF;
    }

    fn sr_z(&mut self) {
        self.state.m_sr = (self.state.m_sr & !SR_Z) | (self.state.m_isr & SR_Z);
    }

    fn sr_nz_u(&mut self) {
        self.state.m_sr =
            (self.state.m_sr & !SR_N & (self.state.m_isr | !SR_Z)) | (self.state.m_isr & SR_N);
    }

    fn sr_nzvc(&mut self) {
        self.state.m_sr = (self.state.m_sr & !(SR_N | SR_Z | SR_V | SR_C))
            | (self.state.m_isr & (SR_N | SR_Z | SR_V | SR_C));
    }

    fn sr_nzvc_u(&mut self) {
        self.state.m_sr = (self.state.m_sr & !(SR_N | SR_V | SR_C) & (self.state.m_isr | !SR_Z))
            | (self.state.m_isr & (SR_N | SR_V | SR_C));
    }

    fn sr_xnzvc(&mut self) {
        self.state.m_sr = (self.state.m_sr & !(SR_X | SR_N | SR_Z | SR_V | SR_C))
            | (self.state.m_isr & (SR_X | SR_N | SR_Z | SR_V | SR_C));
    }

    fn sr_xnzvc_u(&mut self) {
        self.state.m_sr =
            (self.state.m_sr & !(SR_X | SR_N | SR_V | SR_C) & (self.state.m_isr | !SR_Z))
                | (self.state.m_isr & (SR_X | SR_N | SR_V | SR_C));
    }
}

impl CpuM68000 for M68000 {
    /// Runs until `cycles_to_run` cycles are consumed and stops right after
    /// the bus cycle that reaches them, also inside an instruction. The next
    /// call resumes there. A stopped CPU without a pending interrupt ends the
    /// call and leaves the pending wait cycles in the bus.
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl Bus) -> u64 {
        let budget = cycles_to_run.min(RUN_BUDGET as u64) as i32;
        self.execute(bus, budget, RunLimit::Budget)
    }

    /// Runs to the next instruction boundary. From a boundary it executes one
    /// whole instruction, and inside an instruction it finishes it. From the
    /// reset entry it runs the reset sequence and the first instruction.
    fn step(&mut self, bus: &mut impl Bus) -> u64 {
        let start_cycle = bus.current_cycle();
        let mut cycles = self.execute(bus, RUN_BUDGET, RunLimit::NextBoundary);
        if cycles != 0 {
            cycles = cycles.saturating_add(bus.drain_wait_cycles().max(0) as u64);
        }
        bus.set_current_cycle(start_cycle + cycles);
        cycles
    }

    fn reset(&mut self) {
        self.state.m_inst_state = S_RESET;
        self.state.m_inst_substate = 0;
        self.state.m_post_run = PR_NONE;
        self.state.m_post_run_cycles = 0;
        self.state.m_reset_vector_reads_remaining = RESET_VECTOR_READ_COUNT;
        self.stopped = false;
        self.update_user_super();
    }

    fn halted(&self) -> bool {
        self.stopped
    }

    fn clock_hz(&self) -> u32 {
        self.clock_hz
    }

    fn set_clock_hz(&mut self, clock_hz: u32) {
        self.clock_hz = clock_hz;
    }

    /// Returns the address of the instruction that started last. Inside an
    /// instruction this is the address of the running instruction.
    fn pc(&self) -> u32 {
        self.state.m_ipc & ADDRESS_MASK
    }

    fn set_pc(&mut self, value: u32) {
        self.state.m_ipc = value & ADDRESS_MASK;
    }

    fn d(&self, index: usize) -> u32 {
        self.state.m_da[index]
    }

    fn set_d(&mut self, index: usize, value: u32) {
        self.state.m_da[index] = value;
    }

    fn a(&self, index: usize) -> u32 {
        if index == 7 {
            self.state.m_da[self.state.m_sp]
        } else {
            self.state.m_da[8 + index]
        }
    }

    fn set_a(&mut self, index: usize, value: u32) {
        if index == 7 {
            self.state.m_da[self.state.m_sp] = value;
        } else {
            self.state.m_da[8 + index] = value;
        }
    }

    fn usp(&self) -> u32 {
        self.state.m_da[15]
    }

    fn set_usp(&mut self, value: u32) {
        self.state.m_da[15] = value;
    }

    fn ssp(&self) -> u32 {
        self.state.m_da[16]
    }

    fn set_ssp(&mut self, value: u32) {
        self.state.m_da[16] = value;
    }

    fn sr(&self) -> u16 {
        self.state.m_sr as u16
    }

    fn set_sr(&mut self, value: u16) {
        self.state.m_sr = u32::from(value) & (SR_SR | SR_CCR);
        self.update_user_super();
        self.update_interrupt();
    }
}

impl save_state::AfterRestore for M68000 {
    fn after_restore(&mut self) {
        self.last_cycles = 0;
        self.m_icount = 0;
        self.call_start_cycle = 0;
        self.call_budget = 0;
        #[cfg(feature = "verification")]
        {
            self.instruction_start_cycle = 0;
            self.bus_cycles.clear();
        }
    }
}

impl save_state::RestoreTarget for M68000 {
    type State = M68000RuntimeState;
    type ValidationContext = ();

    fn replace_state(&mut self, state: Self::State) {
        self.state = state;
    }
}

#[inline]
fn merge_16_32(high: u32, low: u32) -> u32 {
    ((high & 0xFFFF) << 16) | (low & 0xFFFF)
}

#[inline]
fn high16(value: u32) -> u32 {
    (value >> 16) & 0xFFFF
}

#[inline]
fn ext32(value: u32) -> u32 {
    s16(value)
}

#[inline]
fn set_16h(register: &mut u32, value: u32) {
    *register = (*register & 0x0000_FFFF) | ((value & 0xFFFF) << 16);
}

#[inline]
fn set_16l(register: &mut u32, value: u32) {
    *register = (*register & 0xFFFF_0000) | (value & 0xFFFF);
}

#[inline]
fn set_8(register: &mut u32, value: u32) {
    *register = (*register & 0xFFFF_FF00) | (value & 0xFF);
}

#[inline]
fn set_8h(register: &mut u32, value: u32) {
    *register = (*register & 0x00FF) | ((value & 0xFF) << 8);
}

#[inline]
fn set_8xl(register: &mut u32, value: u32) {
    *register = (value & 0x00FF) | ((value & 0x00FF) << 8);
}

#[inline]
fn set_8xh(register: &mut u32, value: u32) {
    *register = (value & 0xFF00) | ((value & 0xFF00) >> 8);
}

#[inline]
fn s8(value: u32) -> u32 {
    (value as u8 as i8 as i32) as u32
}

#[inline]
fn s16(value: u32) -> u32 {
    (value as u16 as i16 as i32) as u32
}

#[cfg(test)]
mod savestate_tests {
    use super::*;

    #[test]
    fn invalid_runtime_state_is_rejected_transactionally() {
        let mut cpu = M68000::default();
        let before = cpu.capture_state();
        let mut invalid = before.clone();
        invalid.m_int_level = 8;

        assert!(cpu.restore_state(invalid).is_err());
        assert_eq!(cpu.capture_state(), before);
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use super::*;

    /// Address of the first instruction of each case.
    const PROGRAM_BASE: u32 = 0x1000;
    /// Lowest address at which the test bus answers with a bus error.
    const FAULT_BASE: u32 = 0x00F0_0000;

    /// Flat RAM bus that logs every transfer and faults at `FAULT_BASE` and above.
    struct LogBus {
        memory: Vec<u8>,
        log: Vec<(bool, M68000BusAccess, u16)>,
        interrupt_level: u8,
    }

    impl Bus for LogBus {
        fn read_byte(&mut self, address: u32) -> u8 {
            self.memory[(address & 0xFFFF) as usize]
        }

        fn write_byte(&mut self, address: u32, value: u8) {
            self.memory[(address & 0xFFFF) as usize] = value;
        }

        fn io_read_byte(&mut self, _port: u16) -> u8 {
            0
        }

        fn io_write_byte(&mut self, _port: u16, _value: u8) {}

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

        fn m68000_interrupt_level(&self) -> u8 {
            self.interrupt_level
        }

        fn m68000_acknowledge_interrupt(&mut self, level: u8) -> u8 {
            0x18 + level
        }

        fn m68000_read(&mut self, access: M68000BusAccess) -> Result<u16, M68000BusError> {
            if access.address >= FAULT_BASE {
                return Err(M68000BusError);
            }
            let value = if access.function_code == M68000FunctionCode::CpuSpace {
                u16::from(self.m68000_acknowledge_interrupt(((access.address >> 1) & 7) as u8))
            } else if access.size == M68000AccessSize::Byte {
                u16::from(self.read_byte(access.address))
            } else {
                u16::from_be_bytes([
                    self.read_byte(access.address),
                    self.read_byte(access.address + 1),
                ])
            };
            self.log.push((false, access, value));
            Ok(value)
        }

        fn m68000_write(
            &mut self,
            access: M68000BusAccess,
            value: u16,
        ) -> Result<(), M68000BusError> {
            self.log.push((true, access, value));
            if access.size == M68000AccessSize::Byte {
                self.write_byte(access.address, value as u8);
            } else {
                let [high, low] = value.to_be_bytes();
                self.write_byte(access.address, high);
                self.write_byte(access.address + 1, low);
            }
            Ok(())
        }

        fn current_cycle(&self) -> u64 {
            0
        }

        fn set_current_cycle(&mut self, _cycle: u64) {}
    }

    /// Builds a CPU and a bus that hold `program` at `PROGRAM_BASE`.
    fn setup(program: &[u16], status_register: u16, interrupt_level: u8) -> (M68000, LogBus) {
        let mut bus = LogBus {
            memory: vec![0; 0x10000],
            log: Vec::new(),
            interrupt_level,
        };
        for (vector, handler) in [(2, 0x3000), (0x18 + 3, 0x3100), (32, 0x3200)] {
            bus.memory[vector * 4..vector * 4 + 4].copy_from_slice(&u32::to_be_bytes(handler));
        }
        for (index, word) in program.iter().enumerate() {
            let address = PROGRAM_BASE as usize + 2 * index;
            bus.memory[address..address + 2].copy_from_slice(&word.to_be_bytes());
        }
        let mut cpu = M68000::default();
        cpu.load_state(M68000State {
            data: [0x0012_3456, 7, 2, 3, 4, 5, 6, 7],
            address: [0x2000, 0x2100, 0x2200, 0, 0, 0, 0],
            usp: 0x7000,
            ssp: 0x8000,
            pc: PROGRAM_BASE,
            sr: status_register,
            ir: program[0],
            irc: program.get(1).copied().unwrap_or(0x4E71),
        });
        (cpu, bus)
    }

    /// Runs one instruction with a budget of one cycle before each dispatch.
    /// Returns the consumed cycles and the number of resumed dispatches.
    fn run_one_instruction_cut(cpu: &mut M68000, bus: &mut LogBus) -> (u64, usize) {
        cpu.poll_interrupts(bus);
        let mut consumed = 0;
        let mut resumes = 0;
        let mut boundary_count = 0;
        for _ in 0..MAX_DISPATCHES_BETWEEN_ENTRY_POINTS {
            cpu.state.m_inst_state &= 0xFFFF;
            if cpu.state.m_inst_state >= S_FIRST_INSTRUCTION && cpu.state.m_inst_substate == 0 {
                boundary_count += 1;
                if boundary_count == 2 {
                    break;
                }
                cpu.state.m_ipc = cpu.state.m_pc.wrapping_sub(2) & ADDRESS_MASK;
                cpu.state.m_irdi = cpu.state.m_ird;
            }
            if cpu.state.m_inst_substate != 0 {
                resumes += 1;
            }
            cpu.m_icount = 1;
            let state = cpu.state.m_inst_state;
            cpu.dispatch(bus, state);
            cpu.finish_dispatch();
            consumed += (1 - cpu.m_icount) as u64;
        }
        (consumed, resumes)
    }

    #[test]
    fn handler_resumed_after_every_bus_cycle_matches_whole_run() {
        let cases: [(&str, &[u16], u16, u8); 7] = [
            ("movem store", &[0x48E7, 0xF0C0], 0x2700, 0),
            ("movem load", &[0x4CD8, 0x000F], 0x2700, 0),
            ("divu", &[0x80FC, 0x0007], 0x2700, 0),
            (
                "memory to memory move",
                &[0x33E8, 0x0004, 0x0000, 0x2000],
                0x2700,
                0,
            ),
            ("interrupt entry", &[0x4E71], 0x2000, 3),
            ("trap from user mode", &[0x4E40], 0x0000, 0),
            (
                "bus error on data access",
                &[0x2079, 0x00F0, 0x0000],
                0x2700,
                0,
            ),
        ];
        for (name, program, status_register, interrupt_level) in cases {
            let (mut whole, mut whole_bus) = setup(program, status_register, interrupt_level);
            let (mut cut, mut cut_bus) = setup(program, status_register, interrupt_level);
            let whole_cycles = whole.step(&mut whole_bus);
            let (cut_cycles, resumes) = run_one_instruction_cut(&mut cut, &mut cut_bus);
            assert!(
                resumes > 1,
                "{name}: the handlers were resumed {resumes} times"
            );
            assert_eq!(cut_bus.log, whole_bus.log, "{name}: bus log");
            assert_eq!(
                cut.capture_state(),
                whole.capture_state(),
                "{name}: registers"
            );
            assert_eq!(cut_cycles, whole_cycles, "{name}: cycles");
        }
    }

    #[test]
    fn core_is_built_on_a_small_thread_stack() {
        const STACK_SIZE: usize = 64 * 1024;
        let cpu = std::thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn(|| Box::new(M68000::new(M68000_DEFAULT_CLOCK_HZ)))
            .expect("thread spawns")
            .join()
            .expect("core is built without a stack overflow");
        assert!(core::mem::size_of::<M68000>() < STACK_SIZE / 16);
        assert_eq!(cpu.m_decode_table.len(), DECODE_TABLE_SIZE);
    }
}

include!("m68000_generated.rs");
