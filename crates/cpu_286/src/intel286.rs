//! The clocked 80C286 core: the units, the order of their steps inside one clock and the
//! public interface.

mod address_unit;
mod alu;
mod bus_unit;
mod descriptor_cache;
mod events;
mod execution_transfer;
mod instruction_unit;
mod microcode_generated;
mod microsequencer;
mod multiply_divide;
mod prefetcher;
mod processor_extension;
mod protection_test;
mod register_access;
mod register_file;
mod run_control;
mod state;

use address_unit::{Access, AddressBase, AddressUnit};
use bus_unit::{ADDRESS_MASK, BusCycle, BusUnit, CyclePart, Requester};
use descriptor_cache::{CachePart, DescriptorBank, DescriptorField};
use events::EventState;
use execution_transfer::{LockState, ReadQueue, TransferData};
pub use instruction_unit::IU_TO_EU_CLOCKS;
#[cfg(test)]
use instruction_unit::PlaTerm;
use instruction_unit::{DecodeMode, DecodedInstruction, InstructionUnit};
use microsequencer::{CheckEvent, Sequencer};
use multiply_divide::DivideSigns;
use prefetcher::{FETCH_FREE_BYTES, Prefetcher};
use processor_extension::ExtensionInputs;
use protection_test::{
    ProtectionLatches, ProtectionTerm, TestEffect, TestInputs, TestNumber, TestOperand,
};
use register_file::{
    INTERRUPT_FLAG, MBusDestination, MBusSource, NESTED_TASK_FLAG, RBusSource, Register,
    RegisterFile, SegmentRegister, TRAP_FLAG,
};
pub use state::Intel286State;

use crate::{
    BusStatus, CpuState, Field, Host, StopReason, TState, UnimplementedPath, UnknownWord,
    bus_bridge::BusBridge, types::REAL_MODE_ACCESS_RIGHTS,
};

/// Number of values of the widest microword field.
const FIELD_VALUE_COUNT: usize = 128;

/// Microcode address of the RESET routine.
const RESET_ENTRY: u16 = 0x000;
/// Machine status word after RESET, [HRM87] Table 3-6 p.3-66.
const RESET_MACHINE_STATUS: u16 = 0xFFF0;
/// Flags after RESET, [HRM87] Table 3-6 p.3-66.
const RESET_FLAGS: u16 = 0x0002;
/// CS base after RESET, [HRM87] Table 3-6 p.3-66.
const RESET_CODE_BASE: u32 = 0xFF_0000;
/// Idle clocks between the release of RESET and word 000 of the RESET routine. The value fills
/// the minimum of [HRM87] p.3-67: the first code fetch starts after 19 processor clocks. The
/// exact count is assumed, and [HAR] p.6 gives about 50 CLK.
const RESET_START_DELAY: u8 = 2;

/// Pins and internal markers of one clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CycleSnapshot {
    /// Bus state of the clock.
    pub t_state: TState,
    /// Address lines A23-A0 at the end of the clock.
    pub address: u32,
    /// COD/INTA, M/IO, S1 and S0 in bits 3 to 0.
    pub bus_status: u8,
    /// ALE output of the bus controller.
    pub ale: bool,
    /// BHE output, true when active (pin low).
    pub bhe_active: bool,
    /// LOCK output, true when active (pin low).
    pub lock_active: bool,
    /// HLDA output.
    pub hold_acknowledge: bool,
    /// Level of the data bus. Valid in the Tc that ends a cycle.
    pub data: u16,
    /// Microcode address executed in this clock.
    pub microcode_address: Option<u16>,
    /// Bytes in the code queue at the end of the clock.
    pub queue_length: u8,
}

save_state::runtime_state! {
    /// Clocked Harris 80C286 CPU that executes the extracted microcode.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Intel286 {
        /// Register file of the execution unit.
        registers: RegisterFile,
        /// Bus unit.
        bus: BusUnit,
        /// Prefetcher and code queue.
        prefetcher: Prefetcher,
        /// Instruction unit and instruction queue.
        instruction_unit: InstructionUnit,
        /// Microsequencer addresses.
        sequencer: Sequencer,
        /// Address unit latch.
        address_unit: AddressUnit,
        /// Instruction that the execution unit runs.
        current: DecodedInstruction,
        /// True after the RNI of the current instruction.
        instruction_finished: bool,
        /// Asynchronous events and the halt state.
        events: EventState,
        /// Idle clocks left after the release of RESET before word 000 runs.
        reset_delay: u8,
        /// Request latch: the bus cycle the execution unit waits to start. A waiting write holds
        /// its address and data there, [P484] col. 29, l. 20-30.
        execution_request: Option<BusCycle>,
        /// Second cycle of a word transfer at an odd address. It follows the first cycle.
        second_half: Option<BusCycle>,
        /// Read data of the execution unit reads.
        reads: ReadQueue,
        /// LOCK output state of the transfers.
        lock: LockState,
        /// True after WORD_MODE: the transfers and the ALU functions of the instruction are words.
        word_mode: bool,
        /// True when the current microword waits for a bus condition and repeats.
        stalled: bool,
        /// True after an aborted execution unit cycle entered its Ts. The fault dispatch starts in
        /// the next clock. This timing is fitted to the real mode limit faults.
        fault_pending: bool,
        /// Protection violations of the current instruction.
        violation_count: u8,
        /// Event of a failed check without a bus cycle. The next clock discards its word and
        /// enters the event.
        check_event: Option<CheckEvent>,
        /// True when the microword of this clock requested an execution unit transfer.
        transfer_requested_in_word: bool,
        /// True after a divide function raised the divide error in this clock.
        divide_error_pending: bool,
        /// Signs of the signed divide.
        divide_signs: DivideSigns,
        /// True when a microword of this clock blocks the prefetch request.
        prefetch_inhibited: bool,
        /// True after BIT_CONTROL cleared the interrupt flag. The next instruction starts one
        /// clock later. The hold is fitted to CLI.
        interrupt_clear_hold: bool,
        /// Number of clocks run, the current one included. The count saturates at its maximum.
        clock_count: u64,
        /// Count register value before the last COUNT_STEP.
        count_before_step: u16,
        /// True when the microword of this clock ran COUNT_STEP.
        count_step_in_word: bool,
        /// True when the previous completed microword ran COUNT_STEP.
        count_step_in_previous_word: bool,
        /// Condition latch 4, set by COUNT_REC_EN: the fault dispatch writes the count register
        /// to CX.
        count_recovery_pending: bool,
        /// Clocks left before the first word of the fault dispatch runs.
        fault_dispatch_delay: u8,
        /// True after STACK_REC_EN in protected mode: the fault entry writes X3 to SP.
        stack_recovery_pending: bool,
        /// Levels of BUSY# and ERROR# in the current clock.
        extension_inputs: ExtensionInputs,
        /// Condition latches of the ESC routines, one bit per latch number.
        condition_latches: u8,
        /// Latches of the protection test unit.
        protection: ProtectionLatches,
        /// Reason of a stop of the execution.
        stop: Option<StopReason>,
        /// Assumed field values executed since the last state load, one bit per value.
        assumed_values: [u128; 6],
        /// Level of the instruction start hold input in the current clock.
        instruction_start_held: bool,
        /// True when the instruction start hold kept the execution unit waiting in this clock.
        held_at_instruction_start: bool,
        /// Bus cycle bridge of the `common::Cpu` interface.
        bus_bridge: BusBridge,
    }
}

impl Default for Intel286 {
    /// Returns a core with cleared registers and an idle bus.
    fn default() -> Self {
        Self::new()
    }
}

impl Intel286 {
    /// Creates a core with cleared registers, an idle bus and no pending fetch.
    pub fn new() -> Self {
        Self {
            registers: RegisterFile::default(),
            bus: BusUnit::default(),
            prefetcher: Prefetcher::default(),
            instruction_unit: InstructionUnit::default(),
            sequencer: Sequencer::default(),
            address_unit: AddressUnit::default(),
            current: DecodedInstruction::default(),
            instruction_finished: true,
            events: EventState::default(),
            reset_delay: 0,
            execution_request: None,
            second_half: None,
            reads: ReadQueue::default(),
            lock: LockState::default(),
            word_mode: false,
            stalled: false,
            fault_pending: false,
            violation_count: 0,
            check_event: None,
            divide_error_pending: false,
            transfer_requested_in_word: false,
            divide_signs: DivideSigns::default(),
            prefetch_inhibited: false,
            interrupt_clear_hold: false,
            clock_count: 0,
            count_before_step: 0,
            count_step_in_word: false,
            count_step_in_previous_word: false,
            count_recovery_pending: false,
            fault_dispatch_delay: 0,
            stack_recovery_pending: false,
            extension_inputs: ExtensionInputs::default(),
            condition_latches: 0,
            protection: ProtectionLatches::default(),
            stop: None,
            assumed_values: [0; 6],
            instruction_start_held: false,
            held_at_instruction_start: false,
            bus_bridge: BusBridge::new(),
        }
    }

    /// Loads a register state with its descriptor caches and internal registers and restarts
    /// the code fetch at CS:IP.
    ///
    /// The restart uses the fetch restart of the microcode: the code queue and the instruction
    /// queue are flushed and the first code fetch starts with Ts in the next clock. The
    /// execution unit waits for the first decoded instruction.
    pub fn load_state(&mut self, state: &CpuState) {
        *self = Self::new();
        for (register, value) in [
            (Register::Ax, state.ax),
            (Register::Cx, state.cx),
            (Register::Dx, state.dx),
            (Register::Bx, state.bx),
            (Register::Sp, state.sp),
            (Register::Bp, state.bp),
            (Register::Si, state.si),
            (Register::Di, state.di),
        ] {
            self.registers.write(register, value);
        }
        self.registers.selectors = [state.es, state.cs, state.ss, state.ds];
        self.registers.local_table_selector = state.ldtr;
        self.registers.task_register_selector = state.tr;
        self.registers.caches = state.caches;
        self.registers.current_privilege_level = state.cpl;
        self.registers.internal = state.internal;
        self.registers.instruction_pointer = state.ip;
        self.registers.flags = state.flags;
        self.registers.machine_status = state.msw;
        self.set_sigma(state.sigma, alu::AluWidth::Word);
        self.protection = ProtectionLatches {
            requested_privilege: 0,
            selector: state.selector_latch,
            test_class: state.test_class,
            selected_bank: state.selected_bank,
            error_code_flag: state.error_code_flag,
        };
        self.restart_code_fetch(state.ip);
    }

    /// Holds the core in RESET for one clock. After the release the RESET routine starts at
    /// microcode word 000.
    ///
    /// The registers keep their values except MSW, FLAGS, CPL, the CS base and the access rights
    /// of ES, SS and DS. The bus, the queues, the event latches and the instruction state clear.
    /// The pins take the levels of [HRM87] Table 3-7 p.3-68. MSW FFF0, FLAGS 0002 and the CS
    /// base FF0000 follow [HRM87] Table 3-6 p.3-66. CPL 0 and the valid segments follow its
    /// p.3-65. The microcode writes FLAGS, the selectors and the other cache fields of Table 3-6
    /// itself. These hardware effects are assumed: the real mode FLAGS write of word 001 keeps
    /// IOPL and NT, and the real mode UPPER write of word 007 keeps the CS base. The prefetch
    /// waits for the FETCH of word 011.
    fn hold_in_reset(&mut self) {
        let registers = core::mem::take(&mut self.registers);
        let clock_count = self.clock_count;
        let assumed_values = self.assumed_values;
        let bus_bridge = self.bus_bridge;
        *self = Self::new();
        self.bus_bridge = bus_bridge;
        self.bus = BusUnit::in_reset();
        self.reset_delay = RESET_START_DELAY;
        self.events.reset_routine = true;
        self.registers = registers;
        self.registers.machine_status = RESET_MACHINE_STATUS;
        self.registers.flags = RESET_FLAGS;
        self.registers.current_privilege_level = 0;
        self.registers.caches[DescriptorBank::Cs.index()].base = RESET_CODE_BASE;
        for bank in [DescriptorBank::Es, DescriptorBank::Ss, DescriptorBank::Ds] {
            self.registers.caches[bank.index()].access_rights = REAL_MODE_ACCESS_RIGHTS;
        }
        self.clock_count = clock_count;
        self.assumed_values = assumed_values;
        self.instruction_finished = false;
        self.sequencer.next_address = RESET_ENTRY;
        self.sequencer.following_address = RESET_ENTRY + 1;
        self.prefetcher.suspended = true;
    }

    /// Returns the register state with the descriptor caches and the internal registers.
    pub fn state(&self) -> CpuState {
        let registers = &self.registers;
        let selectors = &self.registers.selectors;
        let ip = if self.instruction_finished {
            self.instruction_unit.next_instruction_offset()
        } else {
            self.registers.instruction_pointer
        };
        CpuState {
            ax: registers.read(Register::Ax),
            cx: registers.read(Register::Cx),
            dx: registers.read(Register::Dx),
            bx: registers.read(Register::Bx),
            sp: registers.read(Register::Sp),
            bp: registers.read(Register::Bp),
            si: registers.read(Register::Si),
            di: registers.read(Register::Di),
            es: selectors[SegmentRegister::Es.index()],
            cs: selectors[SegmentRegister::Cs.index()],
            ss: selectors[SegmentRegister::Ss.index()],
            ds: selectors[SegmentRegister::Ds.index()],
            ip,
            flags: registers.flags,
            msw: registers.machine_status,
            ldtr: registers.local_table_selector,
            tr: registers.task_register_selector,
            caches: registers.caches,
            cpl: registers.current_privilege_level,
            internal: registers.internal,
            sigma: registers.sigma,
            selector_latch: self.protection.selector,
            test_class: self.protection.test_class,
            selected_bank: self.protection.selected_bank,
            error_code_flag: self.protection.error_code_flag,
        }
    }

    /// Returns the reason of a stop of the execution.
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.stop
    }

    /// Returns true in the shutdown state. Only NMI and RESET end it, [HAR] p.36.
    pub fn in_shutdown(&self) -> bool {
        self.events.halt == events::HaltState::ShutDown
    }

    /// Returns the assumed field values executed since the last state load.
    pub fn assumed_field_values(&self) -> impl Iterator<Item = (Field, u8)> + '_ {
        Field::ALL.into_iter().flat_map(move |field| {
            let bits = self.assumed_values[field as usize];
            (0..FIELD_VALUE_COUNT as u8)
                .filter_map(move |value| (bits & (1u128 << value) != 0).then_some((field, value)))
        })
    }

    /// Runs one processor clock.
    ///
    /// RESET is sampled first. While RESET is high the core samples only the event inputs, for
    /// the NMI edge detector (assumed). Outside RESET the inputs are sampled in the order
    /// READY#, HOLD, BUSY# and ERROR#, INTR and NMI, instruction start hold. The units step in
    /// the order execution unit, instruction unit, bus transfer, prefetcher and the latch of the
    /// next bus cycle. A unit sees the results of the units after it from the next clock on.
    pub fn clock<H: Host>(&mut self, host: &mut H) {
        self.clock_impl::<false, H>(host);
    }

    /// Runs one processor clock like `clock` and also returns its pins.
    pub fn clock_with_snapshot<H: Host>(&mut self, host: &mut H) -> CycleSnapshot {
        self.clock_impl::<true, H>(host)
            .expect("a clock with capture returns its snapshot")
    }

    /// Runs one processor clock and returns its pins when `CAPTURE` is true.
    #[inline(always)]
    fn clock_impl<const CAPTURE: bool, H: Host>(&mut self, host: &mut H) -> Option<CycleSnapshot> {
        self.clock_count = self.clock_count.saturating_add(1);
        if host.reset_active() {
            self.hold_in_reset();
            self.sample_event_inputs(host);
            let snapshot = CAPTURE.then(|| self.snapshot(None));
            host.tick();
            return snapshot;
        }
        self.prefetch_inhibited = false;
        if self.prefetcher.suspend_requested {
            self.prefetcher.suspend_requested = false;
            self.prefetcher.suspended = true;
        }
        self.prefetcher.begin_clock();
        let hold_allowed = self.bus.hold_sampled_twice() && self.hold_allowed();
        self.bus.begin_clock(hold_allowed);
        if let (TState::Ts, Some(cycle)) = (self.bus.t_state, &self.bus.cycle) {
            if cycle.aborted {
                self.fault_pending |= cycle.requester == Requester::ExecutionUnit;
            } else {
                host.start_cycle(cycle.address, cycle.status, cycle.bhe_active);
            }
        }

        if let Some(value) = self.bus.write_data_in_first_command() {
            host.drive_write_data(value);
        }
        self.bus.sample_ready(host.ready_active());
        self.bus.sample_hold(host.hold_request());
        self.sample_extension_inputs(host);
        self.sample_event_inputs(host);
        self.instruction_start_held = host.hold_instruction_start() || self.yield_write_waits(host);
        self.held_at_instruction_start = false;
        let microcode_address = if self.stop.is_some() {
            None
        } else if self.reset_delay > 0 {
            self.reset_delay -= 1;
            None
        } else {
            self.step_execution_unit()
        };
        if self.stop.is_none() {
            let mode = DecodeMode {
                protected_mode: self.protected_mode(),
            };
            if let Err(reason) =
                self.instruction_unit
                    .step(&mut self.prefetcher, self.clock_count, mode)
            {
                self.unimplemented(reason);
            }
        }

        match self.bus.t_state {
            TState::Ts => {
                self.pass_forwarded_write_data();
                self.place_limit_marker();
            }
            TState::Tc if self.bus.ending_transfer() => self.transfer(host),
            TState::Tc | TState::Ti | TState::Th => {}
        }
        self.latch_next_bus_cycle();
        self.bus.update_cycle_kind_lines();

        let snapshot = CAPTURE.then(|| self.snapshot(microcode_address));
        host.tick();
        snapshot
    }

    /// Returns the pins of the clock with the executed microcode address.
    fn snapshot(&self, microcode_address: Option<u16>) -> CycleSnapshot {
        let pins = self.bus.pins();
        CycleSnapshot {
            t_state: self.bus.visible_t_state(),
            address: pins.address,
            bus_status: pins.status,
            ale: pins.ale,
            bhe_active: pins.bhe_active,
            lock_active: pins.lock_active,
            hold_acknowledge: pins.hold_acknowledge,
            data: self.bus.data,
            microcode_address,
            queue_length: self.prefetcher.len() as u8,
        }
    }

    /// Transfers the data of the cycle in the Tc that ends it.
    fn transfer<H: Host>(&mut self, host: &mut H) {
        let Some(cycle) = &self.bus.cycle else {
            return;
        };
        let cycle = *cycle;
        if cycle.status.is_read() {
            let value = host.read(cycle.address, cycle.status, cycle.bhe_active);
            self.bus.data = value;
            match cycle.requester {
                Requester::Prefetcher => {
                    if cycle.address & 1 == 0 {
                        self.prefetcher.push(value as u8);
                    }
                    if cycle.bhe_active {
                        self.prefetcher.push((value >> 8) as u8);
                    }
                }
                Requester::ExecutionUnit => self.complete_read(cycle, value),
                Requester::DiscardedFetch => {}
            }
        } else if cycle.status.is_write() {
            self.bus.data = cycle.write_data;
            host.write(
                cycle.address,
                cycle.write_data,
                cycle.status,
                cycle.bhe_active,
            );
        }
    }

    /// Places the code limit marker into the code queue in the Ts of an aborted code fetch.
    /// The clock of the placement is assumed.
    fn place_limit_marker(&mut self) {
        if self
            .bus
            .cycle
            .as_ref()
            .is_some_and(|cycle| cycle.aborted && cycle.requester == Requester::Prefetcher)
        {
            self.prefetcher.place_limit_marker();
        }
    }

    /// Returns true when HOLD may take the bus: no locked sequence and no second half of a
    /// split word waits, [HAR] p.36, [P849] col. 12, l. 57-68.
    fn hold_allowed(&self) -> bool {
        !self.lock.open
            && !self
                .execution_request
                .as_ref()
                .is_some_and(|cycle| cycle.part == CyclePart::SecondHalf || cycle.sequence_member)
    }

    /// Latches the bus cycle that starts in the next clock: a waiting execution unit cycle,
    /// else a fetch restart or a prefetch. The second cycle of a split transfer takes the
    /// request latch after the first. A sampled HOLD blocks the latch when it may take the bus.
    #[inline(always)]
    fn latch_next_bus_cycle(&mut self) {
        if !self.bus.free_next_clock() || (self.bus.hold_requested() && self.hold_allowed()) {
            return;
        }
        if let Some(cycle) = self.execution_request {
            self.bus.latch(cycle);
            self.execution_request = self.second_half.take();
            return;
        }
        let restart = self.prefetcher.restart_pending;
        if !restart
            && (self.prefetch_inhibited
                || self.prefetcher.suspended
                || self.prefetcher.limit_reached
                || self.free_for_next_fetch() < FETCH_FREE_BYTES
                || self.instruction_unit.blocks_prefetch(self.clock_count))
        {
            return;
        }
        let code_segment = self.registers.caches[DescriptorBank::Cs.index()];
        let size = self.prefetcher.fetch_size();
        let last_offset = self.prefetcher.fetch_offset + size - 1;
        self.prefetcher.restart_pending = false;
        let address = (code_segment.base + self.prefetcher.fetch_offset) & ADDRESS_MASK;
        let mut cycle = BusCycle::new(address, BusStatus::CodeRead, true, Requester::Prefetcher);
        if last_offset > u32::from(code_segment.limit) {
            self.prefetcher.limit_reached = true;
            cycle.aborted = true;
            self.bus.latch(cycle);
            return;
        }
        self.bus.latch(cycle);
        self.prefetcher.fetch_offset += size;
    }

    /// Returns the free bytes of the code queue for the fetch decision. A prefetch is "requested
    /// when at least two bytes of the 6-byte prefetch queue are empty" [HRM87]. The bytes of a
    /// prefetch that has not ended count as occupied.
    fn free_for_next_fetch(&self) -> usize {
        self.prefetcher
            .free_for_fetch()
            .saturating_sub(self.bus.prefetch_bytes_in_flight())
    }

    /// Flushes the code queue and the instruction queue and starts fetching at a code segment
    /// offset in the next clock that the bus allows. Code fetches already on the bus run to
    /// their end and their bytes are dropped. The restart closes the locked sequence, fitted to
    /// locked CALL far. [PRM] p.C-2 keeps LOCK# inactive during a prefetch.
    fn restart_code_fetch(&mut self, offset: u16) {
        self.lock.open = false;
        self.bus.discard_fetches();
        self.prefetcher.flush(offset);
        self.instruction_unit.flush(offset);
        self.prefetcher.restart_pending = true;
        self.latch_next_bus_cycle();
    }

    /// Restarts the code fetch at the code pointer of the address unit (FETCH).
    pub(super) fn restart_code_fetch_at_pointer(&mut self) {
        self.restart_code_fetch(self.address_unit.offset);
    }

    /// Requests an execution unit bus cycle without data at the address of the address unit.
    pub(super) fn request_bus_cycle(&mut self, status: BusStatus) {
        let address = self.checked_address(1, Access::Read).address;
        if status == BusStatus::HaltOrShutdown {
            self.enter_halt_state(address);
        }
        self.execution_request = Some(BusCycle::new(
            address,
            status,
            true,
            Requester::ExecutionUnit,
        ));
    }

    /// Starts an exception entry ({2C}, {2D}): the prefetch requests stop from the next clock on,
    /// and the lock prefix of the instruction ends, [HAR] p.30. The start of the halt is fitted
    /// to the exception entries of the suite. A fetch restart or the end of the instruction ends
    /// the halt.
    pub(super) fn enter_exception(&mut self) {
        self.prefetcher.suspend_requested = true;
        self.current.lock = false;
        self.lock.open = false;
    }

    /// Ends the prefetch halt of {2C} and {2D} at the end of the instruction (assumed). Every
    /// path into word 3E8 ends with the RNI of 3E9, and only the event path restarts the fetch
    /// before it.
    fn end_exception_prefetch_halt(&mut self) {
        self.prefetcher.suspended = false;
        self.prefetcher.suspend_requested = false;
    }

    /// Blocks the prefetch request of the current clock.
    pub(super) fn inhibit_prefetch(&mut self) {
        self.prefetch_inhibited = true;
    }

    /// Resumes prefetching after the prefetch halt of a sequencing instruction (BC {01}).
    pub(super) fn resume_prefetch(&mut self) {
        self.instruction_unit.resume_prefetch();
    }

    /// Records the execution of an assumed field value.
    pub(super) fn assumed_field_value(&mut self, field: Field, value: u8) {
        self.assumed_values[field as usize] |= 1u128 << value;
    }

    /// Stops the execution at a microword with unknown field values.
    pub(super) fn unknown_field_values(&mut self, address: u16, values: &[(Field, u8)]) {
        if self.stop.is_none() {
            self.stop = Some(StopReason::UnknownFieldValues(UnknownWord::new(
                address, values,
            )));
        }
    }

    /// Stops the execution at a path without an implementation.
    pub(super) fn unimplemented(&mut self, reason: UnimplementedPath) {
        if self.stop.is_none() {
            self.stop = Some(StopReason::Unimplemented(reason));
        }
    }
}

#[cfg(test)]
mod tests {
    use bus_unit::IDLE_ADDRESS;

    use super::*;
    use crate::{
        CACHE_BANK_COUNT, CS_CACHE, DS_CACHE, DescriptorCache, ES_CACHE, GDTR_CACHE, IDTR_CACHE,
        SS_CACHE,
    };

    /// Code segment offset of the first instruction of a test program.
    pub(super) const PROGRAM_OFFSET: u16 = 0x0100;
    /// Clocks of a RESET pulse, the minimum of [HRM87] p.3-67.
    const RESET_PULSE_CLOCKS: usize = 16;
    /// Status nibble during RESET: COD/INTA and M/IO low, S1 and S0 high, [HRM87] Table 3-7.
    const RESET_STATUS_LINES: u8 = 0b0011;
    /// Clock of the Ts of the first code fetch, counted from the first clock with RESET low.
    /// [HRM87] p.3-67 gives at least 38 CLK, 19 processor clocks, before it.
    const FIRST_FETCH_CLOCK: usize = 20;
    /// Clock limit of a test program.
    const CLOCK_LIMIT: usize = 4000;
    /// Overflow flag bit of the flags register.
    const OVERFLOW_FLAG: u16 = 1 << 11;
    /// Flags bit 1, always set.
    pub(super) const RESERVED_FLAG: u16 = 1 << 1;
    /// Length of the straight code between two sequencing instructions.
    const STRAIGHT_CODE_LENGTH: usize = 40;
    /// INC AX.
    const INCREMENT_AX: u8 = 0x40;
    /// INC CX.
    const INCREMENT_CX: u8 = 0x41;
    /// INC DX.
    const INCREMENT_DX: u8 = 0x42;
    /// HLT.
    pub(super) const HALT: u8 = 0xF4;
    /// WAIT.
    const WAIT: u8 = 0x9B;
    /// ESC 0 with the register form ModR/M F8.
    pub(super) const ESCAPE_REGISTER: [u8; 2] = [0xD8, 0xF8];
    /// Interrupt vector of the processor extension error.
    const EXTENSION_ERROR_VECTOR: u16 = 16;
    /// Interrupt vector of the general protection exception.
    const GENERAL_PROTECTION_VECTOR: u16 = 13;
    /// Offset of the HLT of the exception handlers.
    const ERROR_HANDLER_OFFSET: u16 = 0x0300;
    /// REPNE prefix.
    const REPEAT_NOT_EQUAL: u8 = 0xF2;
    /// REP and REPE prefix.
    const REPEAT_EQUAL: u8 = 0xF3;
    /// MOVSB.
    const MOVE_STRING_BYTE: u8 = 0xA4;
    /// MOVSW.
    const MOVE_STRING_WORD: u8 = 0xA5;
    /// CMPSB.
    const COMPARE_STRING_BYTE: u8 = 0xA6;
    /// STOSW.
    const STORE_STRING_WORD: u8 = 0xAB;
    /// SCASB.
    const SCAN_STRING_BYTE: u8 = 0xAE;
    /// IN AL, imm8.
    const IN_AL_IMMEDIATE: u8 = 0xE4;
    /// OUT imm8, AL.
    const OUT_IMMEDIATE_AL: u8 = 0xE6;
    /// IN AX, DX.
    const IN_AX_DX: u8 = 0xED;
    /// OUT DX, AX.
    const OUT_DX_AX: u8 = 0xEF;
    /// Zero flag bit of the flags register.
    const ZERO_FLAG: u16 = 1 << 6;
    /// Direction flag bit of the flags register.
    const DIRECTION_FLAG: u16 = 1 << 10;
    /// Offset of the first data area of the string tests.
    const SOURCE_AREA: u16 = 0x0400;
    /// Offset of the second data area of the string tests.
    const DESTINATION_AREA: u16 = 0x0500;

    /// Machine status word of a test state in real mode: the reserved bits read as ones.
    pub(super) const REAL_MODE_MACHINE_STATUS: u16 = 0xFFF0;
    /// Offset of the global descriptor table of a protected mode test state.
    const TEST_TABLE_BASE: u32 = 0x0600;

    /// Host with 64 KiB of RAM at linear address 0 and 64 KiB of I/O ports.
    pub(super) struct RamHost {
        /// RAM bytes.
        pub(super) memory: Vec<u8>,
        /// I/O port bytes.
        pub(super) ports: Vec<u8>,
        /// Clocks for which BUSY# stays active.
        busy_clocks: u32,
        /// Level of ERROR#, true when active.
        error: bool,
        /// Write cycles as address, status and BHE.
        pub(super) writes: Vec<(u32, BusStatus, bool)>,
        /// Addresses of the halt and shutdown cycles.
        pub(super) halt_cycles: Vec<u32>,
        /// Clocks for which RESET stays high.
        reset_clocks: usize,
    }

    impl RamHost {
        /// Returns a host with the program at the program offset.
        pub(super) fn new(program: &[u8]) -> Self {
            let mut memory = vec![0; 0x1_0000];
            let start = usize::from(PROGRAM_OFFSET);
            memory[start..start + program.len()].copy_from_slice(program);
            Self {
                memory,
                ports: vec![0; 0x1_0000],
                busy_clocks: 0,
                error: false,
                writes: Vec::new(),
                halt_cycles: Vec::new(),
                reset_clocks: 0,
            }
        }

        /// Returns the RAM index of a byte address.
        fn index(address: u32) -> usize {
            (address & 0xFFFF) as usize
        }

        /// Returns the bytes of the address space of a bus cycle.
        fn space(&mut self, status: BusStatus) -> &mut Vec<u8> {
            match status {
                BusStatus::IoRead | BusStatus::IoWrite => &mut self.ports,
                BusStatus::InterruptAcknowledge
                | BusStatus::HaltOrShutdown
                | BusStatus::MemoryRead
                | BusStatus::MemoryWrite
                | BusStatus::CodeRead => &mut self.memory,
            }
        }
    }

    impl Host for RamHost {
        fn reset_active(&mut self) -> bool {
            self.reset_clocks > 0
        }

        fn start_cycle(&mut self, address: u32, status: BusStatus, _bhe_active: bool) {
            if status == BusStatus::HaltOrShutdown {
                self.halt_cycles.push(address);
            }
        }

        fn read(&mut self, address: u32, status: BusStatus, _bhe_active: bool) -> u16 {
            let even = address & !1;
            let space = self.space(status);
            u16::from_le_bytes([space[Self::index(even)], space[Self::index(even + 1)]])
        }

        fn ready_active(&mut self) -> bool {
            true
        }

        fn write(&mut self, address: u32, value: u16, status: BusStatus, bhe_active: bool) {
            self.writes.push((address, status, bhe_active));
            let [low, high] = value.to_le_bytes();
            let space = self.space(status);
            if address & 1 == 0 {
                space[Self::index(address)] = low;
            }
            if bhe_active {
                space[Self::index(address | 1)] = high;
            }
        }

        fn busy_active(&mut self) -> bool {
            self.busy_clocks > 0
        }

        fn error_active(&mut self) -> bool {
            self.error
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

        fn tick(&mut self) {
            self.busy_clocks = self.busy_clocks.saturating_sub(1);
            self.reset_clocks = self.reset_clocks.saturating_sub(1);
        }
    }

    /// Returns the bytes of a sequence of instruction parts.
    pub(super) fn program(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    /// Returns a protected mode state at a privilege level with flat 64 KiB segments: CS at
    /// GDT index 1, DS, ES and SS at index 2, SP 8000 and IP at the program offset.
    pub(super) fn protected_mode_state(privilege_level: u8) -> CpuState {
        let privilege = privilege_level << 5;
        let data = DescriptorCache {
            base: 0,
            limit: 0xFFFF,
            access_rights: 0x93 | privilege,
        };
        let data_selector = 0x0010 | u16::from(privilege_level);
        let mut caches = [DescriptorCache::default(); CACHE_BANK_COUNT];
        caches[ES_CACHE] = data;
        caches[SS_CACHE] = data;
        caches[DS_CACHE] = data;
        caches[CS_CACHE] = DescriptorCache {
            access_rights: 0x9B | privilege,
            ..data
        };
        caches[GDTR_CACHE] = DescriptorCache {
            base: TEST_TABLE_BASE,
            limit: 0x0017,
            access_rights: 0,
        };
        caches[IDTR_CACHE] = DescriptorCache {
            base: 0,
            limit: 0x03FF,
            access_rights: 0,
        };
        CpuState {
            es: data_selector,
            cs: 0x0008 | u16::from(privilege_level),
            ss: data_selector,
            ds: data_selector,
            sp: 0x8000,
            ip: PROGRAM_OFFSET,
            flags: RESERVED_FLAG,
            msw: REAL_MODE_MACHINE_STATUS | register_file::PROTECTION_ENABLE,
            caches,
            cpl: privilege_level,
            ..CpuState::default()
        }
    }

    /// Returns a real mode state with all segments 0, SP 8000 and IP at the program offset.
    pub(super) fn real_mode_state() -> CpuState {
        CpuState {
            sp: 0x8000,
            ip: PROGRAM_OFFSET,
            flags: RESERVED_FLAG,
            msw: REAL_MODE_MACHINE_STATUS,
            ..CpuState::default()
        }
        .with_real_mode_caches()
    }

    /// Microcode word of the protected mode exception entry (SET_LATCH2).
    pub(super) const EXCEPTION_ENTRY: u16 = 0x53C;

    /// Loads a state into a fresh core and runs the program of a host until the execution unit
    /// runs the microcode word `word`. Returns the core.
    pub(super) fn run_state_to_word(host: &mut RamHost, state: &CpuState, word: u16) -> Intel286 {
        let mut cpu = Intel286::new();
        cpu.load_state(state);
        for _ in 0..CLOCK_LIMIT {
            let snapshot = cpu.clock_with_snapshot(host);
            assert_eq!(cpu.stop_reason(), None);
            assert!(!cpu.halted(), "the program halts before word {word:03X}");
            if snapshot.microcode_address == Some(word) {
                return cpu;
            }
        }
        panic!("the program does not reach word {word:03X}");
    }

    /// Loads a state into a fresh core and runs the program of a host until it halts or the
    /// core stops. Returns the core.
    pub(super) fn run_state(host: &mut RamHost, state: &CpuState) -> Intel286 {
        let mut cpu = Intel286::new();
        cpu.load_state(state);
        for _ in 0..CLOCK_LIMIT {
            cpu.clock(host);
            if cpu.halted() || cpu.stop_reason().is_some() {
                return cpu;
            }
        }
        panic!("the program neither halts nor stops");
    }

    /// Runs a program from CS 0 and the program offset until it halts and returns the final
    /// register state.
    fn run(program: &[u8], cx: u16, flags: u16) -> CpuState {
        let mut host = RamHost::new(program);
        run_host(
            &mut host,
            CpuState {
                cx,
                flags,
                ..CpuState::default()
            },
        )
    }

    /// Runs the program of a host from all segments 0, SP 8000 and the program offset with the
    /// general registers and the flags of `initial` until it halts. Returns the final register
    /// state.
    fn run_host(host: &mut RamHost, initial: CpuState) -> CpuState {
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                sp: 0x8000,
                ip: PROGRAM_OFFSET,
                flags: initial.flags | RESERVED_FLAG,
                ..initial
            }
            .with_real_mode_caches(),
        );
        for _ in 0..CLOCK_LIMIT {
            cpu.clock(host);
            assert_eq!(cpu.stop_reason(), None);
            if cpu.halted() {
                break;
            }
        }
        assert!(cpu.halted(), "the program does not reach its HLT");
        cpu.state()
    }

    /// Runs a repeated string program on a host with `source` at the first data area and
    /// `destination` at the second. Returns the final state and the host.
    fn run_string(
        code: &[u8],
        source: &[u8],
        destination: &[u8],
        initial: CpuState,
    ) -> (CpuState, RamHost) {
        let mut host = RamHost::new(code);
        let source_start = usize::from(SOURCE_AREA);
        let destination_start = usize::from(DESTINATION_AREA);
        host.memory[source_start..source_start + source.len()].copy_from_slice(source);
        host.memory[destination_start..destination_start + destination.len()]
            .copy_from_slice(destination);
        let state = run_host(&mut host, initial);
        (state, host)
    }

    /// Returns the bytes of the RAM from `offset` on.
    pub(super) fn bytes_at(host: &RamHost, offset: u16, length: usize) -> &[u8] {
        &host.memory[usize::from(offset)..usize::from(offset) + length]
    }

    /// Asserts the counters of a program that runs every INC AX and INC DX block once.
    fn assert_counters(state: &CpuState, cx: u16) {
        assert_eq!(state.ax, STRAIGHT_CODE_LENGTH as u16);
        assert_eq!(state.dx, STRAIGHT_CODE_LENGTH as u16);
        assert_eq!(state.cx, cx);
    }

    /// Runs a program on a host until it halts and returns the clock count and the final state.
    fn run_counting(host: &mut RamHost) -> (usize, CpuState) {
        run_counting_with_stack(host, 0x8000)
    }

    /// Runs a program on a host from SP `stack_pointer` until it halts and returns the clock
    /// count and the final state.
    fn run_counting_with_stack(host: &mut RamHost, stack_pointer: u16) -> (usize, CpuState) {
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                sp: stack_pointer,
                ip: PROGRAM_OFFSET,
                flags: RESERVED_FLAG,
                ..CpuState::default()
            }
            .with_real_mode_caches(),
        );
        for clock in 1..=CLOCK_LIMIT {
            cpu.clock(host);
            assert_eq!(cpu.stop_reason(), None);
            if cpu.halted() {
                return (clock, cpu.state());
            }
        }
        panic!("the program does not reach its HLT");
    }

    /// Writes a real mode interrupt vector that points to a HLT at `handler`.
    pub(super) fn install_halt_handler(host: &mut RamHost, vector: u16, handler: u16) {
        let entry = usize::from(vector) * 4;
        host.memory[entry..entry + 4].copy_from_slice(&[handler as u8, (handler >> 8) as u8, 0, 0]);
        host.memory[usize::from(handler)] = HALT;
    }

    /// Asserts that a program raises interrupt 13 at its first instruction with word pushes of
    /// FLAGS, CS and IP below SP `stack_pointer` and a word read of the vector.
    fn assert_general_protection_fault(code: &[u8], stack_pointer: u16) {
        let mut host = RamHost::new(code);
        install_halt_handler(&mut host, GENERAL_PROTECTION_VECTOR, ERROR_HANDLER_OFFSET);
        let (_, state) = run_counting_with_stack(&mut host, stack_pointer);
        let frame = stack_pointer.wrapping_sub(6);
        assert_eq!(state.ip, ERROR_HANDLER_OFFSET);
        assert_eq!(state.sp, frame);
        assert_eq!(
            bytes_at(&host, frame, 6),
            [0x00, 0x01, 0x00, 0x00, RESERVED_FLAG as u8, 0x00]
        );
    }

    /// Address of the shutdown cycle: A1 low, [PRM] p.11-7.
    const SHUTDOWN_ADDRESS: u32 = 0x0000_0000;

    /// Runs a real mode program from SP `stack_pointer` until it halts and asserts that the
    /// halt is a shutdown.
    fn assert_shutdown(host: &mut RamHost, stack_pointer: u16) {
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                sp: stack_pointer,
                ip: PROGRAM_OFFSET,
                flags: RESERVED_FLAG,
                ..CpuState::default()
            }
            .with_real_mode_caches(),
        );
        for _ in 0..CLOCK_LIMIT {
            cpu.clock(host);
            assert_eq!(cpu.stop_reason(), None);
            if cpu.halted() && !host.halt_cycles.is_empty() {
                break;
            }
        }
        assert_eq!(host.halt_cycles, [SHUTDOWN_ADDRESS]);
    }

    #[test]
    fn byte_divide_error_at_stack_pointer_1_shuts_down() {
        let mut host = RamHost::new(&[0xF6, 0xF3, HALT]);
        assert_shutdown(&mut host, 0x0001);
        assert!(host.writes.is_empty(), "{:X?}", host.writes);
    }

    #[test]
    fn word_divide_error_at_stack_pointer_1_shuts_down() {
        let mut host = RamHost::new(&[0xF7, 0xF3, HALT]);
        assert_shutdown(&mut host, 0x0001);
        assert!(host.writes.is_empty(), "{:X?}", host.writes);
    }

    #[test]
    fn interrupt_at_stack_pointer_1_shuts_down() {
        let mut host = RamHost::new(&[0xCD, 0x40, HALT]);
        assert_shutdown(&mut host, 0x0001);
    }

    #[test]
    fn reset_enters_the_reset_routine_and_fetches_at_ffff0() {
        let mut cpu = Intel286::new();
        cpu.load_state(&protected_mode_state(3));
        cpu.registers.flags = RESERVED_FLAG | 0x7000;
        for cache in [ES_CACHE, SS_CACHE, DS_CACHE] {
            cpu.registers.caches[cache].base = 0x12_3400;
        }
        cpu.registers.write(Register::Ax, 0x1234);
        let mut host = RamHost::new(&[]);
        host.reset_clocks = RESET_PULSE_CLOCKS;
        let mut first_fetch = None;
        for clock in 0..CLOCK_LIMIT {
            let snapshot = cpu.clock_with_snapshot(&mut host);
            if clock < RESET_PULSE_CLOCKS {
                assert_eq!(snapshot.address, IDLE_ADDRESS);
                assert_eq!(snapshot.bus_status, RESET_STATUS_LINES);
                assert!(!snapshot.bhe_active && !snapshot.lock_active);
            }
            if snapshot.t_state == TState::Ts && snapshot.bus_status == BusStatus::CodeRead.pins() {
                first_fetch = Some((clock + 1 - RESET_PULSE_CLOCKS, snapshot.address));
                break;
            }
        }
        assert_eq!(first_fetch, Some((FIRST_FETCH_CLOCK, 0xFF_FFF0)));
        let state = cpu.state();
        assert_eq!((state.msw, state.flags, state.cpl), (0xFFF0, 0x0002, 0));
        assert_eq!((state.cs, state.ds, state.ss, state.es), (0xF000, 0, 0, 0));
        assert_eq!(state.ax, 0x1234);
        assert_eq!(
            state.caches[CS_CACHE],
            DescriptorCache {
                base: 0xFF_0000,
                limit: 0xFFFF,
                access_rights: 0xF0,
            }
        );
        for cache in [ES_CACHE, SS_CACHE, DS_CACHE] {
            assert_eq!(
                state.caches[cache],
                DescriptorCache {
                    base: 0,
                    limit: 0xFFFF,
                    access_rights: 0x93,
                }
            );
        }
        assert_eq!(
            (
                state.caches[IDTR_CACHE].base,
                state.caches[IDTR_CACHE].limit
            ),
            (0, 0xFFFF)
        );
    }

    #[test]
    fn stack_segment_of_real_mode_stays_valid_in_protected_mode_after_reset() {
        let code = program(&[
            &[0xB8, 0x01, 0x00],       // MOV AX,0001
            &[0x0F, 0x01, 0xF0],       // LMSW AX
            &[0x8B, 0x86, 0x00, 0x20], // MOV AX,[BP+2000]
            &[HALT],
        ]);
        let mut host = RamHost::new(&code);
        host.memory[0x3000..0x3002].copy_from_slice(&0x1234u16.to_le_bytes());
        let mut cpu = Intel286::new();
        common::Cpu::warm_reset(&mut cpu, 0x0100, 0x7000, 0x0000, PROGRAM_OFFSET);
        for _ in 0..CLOCK_LIMIT {
            if cpu.halted() {
                break;
            }
            cpu.clock(&mut host);
        }
        assert!(cpu.halted());
        assert_eq!(cpu.registers.read(Register::Ax), 0x1234);
    }

    /// Runs code at offset `ip` of CS 0 from SP 8000 until it halts and asserts interrupt 13
    /// with `faulting_ip` as the pushed IP.
    fn assert_code_limit_fault(code: &[u8], ip: u16, faulting_ip: u16) {
        let mut host = RamHost::new(&[]);
        let start = usize::from(ip);
        host.memory[start..start + code.len()].copy_from_slice(code);
        install_halt_handler(&mut host, GENERAL_PROTECTION_VECTOR, ERROR_HANDLER_OFFSET);
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                sp: 0x8000,
                ip,
                flags: RESERVED_FLAG,
                ..CpuState::default()
            }
            .with_real_mode_caches(),
        );
        for _ in 0..CLOCK_LIMIT {
            cpu.clock(&mut host);
            assert_eq!(cpu.stop_reason(), None);
            if cpu.halted() {
                break;
            }
        }
        assert!(cpu.halted(), "the program does not reach its HLT");
        let state = cpu.state();
        assert_eq!(state.ip, ERROR_HANDLER_OFFSET);
        assert_eq!(state.sp, 0x8000 - 6);
        let [low, high] = faulting_ip.to_le_bytes();
        assert_eq!(
            bytes_at(&host, 0x8000 - 6, 6),
            [low, high, 0x00, 0x00, RESERVED_FLAG as u8, 0x00]
        );
    }

    #[test]
    fn instruction_that_crosses_the_code_limit_raises_interrupt_13() {
        let code = [0x2E, 0x2E, 0x3E, 0x26, 0x26, 0xC7, 0x84, 0xE3, 0xCC, 0xFE];
        assert_code_limit_fault(&code, 0xFFF6, 0xFFF6);
    }

    #[test]
    fn immediate_beyond_the_code_limit_raises_interrupt_13() {
        assert_code_limit_fault(&[0x90, 0xB8], 0xFFFE, 0xFFFF);
    }

    #[test]
    fn instruction_longer_than_ten_bytes_raises_interrupt_13() {
        let code = program(&[
            &[0x2E, 0x2E, 0x3E, 0x26, 0x26],
            &[0xC7, 0x84, 0xE3, 0xCC, 0xFE, 0x5B],
            &[HALT],
        ]);
        assert_general_protection_fault(&code, 0x8000);
    }

    #[test]
    fn byte_instruction_longer_than_ten_bytes_pushes_words() {
        let code = program(&[
            &[0x2E, 0x2E, 0x3E, 0x26, 0x26, 0x26],
            &[0xC6, 0x84, 0xE3, 0xCC, 0x5B],
            &[HALT],
        ]);
        assert_general_protection_fault(&code, 0x8000);
    }

    #[test]
    fn eleven_prefixes_raise_interrupt_13_with_word_pushes() {
        let code = program(&[&[0x26; 11], &[0x90], &[HALT]]);
        assert_general_protection_fault(&code, 0x8000);
    }

    #[test]
    fn enter_with_a_failed_limit_check_pushes_below_the_old_stack_pointer() {
        let code = program(&[&[0xC8, 0x07, 0x00, 0x00], &[HALT]]);
        assert_general_protection_fault(&code, 0x0008);
    }

    #[test]
    fn wait_holds_while_busy_is_active() {
        let code = program(&[&[WAIT], &[HALT]]);
        let (idle_clocks, idle_state) = run_counting(&mut RamHost::new(&code));
        let mut host = RamHost::new(&code);
        host.busy_clocks = 30;
        let (busy_clocks, busy_state) = run_counting(&mut host);
        assert!(
            busy_clocks >= idle_clocks + 24,
            "{busy_clocks} {idle_clocks}"
        );
        assert!(
            busy_clocks <= idle_clocks + 34,
            "{busy_clocks} {idle_clocks}"
        );
        assert_eq!(busy_state.ip, idle_state.ip);
        assert_eq!(busy_state.ip, PROGRAM_OFFSET + 1);
    }

    #[test]
    fn escape_waits_for_busy_and_writes_the_extension_ports() {
        let code = program(&[&ESCAPE_REGISTER, &[HALT]]);
        let (idle_clocks, _) = run_counting(&mut RamHost::new(&code));
        let mut host = RamHost::new(&code);
        host.busy_clocks = 20;
        let (busy_clocks, state) = run_counting(&mut host);
        assert!(
            busy_clocks >= idle_clocks + 12,
            "{busy_clocks} {idle_clocks}"
        );
        assert_eq!(state.ip, PROGRAM_OFFSET + 2);
        assert_eq!(host.ports[0xF8], 0xD8);
        assert_eq!(host.ports[0xF9], 0xF8);
    }

    #[test]
    fn wait_with_error_active_raises_interrupt_16() {
        let code = program(&[&[WAIT], &[HALT]]);
        let mut host = RamHost::new(&code);
        install_halt_handler(&mut host, EXTENSION_ERROR_VECTOR, ERROR_HANDLER_OFFSET);
        host.error = true;
        let (_, state) = run_counting(&mut host);
        assert_eq!(state.ip, ERROR_HANDLER_OFFSET);
        assert_eq!(state.sp, 0x8000 - 6);
        assert_eq!(bytes_at(&host, 0x8000 - 6, 4), [0x00, 0x01, 0x00, 0x00]);
    }

    #[test]
    fn not_taken_conditional_jump_continues_with_straight_code() {
        let code = program(&[
            &[0x74, 0x7E],
            &[INCREMENT_AX; STRAIGHT_CODE_LENGTH],
            &[0xE2, 0x7E],
            &[INCREMENT_DX; STRAIGHT_CODE_LENGTH],
            &[HALT],
        ]);
        let state = run(&code, 1, 0);
        assert_counters(&state, 0);
    }

    #[test]
    fn not_taken_loop_resumes_prefetching() {
        let code = program(&[
            &[0xE2, 0x7E],
            &[INCREMENT_AX; STRAIGHT_CODE_LENGTH],
            &[0xE1, 0x7E],
            &[INCREMENT_DX; STRAIGHT_CODE_LENGTH],
            &[HALT],
        ]);
        let state = run(&code, 1, 0);
        assert_counters(&state, 0xFFFF);
    }

    #[test]
    fn not_taken_jcxz_continues_with_straight_code() {
        let code = program(&[
            &[0xE3, 0x7E],
            &[INCREMENT_AX; STRAIGHT_CODE_LENGTH],
            &[0xCE],
            &[INCREMENT_DX; STRAIGHT_CODE_LENGTH],
            &[HALT],
        ]);
        let state = run(&code, 5, 0);
        assert_counters(&state, 5);
    }

    #[test]
    fn not_taken_into_keeps_the_halt_of_a_decoded_sequencing_instruction() {
        let code = program(&[
            &[0xCE],
            &[0xE2, 0x7E],
            &[INCREMENT_AX; STRAIGHT_CODE_LENGTH],
            &[0xE1, 0x7E],
            &[INCREMENT_DX; STRAIGHT_CODE_LENGTH],
            &[HALT],
        ]);
        let state = run(&code, 1, 0);
        assert_counters(&state, 0xFFFF);
    }

    #[test]
    fn taken_jump_skips_the_code_before_its_target() {
        let code = program(&[
            &[0xEB, STRAIGHT_CODE_LENGTH as u8],
            &[INCREMENT_CX; STRAIGHT_CODE_LENGTH],
            &[INCREMENT_AX; STRAIGHT_CODE_LENGTH],
            &[0xE2, 0x7E],
            &[INCREMENT_DX; STRAIGHT_CODE_LENGTH],
            &[HALT],
        ]);
        let state = run(&code, 1, 0);
        assert_counters(&state, 0);
    }

    #[test]
    fn taken_into_does_not_run_the_next_instruction() {
        let code = program(&[&[0xCE], &[HALT]]);
        let mut host = RamHost::new(&code);
        host.memory[0x10..0x14].copy_from_slice(&[0x00, 0x02, 0x00, 0x00]);
        host.memory[0x200] = HALT;
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                sp: 0x8000,
                ip: PROGRAM_OFFSET,
                flags: OVERFLOW_FLAG | RESERVED_FLAG,
                ..CpuState::default()
            }
            .with_real_mode_caches(),
        );
        for _ in 0..CLOCK_LIMIT {
            cpu.clock(&mut host);
            if cpu.halted() {
                break;
            }
        }
        assert!(cpu.halted());
        assert_eq!(cpu.registers.instruction_pointer, 0x200);
        assert_eq!(cpu.state().sp, 0x7FFA);
    }

    #[test]
    fn rep_movsb_copies_over_overlapping_ranges_in_both_directions() {
        let code = [REPEAT_EQUAL, MOVE_STRING_BYTE, HALT];
        let source = [1, 2, 3, 4, 5];
        let (state, host) = run_string(
            &code,
            &source,
            &[],
            CpuState {
                cx: 4,
                si: SOURCE_AREA,
                di: SOURCE_AREA + 1,
                ..CpuState::default()
            },
        );
        assert_eq!(bytes_at(&host, SOURCE_AREA, 5), [1, 1, 1, 1, 1]);
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA + 4, SOURCE_AREA + 5)
        );

        let (state, host) = run_string(
            &code,
            &source,
            &[],
            CpuState {
                cx: 4,
                si: SOURCE_AREA + 4,
                di: SOURCE_AREA + 3,
                flags: DIRECTION_FLAG,
                ..CpuState::default()
            },
        );
        assert_eq!(bytes_at(&host, SOURCE_AREA, 5), [5; 5]);
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA, SOURCE_AREA - 1)
        );
    }

    #[test]
    fn rep_movsw_copies_over_overlapping_ranges_in_both_directions() {
        let code = [REPEAT_EQUAL, MOVE_STRING_WORD, HALT];
        let source = [0x11, 0x11, 0x22, 0x22, 0x33, 0x33, 0x44, 0x44];
        let (state, host) = run_string(
            &code,
            &source,
            &[],
            CpuState {
                cx: 3,
                si: SOURCE_AREA,
                di: SOURCE_AREA + 2,
                ..CpuState::default()
            },
        );
        assert_eq!(bytes_at(&host, SOURCE_AREA, 8), [0x11; 8]);
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA + 6, SOURCE_AREA + 8)
        );

        let (state, host) = run_string(
            &code,
            &source,
            &[],
            CpuState {
                cx: 3,
                si: SOURCE_AREA + 6,
                di: SOURCE_AREA + 4,
                flags: DIRECTION_FLAG,
                ..CpuState::default()
            },
        );
        assert_eq!(bytes_at(&host, SOURCE_AREA, 8), [0x44; 8]);
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA, SOURCE_AREA - 2)
        );
    }

    #[test]
    fn repe_cmpsb_stops_at_the_first_difference_or_after_the_count() {
        let code = [REPEAT_EQUAL, COMPARE_STRING_BYTE, HALT];
        let initial = CpuState {
            cx: 4,
            si: SOURCE_AREA,
            di: DESTINATION_AREA,
            ..CpuState::default()
        };
        let (state, _) = run_string(&code, b"ABCD", b"ABXD", initial);
        assert_eq!(
            (state.cx, state.si, state.di),
            (1, SOURCE_AREA + 3, DESTINATION_AREA + 3)
        );
        assert_eq!(state.flags & ZERO_FLAG, 0);

        let (state, _) = run_string(&code, b"ABCD", b"ABCD", initial);
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA + 4, DESTINATION_AREA + 4)
        );
        assert_eq!(state.flags & ZERO_FLAG, ZERO_FLAG);
    }

    #[test]
    fn repne_scasb_stops_at_the_match_or_after_the_count() {
        let code = [REPEAT_NOT_EQUAL, SCAN_STRING_BYTE, HALT];
        let initial = CpuState {
            ax: u16::from(b'C'),
            cx: 4,
            di: DESTINATION_AREA,
            ..CpuState::default()
        };
        let (state, _) = run_string(&code, &[], b"ABCD", initial);
        assert_eq!((state.cx, state.di), (1, DESTINATION_AREA + 3));
        assert_eq!(state.flags & ZERO_FLAG, ZERO_FLAG);

        let initial = CpuState {
            ax: u16::from(b'Z'),
            ..initial
        };
        let (state, _) = run_string(&code, &[], b"ABCD", initial);
        assert_eq!((state.cx, state.di), (0, DESTINATION_AREA + 4));
        assert_eq!(state.flags & ZERO_FLAG, 0);
    }

    #[test]
    fn repeated_strings_with_a_count_of_zero_change_nothing() {
        let initial = CpuState {
            si: SOURCE_AREA,
            di: DESTINATION_AREA,
            flags: ZERO_FLAG,
            ..CpuState::default()
        };
        let (state, host) = run_string(
            &[REPEAT_EQUAL, MOVE_STRING_BYTE, HALT],
            &[7, 8],
            &[0, 0],
            initial,
        );
        assert_eq!(bytes_at(&host, DESTINATION_AREA, 2), [0, 0]);
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA, DESTINATION_AREA)
        );

        let (state, _) = run_string(
            &[REPEAT_EQUAL, COMPARE_STRING_BYTE, HALT],
            b"A",
            b"B",
            initial,
        );
        assert_eq!(
            (state.cx, state.si, state.di),
            (0, SOURCE_AREA, DESTINATION_AREA)
        );
        assert_eq!(state.flags & ZERO_FLAG, ZERO_FLAG);
    }

    #[test]
    fn rep_stosw_continues_with_straight_code() {
        let code = program(&[
            &[REPEAT_EQUAL, STORE_STRING_WORD],
            &[INCREMENT_DX; STRAIGHT_CODE_LENGTH],
            &[HALT],
        ]);
        let (state, host) = run_string(
            &code,
            &[],
            &[],
            CpuState {
                ax: 0xABCD,
                cx: 3,
                di: DESTINATION_AREA,
                ..CpuState::default()
            },
        );
        assert_eq!(
            bytes_at(&host, DESTINATION_AREA, 6),
            [0xCD, 0xAB, 0xCD, 0xAB, 0xCD, 0xAB]
        );
        assert_eq!((state.cx, state.di), (0, DESTINATION_AREA + 6));
        assert_eq!(state.dx, STRAIGHT_CODE_LENGTH as u16);
    }

    #[test]
    fn in_and_out_move_bytes_and_words_through_the_ports() {
        let mut host = RamHost::new(&[IN_AL_IMMEDIATE, 0x40, OUT_IMMEDIATE_AL, 0x60, HALT]);
        host.ports[0x40] = 0x5A;
        let state = run_host(&mut host, CpuState::default());
        assert_eq!(state.ax, 0x005A);
        assert_eq!(host.ports[0x60], 0x5A);

        let mut host = RamHost::new(&[IN_AX_DX, INCREMENT_DX, OUT_DX_AX, HALT]);
        host.ports[0x41] = 0x34;
        host.ports[0x42] = 0x12;
        let state = run_host(
            &mut host,
            CpuState {
                dx: 0x41,
                ..CpuState::default()
            },
        );
        assert_eq!((state.ax, state.dx), (0x1234, 0x42));
        assert_eq!(host.ports[0x42..0x44], [0x34, 0x12]);
    }
}
