//! Save state of the core: capture, validation and restore at any clock.

use save_state::{StateValidationError, ValidateState};

use super::{
    Alu, BiuRequest, CycleSnapshot, ExecutionUnitState, FlushWait, InterruptEntry, Loader,
    MicroState, NO_SEGMENT_OVERRIDE, NecVx0, NecVx0Model, OPCODE_DECODE_TABLE, Operand,
    PREFETCH_QUEUE_STORAGE, READ_RESULT_CAPACITY,
};
use crate::{TState, bus_bridge::BusBridge};

/// First address past the 15-bit microcode address space.
const MICROCODE_ADDRESS_LIMIT: u16 = 0x8000;
/// Number of registers that an operand index selects within its storage kind.
const OPERAND_REGISTER_LIMIT: u8 = 8;
/// Number of segment registers.
const SEGMENT_REGISTER_LIMIT: u8 = 4;
/// Width of the widest bus cycle and transfer in bytes.
const BUS_WIDTH_LIMIT: u8 = 2;
/// Number of displacement bytes of the longest effective address.
const DISPLACEMENT_BYTE_LIMIT: u8 = 2;

save_state::runtime_state! {
    /// Complete runtime state of a `NecVx0`, also inside an instruction or a bus cycle.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct NecVx0State {
        /// Register file, indexed by `Register`.
        registers: [u16; 32],
        /// Instruction operand OP1.
        op1: Operand,
        /// Instruction operand OP2.
        op2: Operand,
        /// ALU operation selected by the instruction decoder (XI).
        decoded_alu_operation: Alu,
        /// Current opcode.
        opcode: u8,
        /// Current ModR/M byte.
        modrm: u8,
        /// Number of prefix classes of the instruction: LOCK, repeat and segment override.
        prefix_count: u8,
        /// Word operand width.
        word_size: bool,
        /// The microcode requested the end of the instruction (E).
        end_requested: bool,
        /// BUSY input.
        busy_pin: bool,
        /// Constant source K of the microcode.
        k: u16,
        /// Address of the next microcode word.
        micro_address: u16,
        /// Clocks since reset.
        clocks: u64,
        /// Microcode words completed since reset.
        micro_steps: u64,
        /// The loader took the first byte of the current instruction.
        instruction_started: bool,
        /// A single instruction CPU retired its instruction.
        instruction_done: bool,
        /// Pins and markers of the last captured clock.
        pins: CycleSnapshot,
        /// CPU model.
        model: NecVx0Model,
        /// The CPU runs a single instruction.
        single_instruction: bool,
        /// The CPU is halted.
        halted: bool,
        /// A FLAGS write may set or clear the mode flag.
        mode_flag_writable: bool,
        /// Instructions retired since reset.
        instruction_count: u64,
        /// IP of the current instruction.
        instruction_start_ip: u16,
        /// CS of the current instruction.
        instruction_start_cs: u16,
        /// First clock of the HALT bus status, while the BIU has yet to announce the halt.
        halt_bus_earliest: Option<u64>,
        /// Clock at which the halted CPU wakes up.
        halt_wake_clock: Option<u64>,
        /// T-state of the HALT bus status.
        halt_phase: TState,
        /// Clocks until a halted CPU suspends prefetching.
        halt_fetch_clocks: u8,
        /// Clocks from the wake up by INTR to the next prefetch, zero without such a wake up.
        halt_refill_delay: u8,
        halt_nmi_wait: bool,
        /// A segment transfer holds off interrupts until the next instruction starts.
        segment_shadow: bool,
        /// The current sequence is an interrupt entry.
        interrupt_entry: bool,
        /// The current instruction runs in native mode.
        instruction_native: bool,
        /// INTR input of the current clock.
        intr_line: bool,
        /// NMI input level.
        nmi_line: bool,
        /// Latched NMI request.
        nmi_pending: bool,
        /// NMI request latched at the end of the last clock.
        nmi_sampled: bool,
        /// NMI request latched one clock before `nmi_sampled`.
        nmi_at_retirement: bool,
        /// INTR input of the last clock.
        intr_sampled: bool,
        /// FLAGS value that the next clock writes to the register.
        flags_writeback: Option<u16>,
        /// FLAGS register at the start of the clock, before the write back. The decoder reads IF and
        /// TF from it.
        decode_flags: u16,
        /// Event selected for the next instruction boundary, or `None` before the selection.
        boundary_interrupt: Option<InterruptEntry>,
        /// TF at the selection of the boundary event.
        boundary_trap_flag: bool,
        /// The instruction boundary accepts INTR.
        boundary_irq_enabled: bool,
        /// Clock of the selection of the boundary event.
        boundary_sample_clock: u64,
        /// A single step trap is due at the next boundary.
        trap_pending: bool,
        /// The current instruction started with TF set.
        instruction_trap: bool,
        /// Step of the instruction loader.
        loader: Loader,
        /// Write data state of the execution unit.
        execution_unit: ExecutionUnitState,
        /// The execution unit waits for a BIU event.
        execution_unit_suspended: bool,
        /// Run state of the microcode sequencer.
        micro_state: MicroState,
        /// A microcode jump inserts an idle clock.
        micro_branch_delay: bool,
        /// The operand bus was busy when the microcode requested the end.
        operand_busy_at_e: bool,
        /// A finished repeated ALU operation inserts an idle clock.
        alu_repeat_delay: bool,
        /// Queue bytes the microcode waits for.
        waiting_queue_bytes: u32,
        /// Index of the decode entry of the current opcode.
        decode_index: Option<u16>,
        /// A 0F or ED prefix selects the extended opcode table.
        extended_opcode: bool,
        /// Prefetching is suspended.
        prefetch_suspended: bool,
        /// LOCK prefix active.
        locked: bool,
        /// LOCK output of the prefix, held until the next first byte or interrupt.
        prefix_lock_held: bool,
        /// LOCK output of the interrupt acknowledge cycles.
        interrupt_lock: bool,
        /// OPR holds data that the execution unit or the BIU has yet to take.
        opr_valid: bool,
        /// The BIU holds the data of the active write.
        write_data_ready: bool,
        /// An F word requested OPR before the read completed.
        opr_latch_pending: bool,
        /// Data of the active write.
        write_data: u16,
        /// An execution unit transfer is active in the BIU.
        request_pending: bool,
        /// The bus accepted the last bytes of the active write.
        request_write_accepted: bool,
        /// Clocks until the active request may win arbitration.
        request_delay: u32,
        /// Remaining request delay at or below which the active request reserves the bus.
        request_reserve_delay: u32,
        /// Active execution unit transfer.
        active_request: BiuRequest,
        /// Transfer waiting behind the active one.
        queued_request: BiuRequest,
        /// A transfer waits behind the active one.
        request_queued: bool,
        /// Setup delay of the queued transfer.
        queued_request_delay: u32,
        /// Data of the queued write.
        queued_write_data: u16,
        /// The data of the queued write is ready.
        queued_write_data_ready: bool,
        /// The queued write takes its data from the active read.
        queued_forward_read: bool,
        /// Every unsegmented transfer until the instruction state is cleared reads the interrupt
        /// vector table.
        vector_access: bool,
        /// The bus cycle is an interrupt acknowledge.
        bus_inta: bool,
        /// The bus cycle is an instruction fetch.
        bus_prefetch: bool,
        /// The bus cycle writes.
        bus_write: bool,
        /// The bus cycle accesses I/O.
        bus_io: bool,
        /// BHE pin level.
        bhe_pin: bool,
        /// Opcode of the repeat prefix, or zero.
        repeat_prefix: u8,
        /// Segment register of the override prefix, or `NO_SEGMENT_OVERRIDE`.
        segment_override: u8,
        /// Default segment register of the effective address.
        default_segment: u8,
        /// Number of displacement bytes.
        displacement_bytes: u8,
        /// Displacement bytes taken so far.
        displacement_read: u8,
        /// Remaining clocks of the effective address setup.
        ea_delay: u8,
        /// Last clocks of the effective address setup that reserve the bus.
        ea_reserved_clocks: u8,
        /// The loader waited for a displacement byte.
        displacement_stalled: bool,
        /// The effective address setup already requested the operand write.
        ea_write_prepared: bool,
        /// Displacement of the effective address.
        displacement: u16,
        /// Effective address of the memory operand.
        effective_address: u16,
        /// Prefetch pointer.
        pfp: u16,
        /// Clocks until a prefetch may start.
        prefetch_start_delay: u32,
        /// Counter of queue flushes.
        fetch_generation: u32,
        /// Flush counter value at the start of the fetch on the bus.
        bus_generation: u32,
        /// Clocks until a SUSP request reaches the BIU.
        suspend_delay: u32,
        /// The bus cycle ran a wait state in this clock.
        wait_clock: bool,
        /// The last bus cycle ran a wait state.
        bus_cycle_waited: bool,
        /// The end of the fetch on the bus starts the refill of the queue.
        refill_after_fetch: bool,
        /// The microcode waited for a write before this word.
        write_waited: bool,
        /// The microcode waited for a write before the last word and continued in sequence.
        write_lookahead: bool,
        /// The ModR/M entry decode inserts an idle clock.
        group_decode_delay: bool,
        /// Data of the completed fetch before it enters the queue.
        pending_prefetch_data: u16,
        /// Bytes of the completed fetch before they enter the queue.
        pending_prefetch_bytes: u8,
        /// Clocks until the completed fetch enters the queue.
        prefetch_publish_delay: u8,
        /// Address of the microcode word after the current one.
        next_micro_address: u16,
        /// Latched ALU operation.
        alu_operation: Alu,
        /// Decimal or ASCII adjust in progress, else `Alu::Pass`.
        adjust_kind: Alu,
        /// Carry result of the adjust.
        adjust_carry: bool,
        /// Auxiliary carry result of the adjust.
        adjust_auxiliary: bool,
        /// Register file slot of the ALU temporary operand.
        alu_temporary: usize,
        /// Each SIGMA evaluation writes the flags.
        alu_commit_flags_on_sigma: bool,
        /// Zero condition of the last ALU result.
        alu_zero: bool,
        /// The partial remainder of the division is negative.
        division_negative: bool,
        /// High part of the partial remainder.
        division_high: i32,
        /// Flags of the last ALU result.
        alu_flags: u16,
        /// Flags the last ALU operation writes.
        alu_flag_mask: u16,
        /// TMPB of the last ALU evaluation.
        alu_old_tmp_b: u16,
        /// The operand of the absolute value was negative.
        absolute_negative: bool,
        /// Recorded result sign of a signed multiply or divide, or the BCD string zero accumulator.
        positive_or_nonzero: bool,
        /// Storage of the prefetch queue.
        prefetch_queue: [u8; PREFETCH_QUEUE_STORAGE],
        /// Queue status QS1:QS0 of the current clock.
        queue_status: u8,
        /// Byte reported with the queue status.
        queue_byte: u8,
        /// Queue status of the next clock.
        next_queue_status: u8,
        /// Byte reported with the queue status of the next clock.
        next_queue_byte: u8,
        /// Storage slot of the front byte.
        prefetch_head: usize,
        /// Number of queued bytes.
        prefetch_count: usize,
        /// T-state of the bus.
        t_state: TState,
        /// Width of the bus cycle in bytes.
        bus_bytes: u8,
        /// Bytes of the active request already transferred.
        request_bytes_completed: u8,
        /// Segment register number of the bus cycle.
        bus_segment: u8,
        /// Idle bus clocks, saturated at 2.
        bus_idle_clocks: u8,
        /// Clock of the last IND write.
        index_write_clock: u64,
        /// Clock of the last OPR write.
        opr_clock: u64,
        /// Clock of the last CS write.
        previous_cs: u16,
        cs_clock: u64,
        /// Clock of the last IP read.
        pc_read_clock: u64,
        /// The last CS write came from OPR.
        cs_transfer_pending: bool,
        /// Condition that completes the pending queue flush.
        flush_wait: FlushWait,
        /// The interrupt entry runs while the flush is pending.
        flush_overlaps_interrupt: bool,
        /// A SUSP request follows the pending flush.
        suspend_after_flush: bool,
        /// The pending flush takes its target from OPR.
        flush_from_operand: bool,
        /// The pending flush takes its target from SIGMA.
        flush_from_alu: bool,
        /// Clocks until the pending flush may complete.
        flush_delay: u8,
        /// Target IP of the pending flush.
        flush_ip: u16,
        /// IND holds an address no request has used.
        index_pending: bool,
        /// Address of the bus cycle.
        bus_address: u32,
        /// Multiplexed address and data bus.
        multiplexed: u32,
        /// Data of the bus cycle.
        bus_value: u16,
        /// Data the active read has collected.
        request_read_data: u16,
        /// Completed read results.
        read_results: [u16; READ_RESULT_CAPACITY],
        /// Slot of the oldest read result.
        read_head: usize,
        /// Number of read results.
        read_count: usize,
        /// Bus cycle state and latched requests of the `common::Bus` bridge.
        bus_bridge: BusBridge,
    }
}

impl NecVx0State {
    /// Returns the bytes of the code fetch on the bus that the queue still has to take.
    fn fetch_bytes_in_flight(&self) -> usize {
        if self.t_state != TState::TIdle
            && self.bus_prefetch
            && self.bus_generation == self.fetch_generation
        {
            usize::from(self.bus_bytes)
        } else {
            0
        }
    }
}

/// Model and single instruction run mode of the core that a state restores into.
type RestoreContext = (NecVx0Model, bool);

impl ValidateState<RestoreContext> for NecVx0State {
    fn validate_state(&self, context: &RestoreContext) -> Result<(), StateValidationError> {
        let (model, single_instruction) = *context;
        if self.model != model {
            return Err(StateValidationError::new(
                "V20/V30 state is of another model",
            ));
        }
        if self.single_instruction != single_instruction {
            return Err(StateValidationError::new(
                "V20/V30 state is of another run mode",
            ));
        }
        if self.bus_bytes > BUS_WIDTH_LIMIT
            || (self.t_state != TState::TIdle && self.bus_bytes == 0)
        {
            return Err(StateValidationError::new(
                "V20/V30 bus cycle width is invalid",
            ));
        }
        let capacity = self.model.queue_capacity();
        if self.prefetch_head >= PREFETCH_QUEUE_STORAGE
            || self.prefetch_count > capacity
            || self.pending_prefetch_bytes > BUS_WIDTH_LIMIT
            || self.prefetch_count
                + usize::from(self.pending_prefetch_bytes)
                + self.fetch_bytes_in_flight()
                > capacity
        {
            return Err(StateValidationError::new(
                "V20/V30 prefetch queue is past its capacity",
            ));
        }
        if self.waiting_queue_bytes as usize > capacity {
            return Err(StateValidationError::new(
                "V20/V30 queue wait exceeds the queue",
            ));
        }
        if self.read_head >= READ_RESULT_CAPACITY {
            return Err(StateValidationError::new(
                "V20/V30 read result slot is invalid",
            ));
        }
        if self.active_request.bytes > BUS_WIDTH_LIMIT
            || self.queued_request.bytes > BUS_WIDTH_LIMIT
            || self.request_bytes_completed > self.active_request.bytes
            || (self.request_pending && self.request_bytes_completed == self.active_request.bytes)
            || (self.request_queued && self.queued_request.bytes == 0)
            || (self.t_state != TState::TIdle
                && !self.bus_prefetch
                && self.request_bytes_completed + self.bus_bytes > self.active_request.bytes)
        {
            return Err(StateValidationError::new(
                "V20/V30 transfer byte count is invalid",
            ));
        }
        if self.active_request.segment >= SEGMENT_REGISTER_LIMIT
            || self.queued_request.segment >= SEGMENT_REGISTER_LIMIT
            || self.bus_segment >= SEGMENT_REGISTER_LIMIT
            || self.default_segment >= SEGMENT_REGISTER_LIMIT
            || (self.segment_override >= SEGMENT_REGISTER_LIMIT
                && self.segment_override != NO_SEGMENT_OVERRIDE)
        {
            return Err(StateValidationError::new(
                "V20/V30 segment register is invalid",
            ));
        }
        if self.op1.index >= OPERAND_REGISTER_LIMIT
            || self.op2.index >= OPERAND_REGISTER_LIMIT
            || self.alu_temporary >= self.registers.len()
        {
            return Err(StateValidationError::new(
                "V20/V30 register index is invalid",
            ));
        }
        if self.displacement_bytes > DISPLACEMENT_BYTE_LIMIT
            || self.displacement_read > self.displacement_bytes
            || (self.loader == Loader::Displacement
                && self.displacement_read == self.displacement_bytes)
        {
            return Err(StateValidationError::new(
                "V20/V30 displacement byte count is invalid",
            ));
        }
        if self
            .decode_index
            .is_some_and(|index| usize::from(index) >= OPCODE_DECODE_TABLE.len())
        {
            return Err(StateValidationError::new("V20/V30 decode entry is invalid"));
        }
        if self.micro_address >= MICROCODE_ADDRESS_LIMIT
            || self.next_micro_address >= MICROCODE_ADDRESS_LIMIT
        {
            return Err(StateValidationError::new(
                "V20/V30 microcode address is invalid",
            ));
        }
        self.bus_bridge.validate_state(&())
    }
}

impl NecVx0 {
    /// Captures the complete runtime state at the current clock.
    pub fn capture_state(&self) -> NecVx0State {
        let Self {
            registers,
            op1,
            op2,
            decoded_alu_operation,
            opcode,
            modrm,
            prefix_count,
            word_size,
            end_requested,
            busy_pin,
            k,
            micro_address,
            clocks,
            micro_steps,
            instruction_started,
            instruction_done,
            pins,
            model,
            single_instruction,
            halted,
            mode_flag_writable,
            instruction_count,
            instruction_start_ip,
            instruction_start_cs,
            halt_bus_earliest,
            halt_wake_clock,
            halt_phase,
            halt_fetch_clocks,
            halt_refill_delay,
            halt_nmi_wait,
            segment_shadow,
            interrupt_entry,
            instruction_native,
            intr_line,
            nmi_line,
            nmi_pending,
            nmi_sampled,
            nmi_at_retirement,
            intr_sampled,
            flags_writeback,
            decode_flags,
            boundary_interrupt,
            boundary_trap_flag,
            boundary_irq_enabled,
            boundary_sample_clock,
            trap_pending,
            instruction_trap,
            loader,
            execution_unit,
            execution_unit_suspended,
            micro_state,
            micro_branch_delay,
            operand_busy_at_e,
            alu_repeat_delay,
            waiting_queue_bytes,
            decode_index,
            extended_opcode,
            prefetch_suspended,
            locked,
            prefix_lock_held,
            interrupt_lock,
            opr_valid,
            write_data_ready,
            opr_latch_pending,
            write_data,
            request_pending,
            request_write_accepted,
            request_delay,
            request_reserve_delay,
            active_request,
            queued_request,
            request_queued,
            queued_request_delay,
            queued_write_data,
            queued_write_data_ready,
            queued_forward_read,
            vector_access,
            bus_inta,
            bus_prefetch,
            bus_write,
            bus_io,
            bhe_pin,
            repeat_prefix,
            segment_override,
            default_segment,
            displacement_bytes,
            displacement_read,
            ea_delay,
            ea_reserved_clocks,
            displacement_stalled,
            ea_write_prepared,
            displacement,
            effective_address,
            pfp,
            prefetch_start_delay,
            fetch_generation,
            bus_generation,
            suspend_delay,
            wait_clock,
            bus_cycle_waited,
            refill_after_fetch,
            write_waited,
            write_lookahead,
            group_decode_delay,
            pending_prefetch_data,
            pending_prefetch_bytes,
            prefetch_publish_delay,
            next_micro_address,
            alu_operation,
            adjust_kind,
            adjust_carry,
            adjust_auxiliary,
            alu_temporary,
            alu_commit_flags_on_sigma,
            alu_zero,
            division_negative,
            division_high,
            alu_flags,
            alu_flag_mask,
            alu_old_tmp_b,
            absolute_negative,
            positive_or_nonzero,
            prefetch_queue,
            queue_status,
            queue_byte,
            next_queue_status,
            next_queue_byte,
            prefetch_head,
            prefetch_count,
            t_state,
            bus_bytes,
            request_bytes_completed,
            bus_segment,
            bus_idle_clocks,
            index_write_clock,
            opr_clock,
            previous_cs,
            cs_clock,
            pc_read_clock,
            cs_transfer_pending,
            flush_wait,
            flush_overlaps_interrupt,
            suspend_after_flush,
            flush_from_operand,
            flush_from_alu,
            flush_delay,
            flush_ip,
            index_pending,
            bus_address,
            multiplexed,
            bus_value,
            request_read_data,
            read_results,
            read_head,
            read_count,
            bus_bridge,
        } = self;
        NecVx0State {
            registers: *registers,
            op1: *op1,
            op2: *op2,
            decoded_alu_operation: *decoded_alu_operation,
            opcode: *opcode,
            modrm: *modrm,
            prefix_count: *prefix_count,
            word_size: *word_size,
            end_requested: *end_requested,
            busy_pin: *busy_pin,
            k: *k,
            micro_address: *micro_address,
            clocks: *clocks,
            micro_steps: *micro_steps,
            instruction_started: *instruction_started,
            instruction_done: *instruction_done,
            pins: *pins,
            model: *model,
            single_instruction: *single_instruction,
            halted: *halted,
            mode_flag_writable: *mode_flag_writable,
            instruction_count: *instruction_count,
            instruction_start_ip: *instruction_start_ip,
            instruction_start_cs: *instruction_start_cs,
            halt_bus_earliest: *halt_bus_earliest,
            halt_wake_clock: *halt_wake_clock,
            halt_phase: *halt_phase,
            halt_fetch_clocks: *halt_fetch_clocks,
            halt_refill_delay: *halt_refill_delay,
            halt_nmi_wait: *halt_nmi_wait,
            segment_shadow: *segment_shadow,
            interrupt_entry: *interrupt_entry,
            instruction_native: *instruction_native,
            intr_line: *intr_line,
            nmi_line: *nmi_line,
            nmi_pending: *nmi_pending,
            nmi_sampled: *nmi_sampled,
            nmi_at_retirement: *nmi_at_retirement,
            intr_sampled: *intr_sampled,
            flags_writeback: *flags_writeback,
            decode_flags: *decode_flags,
            boundary_interrupt: *boundary_interrupt,
            boundary_trap_flag: *boundary_trap_flag,
            boundary_irq_enabled: *boundary_irq_enabled,
            boundary_sample_clock: *boundary_sample_clock,
            trap_pending: *trap_pending,
            instruction_trap: *instruction_trap,
            loader: *loader,
            execution_unit: *execution_unit,
            execution_unit_suspended: *execution_unit_suspended,
            micro_state: *micro_state,
            micro_branch_delay: *micro_branch_delay,
            operand_busy_at_e: *operand_busy_at_e,
            alu_repeat_delay: *alu_repeat_delay,
            waiting_queue_bytes: *waiting_queue_bytes,
            decode_index: *decode_index,
            extended_opcode: *extended_opcode,
            prefetch_suspended: *prefetch_suspended,
            locked: *locked,
            prefix_lock_held: *prefix_lock_held,
            interrupt_lock: *interrupt_lock,
            opr_valid: *opr_valid,
            write_data_ready: *write_data_ready,
            opr_latch_pending: *opr_latch_pending,
            write_data: *write_data,
            request_pending: *request_pending,
            request_write_accepted: *request_write_accepted,
            request_delay: *request_delay,
            request_reserve_delay: *request_reserve_delay,
            active_request: *active_request,
            queued_request: *queued_request,
            request_queued: *request_queued,
            queued_request_delay: *queued_request_delay,
            queued_write_data: *queued_write_data,
            queued_write_data_ready: *queued_write_data_ready,
            queued_forward_read: *queued_forward_read,
            vector_access: *vector_access,
            bus_inta: *bus_inta,
            bus_prefetch: *bus_prefetch,
            bus_write: *bus_write,
            bus_io: *bus_io,
            bhe_pin: *bhe_pin,
            repeat_prefix: *repeat_prefix,
            segment_override: *segment_override,
            default_segment: *default_segment,
            displacement_bytes: *displacement_bytes,
            displacement_read: *displacement_read,
            ea_delay: *ea_delay,
            ea_reserved_clocks: *ea_reserved_clocks,
            displacement_stalled: *displacement_stalled,
            ea_write_prepared: *ea_write_prepared,
            displacement: *displacement,
            effective_address: *effective_address,
            pfp: *pfp,
            prefetch_start_delay: *prefetch_start_delay,
            fetch_generation: *fetch_generation,
            bus_generation: *bus_generation,
            suspend_delay: *suspend_delay,
            wait_clock: *wait_clock,
            bus_cycle_waited: *bus_cycle_waited,
            refill_after_fetch: *refill_after_fetch,
            write_waited: *write_waited,
            write_lookahead: *write_lookahead,
            group_decode_delay: *group_decode_delay,
            pending_prefetch_data: *pending_prefetch_data,
            pending_prefetch_bytes: *pending_prefetch_bytes,
            prefetch_publish_delay: *prefetch_publish_delay,
            next_micro_address: *next_micro_address,
            alu_operation: *alu_operation,
            adjust_kind: *adjust_kind,
            adjust_carry: *adjust_carry,
            adjust_auxiliary: *adjust_auxiliary,
            alu_temporary: *alu_temporary,
            alu_commit_flags_on_sigma: *alu_commit_flags_on_sigma,
            alu_zero: *alu_zero,
            division_negative: *division_negative,
            division_high: *division_high,
            alu_flags: *alu_flags,
            alu_flag_mask: *alu_flag_mask,
            alu_old_tmp_b: *alu_old_tmp_b,
            absolute_negative: *absolute_negative,
            positive_or_nonzero: *positive_or_nonzero,
            prefetch_queue: *prefetch_queue,
            queue_status: *queue_status,
            queue_byte: *queue_byte,
            next_queue_status: *next_queue_status,
            next_queue_byte: *next_queue_byte,
            prefetch_head: *prefetch_head,
            prefetch_count: *prefetch_count,
            t_state: *t_state,
            bus_bytes: *bus_bytes,
            request_bytes_completed: *request_bytes_completed,
            bus_segment: *bus_segment,
            bus_idle_clocks: *bus_idle_clocks,
            index_write_clock: *index_write_clock,
            opr_clock: *opr_clock,
            previous_cs: *previous_cs,
            cs_clock: *cs_clock,
            pc_read_clock: *pc_read_clock,
            cs_transfer_pending: *cs_transfer_pending,
            flush_wait: *flush_wait,
            flush_overlaps_interrupt: *flush_overlaps_interrupt,
            suspend_after_flush: *suspend_after_flush,
            flush_from_operand: *flush_from_operand,
            flush_from_alu: *flush_from_alu,
            flush_delay: *flush_delay,
            flush_ip: *flush_ip,
            index_pending: *index_pending,
            bus_address: *bus_address,
            multiplexed: *multiplexed,
            bus_value: *bus_value,
            request_read_data: *request_read_data,
            read_results: *read_results,
            read_head: *read_head,
            read_count: *read_count,
            bus_bridge: *bus_bridge,
        }
    }

    /// Validates `state` against the model and the run mode of the core and replaces the
    /// runtime state with it. The core keeps its state when the validation fails.
    pub fn restore_state(&mut self, state: NecVx0State) -> Result<(), StateValidationError> {
        let context = (self.model, self.single_instruction);
        save_state::restore_root(self, state, &context)
    }
}

impl save_state::AfterRestore for NecVx0 {
    fn after_restore(&mut self) {}
}

impl save_state::RestoreTarget for NecVx0 {
    type State = NecVx0State;
    type ValidationContext = RestoreContext;

    fn replace_state(&mut self, state: Self::State) {
        let NecVx0State {
            registers,
            op1,
            op2,
            decoded_alu_operation,
            opcode,
            modrm,
            prefix_count,
            word_size,
            end_requested,
            busy_pin,
            k,
            micro_address,
            clocks,
            micro_steps,
            instruction_started,
            instruction_done,
            pins,
            model,
            single_instruction,
            halted,
            mode_flag_writable,
            instruction_count,
            instruction_start_ip,
            instruction_start_cs,
            halt_bus_earliest,
            halt_wake_clock,
            halt_phase,
            halt_fetch_clocks,
            halt_refill_delay,
            halt_nmi_wait,
            segment_shadow,
            interrupt_entry,
            instruction_native,
            intr_line,
            nmi_line,
            nmi_pending,
            nmi_sampled,
            nmi_at_retirement,
            intr_sampled,
            flags_writeback,
            decode_flags,
            boundary_interrupt,
            boundary_trap_flag,
            boundary_irq_enabled,
            boundary_sample_clock,
            trap_pending,
            instruction_trap,
            loader,
            execution_unit,
            execution_unit_suspended,
            micro_state,
            micro_branch_delay,
            operand_busy_at_e,
            alu_repeat_delay,
            waiting_queue_bytes,
            decode_index,
            extended_opcode,
            prefetch_suspended,
            locked,
            prefix_lock_held,
            interrupt_lock,
            opr_valid,
            write_data_ready,
            opr_latch_pending,
            write_data,
            request_pending,
            request_write_accepted,
            request_delay,
            request_reserve_delay,
            active_request,
            queued_request,
            request_queued,
            queued_request_delay,
            queued_write_data,
            queued_write_data_ready,
            queued_forward_read,
            vector_access,
            bus_inta,
            bus_prefetch,
            bus_write,
            bus_io,
            bhe_pin,
            repeat_prefix,
            segment_override,
            default_segment,
            displacement_bytes,
            displacement_read,
            ea_delay,
            ea_reserved_clocks,
            displacement_stalled,
            ea_write_prepared,
            displacement,
            effective_address,
            pfp,
            prefetch_start_delay,
            fetch_generation,
            bus_generation,
            suspend_delay,
            wait_clock,
            bus_cycle_waited,
            refill_after_fetch,
            write_waited,
            write_lookahead,
            group_decode_delay,
            pending_prefetch_data,
            pending_prefetch_bytes,
            prefetch_publish_delay,
            next_micro_address,
            alu_operation,
            adjust_kind,
            adjust_carry,
            adjust_auxiliary,
            alu_temporary,
            alu_commit_flags_on_sigma,
            alu_zero,
            division_negative,
            division_high,
            alu_flags,
            alu_flag_mask,
            alu_old_tmp_b,
            absolute_negative,
            positive_or_nonzero,
            prefetch_queue,
            queue_status,
            queue_byte,
            next_queue_status,
            next_queue_byte,
            prefetch_head,
            prefetch_count,
            t_state,
            bus_bytes,
            request_bytes_completed,
            bus_segment,
            bus_idle_clocks,
            index_write_clock,
            opr_clock,
            previous_cs,
            cs_clock,
            pc_read_clock,
            cs_transfer_pending,
            flush_wait,
            flush_overlaps_interrupt,
            suspend_after_flush,
            flush_from_operand,
            flush_from_alu,
            flush_delay,
            flush_ip,
            index_pending,
            bus_address,
            multiplexed,
            bus_value,
            request_read_data,
            read_results,
            read_head,
            read_count,
            bus_bridge,
        } = state;
        *self = Self {
            registers,
            op1,
            op2,
            decoded_alu_operation,
            opcode,
            modrm,
            prefix_count,
            word_size,
            end_requested,
            busy_pin,
            k,
            micro_address,
            clocks,
            micro_steps,
            instruction_started,
            instruction_done,
            pins,
            model,
            single_instruction,
            halted,
            mode_flag_writable,
            instruction_count,
            instruction_start_ip,
            instruction_start_cs,
            halt_bus_earliest,
            halt_wake_clock,
            halt_phase,
            halt_fetch_clocks,
            halt_refill_delay,
            halt_nmi_wait,
            segment_shadow,
            interrupt_entry,
            instruction_native,
            intr_line,
            nmi_line,
            nmi_pending,
            nmi_sampled,
            nmi_at_retirement,
            intr_sampled,
            flags_writeback,
            decode_flags,
            boundary_interrupt,
            boundary_trap_flag,
            boundary_irq_enabled,
            boundary_sample_clock,
            trap_pending,
            instruction_trap,
            loader,
            execution_unit,
            execution_unit_suspended,
            micro_state,
            micro_branch_delay,
            operand_busy_at_e,
            alu_repeat_delay,
            waiting_queue_bytes,
            decode_index,
            extended_opcode,
            prefetch_suspended,
            locked,
            prefix_lock_held,
            interrupt_lock,
            opr_valid,
            write_data_ready,
            opr_latch_pending,
            write_data,
            request_pending,
            request_write_accepted,
            request_delay,
            request_reserve_delay,
            active_request,
            queued_request,
            request_queued,
            queued_request_delay,
            queued_write_data,
            queued_write_data_ready,
            queued_forward_read,
            vector_access,
            bus_inta,
            bus_prefetch,
            bus_write,
            bus_io,
            bhe_pin,
            repeat_prefix,
            segment_override,
            default_segment,
            displacement_bytes,
            displacement_read,
            ea_delay,
            ea_reserved_clocks,
            displacement_stalled,
            ea_write_prepared,
            displacement,
            effective_address,
            pfp,
            prefetch_start_delay,
            fetch_generation,
            bus_generation,
            suspend_delay,
            wait_clock,
            bus_cycle_waited,
            refill_after_fetch,
            write_waited,
            write_lookahead,
            group_decode_delay,
            pending_prefetch_data,
            pending_prefetch_bytes,
            prefetch_publish_delay,
            next_micro_address,
            alu_operation,
            adjust_kind,
            adjust_carry,
            adjust_auxiliary,
            alu_temporary,
            alu_commit_flags_on_sigma,
            alu_zero,
            division_negative,
            division_high,
            alu_flags,
            alu_flag_mask,
            alu_old_tmp_b,
            absolute_negative,
            positive_or_nonzero,
            prefetch_queue,
            queue_status,
            queue_byte,
            next_queue_status,
            next_queue_byte,
            prefetch_head,
            prefetch_count,
            t_state,
            bus_bytes,
            request_bytes_completed,
            bus_segment,
            bus_idle_clocks,
            index_write_clock,
            opr_clock,
            previous_cs,
            cs_clock,
            pc_read_clock,
            cs_transfer_pending,
            flush_wait,
            flush_overlaps_interrupt,
            suspend_after_flush,
            flush_from_operand,
            flush_from_alu,
            flush_delay,
            flush_ip,
            index_pending,
            bus_address,
            multiplexed,
            bus_value,
            request_read_data,
            read_results,
            read_head,
            read_count,
            bus_bridge,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BusStatus,
        necvx0::{
            OperandKind,
            test_support::{
                AccessKind, IRQ_VECTOR, MODELS, RETURN_HANDLER_SEGMENT, TestBus,
                assert_same_accesses, run_like_machine, setup,
            },
        },
    };

    /// Program with memory accesses, I/O, an interrupt window and a HLT: STI,
    /// MOV AX,1234h, MOV [0600h],AX, IN AL,41h, OUT 43h,AL, ADD [0600h],AX, HLT.
    const PROGRAM: [u8; 16] = [
        0xFB, 0xB8, 0x34, 0x12, 0xA3, 0x00, 0x06, 0xE4, 0x41, 0xE6, 0x43, 0x01, 0x06, 0x00, 0x06,
        0xF4,
    ];
    /// Cycle at which INTR rises.
    const IRQ_CYCLE: u64 = 40;
    /// Stop clocks of the round trip, one past the last.
    const STOP_CLOCKS: u64 = 300;
    /// Clocks that both cores run after the stop.
    const FURTHER_CLOCKS: u64 = 100;
    /// Clocks of one run slice.
    const SLICE: u64 = 1000;

    /// Creates the core and the bus of the round trip program for `model`.
    fn program_setup(model: NecVx0Model) -> (NecVx0, TestBus) {
        let (cpu, mut bus) = setup(model, &PROGRAM);
        bus.set_vector(IRQ_VECTOR, RETURN_HANDLER_SEGMENT);
        bus.interrupts.raise(IRQ_CYCLE, IRQ_VECTOR);
        (cpu, bus)
    }

    /// Returns a V20 that ran the round trip program for 20 clocks and its captured state.
    fn running_state() -> (NecVx0, NecVx0State) {
        let (mut cpu, mut bus) = program_setup(NecVx0Model::V20);
        run_like_machine(&mut cpu, &mut bus, 20, SLICE);
        let state = cpu.capture_state();
        (cpu, state)
    }

    #[test]
    fn state_round_trips_at_every_clock() {
        for model in MODELS {
            let (mut cpu, mut bus) = program_setup(model);
            run_like_machine(&mut cpu, &mut bus, STOP_CLOCKS, SLICE);
            assert!(cpu.halted(), "{model:?} halts within the stop clocks");
            for kind in [
                AccessKind::Write,
                AccessKind::IoRead,
                AccessKind::IoWrite,
                AccessKind::Acknowledge,
            ] {
                assert!(
                    bus.accesses.iter().any(|access| access.kind == kind),
                    "{model:?} runs a {kind:?} access"
                );
            }

            for stop in 0..STOP_CLOCKS {
                let context = format!("{model:?} stop {stop}");
                let (mut original, mut original_bus) = program_setup(model);
                let (mut scratch, mut restored_bus) = program_setup(model);
                run_like_machine(&mut original, &mut original_bus, stop, SLICE);
                run_like_machine(&mut scratch, &mut restored_bus, stop, SLICE);

                let encoded = save_state::encode_runtime_state(&original.capture_state());
                let decoded: NecVx0State =
                    save_state::decode_runtime_state(&encoded, 0).expect(&context);
                let mut restored = NecVx0::new(model);
                restored.restore_state(decoded).expect(&context);
                assert_eq!(restored, original, "{context}");

                let end = stop + FURTHER_CLOCKS;
                run_like_machine(&mut original, &mut original_bus, end, SLICE);
                run_like_machine(&mut restored, &mut restored_bus, end, SLICE);
                assert_eq!(restored, original, "{context}");
                assert!(
                    restored_bus.memory == original_bus.memory,
                    "{context}: memory differs"
                );
                assert_same_accesses(&restored_bus.accesses, &original_bus.accesses, &context);
                assert_eq!(
                    restored_bus.interrupts.acknowledge_cycles,
                    original_bus.interrupts.acknowledge_cycles,
                    "{context}"
                );
            }
        }
    }

    #[test]
    fn restore_rejects_another_model() {
        let (_, state) = running_state();
        let mut cpu = NecVx0::new(NecVx0Model::V30);
        let before = cpu.clone();
        assert!(cpu.restore_state(state).is_err());
        assert_eq!(cpu, before);
    }

    #[test]
    fn restore_rejects_another_run_mode() {
        let (_, state) = running_state();
        let mut cpu = NecVx0::new_single_instruction(NecVx0Model::V20);
        let before = cpu.clone();
        assert!(cpu.restore_state(state).is_err());
        assert_eq!(cpu, before);
    }

    #[test]
    fn restore_rejects_invalid_state() {
        let (cpu, state) = running_state();
        let mut wide_bridge = BusBridge::new();
        wide_bridge.start_access(0, BusStatus::MemoryRead, 3);
        let one_byte_request = BiuRequest {
            bytes: 1,
            ..state.active_request
        };
        let corruptions: [(&str, NecVx0State); 29] = [
            (
                "bus width",
                NecVx0State {
                    bus_bytes: 3,
                    ..state.clone()
                },
            ),
            (
                "bus cycle without width",
                NecVx0State {
                    t_state: TState::T1,
                    bus_bytes: 0,
                    ..state.clone()
                },
            ),
            (
                "queue head",
                NecVx0State {
                    prefetch_head: PREFETCH_QUEUE_STORAGE,
                    ..state.clone()
                },
            ),
            (
                "queue length",
                NecVx0State {
                    prefetch_count: 5,
                    pending_prefetch_bytes: 0,
                    t_state: TState::TIdle,
                    ..state.clone()
                },
            ),
            (
                "pending fetch bytes",
                NecVx0State {
                    prefetch_count: 0,
                    pending_prefetch_bytes: 3,
                    t_state: TState::TIdle,
                    ..state.clone()
                },
            ),
            (
                "fetch into a full queue",
                NecVx0State {
                    prefetch_count: 4,
                    pending_prefetch_bytes: 0,
                    t_state: TState::T3,
                    bus_prefetch: true,
                    bus_bytes: 1,
                    bus_generation: state.fetch_generation,
                    ..state.clone()
                },
            ),
            (
                "queue wait",
                NecVx0State {
                    waiting_queue_bytes: 5,
                    ..state.clone()
                },
            ),
            (
                "read result slot",
                NecVx0State {
                    read_head: READ_RESULT_CAPACITY,
                    ..state.clone()
                },
            ),
            (
                "request bytes",
                NecVx0State {
                    active_request: BiuRequest {
                        bytes: 3,
                        ..state.active_request
                    },
                    ..state.clone()
                },
            ),
            (
                "queued request bytes",
                NecVx0State {
                    queued_request: BiuRequest {
                        bytes: 3,
                        ..state.queued_request
                    },
                    ..state.clone()
                },
            ),
            (
                "completed bytes past the request",
                NecVx0State {
                    active_request: one_byte_request,
                    request_bytes_completed: 2,
                    ..state.clone()
                },
            ),
            (
                "pending request without bytes left",
                NecVx0State {
                    active_request: one_byte_request,
                    request_bytes_completed: 1,
                    request_pending: true,
                    ..state.clone()
                },
            ),
            (
                "queued request without bytes",
                NecVx0State {
                    request_queued: true,
                    queued_request: BiuRequest {
                        bytes: 0,
                        ..state.queued_request
                    },
                    ..state.clone()
                },
            ),
            (
                "transfer cycle wider than the request",
                NecVx0State {
                    active_request: one_byte_request,
                    request_bytes_completed: 0,
                    request_pending: true,
                    t_state: TState::T3,
                    bus_prefetch: false,
                    bus_bytes: 2,
                    ..state.clone()
                },
            ),
            (
                "active request segment",
                NecVx0State {
                    active_request: BiuRequest {
                        segment: SEGMENT_REGISTER_LIMIT,
                        ..state.active_request
                    },
                    ..state.clone()
                },
            ),
            (
                "queued request segment",
                NecVx0State {
                    queued_request: BiuRequest {
                        segment: SEGMENT_REGISTER_LIMIT,
                        ..state.queued_request
                    },
                    ..state.clone()
                },
            ),
            (
                "default segment",
                NecVx0State {
                    default_segment: SEGMENT_REGISTER_LIMIT,
                    ..state.clone()
                },
            ),
            (
                "bus segment",
                NecVx0State {
                    bus_segment: SEGMENT_REGISTER_LIMIT,
                    ..state.clone()
                },
            ),
            (
                "segment override",
                NecVx0State {
                    segment_override: SEGMENT_REGISTER_LIMIT,
                    ..state.clone()
                },
            ),
            (
                "operand register",
                NecVx0State {
                    op1: Operand {
                        kind: OperandKind::Word,
                        index: OPERAND_REGISTER_LIMIT,
                    },
                    ..state.clone()
                },
            ),
            (
                "second operand register",
                NecVx0State {
                    op2: Operand {
                        kind: OperandKind::Byte,
                        index: OPERAND_REGISTER_LIMIT,
                    },
                    ..state.clone()
                },
            ),
            (
                "ALU temporary register",
                NecVx0State {
                    alu_temporary: 32,
                    ..state.clone()
                },
            ),
            (
                "displacement bytes",
                NecVx0State {
                    displacement_bytes: 3,
                    displacement_read: 0,
                    ..state.clone()
                },
            ),
            (
                "displacement read past its bytes",
                NecVx0State {
                    displacement_bytes: 1,
                    displacement_read: 2,
                    ..state.clone()
                },
            ),
            (
                "displacement loader without bytes left",
                NecVx0State {
                    loader: Loader::Displacement,
                    displacement_bytes: 2,
                    displacement_read: 2,
                    ..state.clone()
                },
            ),
            (
                "decode entry",
                NecVx0State {
                    decode_index: Some(OPCODE_DECODE_TABLE.len() as u16),
                    ..state.clone()
                },
            ),
            (
                "microcode address",
                NecVx0State {
                    micro_address: MICROCODE_ADDRESS_LIMIT,
                    ..state.clone()
                },
            ),
            (
                "next microcode address",
                NecVx0State {
                    next_micro_address: MICROCODE_ADDRESS_LIMIT,
                    ..state.clone()
                },
            ),
            (
                "bridge width",
                NecVx0State {
                    bus_bridge: wide_bridge,
                    ..state.clone()
                },
            ),
        ];
        for (name, corrupt) in corruptions {
            let mut target = cpu.clone();
            assert!(target.restore_state(corrupt).is_err(), "{name}");
            assert_eq!(target, cpu, "{name}");
        }
        let mut target = cpu.clone();
        assert!(target.restore_state(state).is_ok());
    }
}
