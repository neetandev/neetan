//! Save state of the core: capture, validation and restore at any clock.

use save_state::{StateValidationError, ValidateState};

use super::{
    AluInput, AluOp, BusRequest, ExecutionUnitState, INTR_PIN_ENTRY, INVALID_METHOD, Intel808x,
    Intel808xModel, MC_IMAGES, MC_INSTRUCTION_TABLE, MICROCODE_ADDRESS_LIMIT, MicrocodeState,
    NMI_ENTRY, NMI_SAMPLE_COUNT, OPCODE_CLC, OPCODE_CMC, OPCODE_STD, Segment, TRAP_ENTRY,
};
use crate::{BusStatus, PrefetchQueue, QueueReadState, TState, bus_bridge::BusBridge};

save_state::runtime_state! {
    /// Complete runtime state of an `Intel808x`, also inside an instruction or a bus cycle.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Intel808xState {
        /// Register file of the microcode datapath.
        registers: [u16; 32],
        /// Group decode flags of the instruction in progress.
        group: u32,
        /// Opcode of the instruction in progress.
        opcode: u8,
        /// ModR/M byte of the instruction in progress.
        mod_rm: u8,
        /// ALU operation selected by the microcode.
        alu: AluOp,
        /// ALU input register selected by the microcode.
        alu_input: AluInput,
        /// Carry latch of the microcode conditions.
        carry_latch: bool,
        /// The microcode word in progress is the next to last one (NX).
        nx: bool,
        /// F1 flag of a REP prefix.
        f1: bool,
        /// The REP prefix is REPNE.
        repne: bool,
        /// The last ALU result is zero in all 16 bits, independent of the operand width.
        super_zero: bool,
        /// Level of the TEST input.
        test_pin: bool,
        /// An interrupt waits for the instruction boundary.
        interrupt_pending: bool,
        /// Loop counter of the microcode.
        counter: i32,
        /// The microcode requested the next instruction (RNI).
        rni: bool,
        /// An instruction runs microcode.
        in_instruction: bool,
        /// The operation works on words.
        word_size: bool,
        /// The M operand is the ModR/M operand.
        m_is_m: bool,
        /// The ModR/M operand lies in memory.
        use_memory: bool,
        /// The memory write of the result ends the instruction.
        skip_rni: bool,
        /// Default segment of the ModR/M operand.
        segment: Segment,
        /// Segment of an override prefix.
        segment_override: Option<Segment>,
        /// Address of the next microcode word.
        microcode_pointer: u16,
        /// Return address of a microcode subroutine.
        microcode_return: u16,
        /// Run state of the microcode sequencer.
        state: MicrocodeState,
        /// Queued bytes that the execution unit sees.
        queue_bytes: usize,
        /// CPU model.
        model: Intel808xModel,
        /// Carry flag.
        carry: bool,
        /// Overflow flag.
        overflow: bool,
        /// Sign flag.
        sign: bool,
        /// Zero flag.
        zero: bool,
        /// Auxiliary carry flag.
        auxiliary: bool,
        /// Parity flag value.
        parity: u16,
        /// Prefetch queue.
        queue: PrefetchQueue,
        /// T-state of the bus.
        bus_t_state: TState,
        /// State of the execution unit.
        execution_unit: ExecutionUnitState,
        /// Bus status of the current or next bus cycle.
        bus_status: BusStatus,
        /// Bus status of the last bus cycle.
        last_bus_status: BusStatus,
        /// Segment register of the bus cycle, 9 for a cycle without segment. A prefetch sets CS.
        io_segment: u8,
        /// Address of the bus cycle.
        io_address: u32,
        /// Level of the multiplexed address and data bus.
        address_bus: u32,
        /// Offset of the bus cycle.
        io_index: u16,
        /// Data of the last read transfer.
        io_read: u16,
        /// Data of the write transfer.
        io_write: u16,
        /// Data of the last committed write.
        committed_write: u16,
        /// The bus cycle transfers a word.
        bus_word: bool,
        /// The last bus cycle transferred a word.
        last_bus_word: bool,
        /// Level of the BHE latch.
        bhe_pin: bool,
        /// S2:S0 went passive in the T3 or TWait of the current bus cycle.
        status_released: bool,
        /// An EU transfer aborted a prefetch.
        aborted_prefetch: bool,
        /// Pending EU bus request.
        request: BusRequest,
        /// The execution unit requested a transfer.
        io_requested: bool,
        /// The BIU may prefetch.
        prefetching: bool,
        /// Prefetching restarts at the end of the clock after a queue flush.
        flushing: bool,
        /// The last clock was the T4 clock of a bus cycle.
        t4: bool,
        /// The clock before the last one was the T4 clock of a bus cycle.
        t5: bool,
        /// The clock two before the last one was the T4 clock of a bus cycle.
        t6: bool,
        /// HLT blocks new prefetches. The block ends two clocks after the T4 of a bus cycle that
        /// completes while the halt ends.
        halt_blocks_prefetch: bool,
        /// The queue holds enough bytes to stop prefetching.
        queue_filled: bool,
        /// The last clock took a byte from the queue and `queue_bytes` still counts it.
        dequeueing: bool,
        /// Level of the LOCK output.
        lock: bool,
        /// A LOCK prefix asserts LOCK in the next clock.
        locking: bool,
        /// The loader read a prefix.
        read_prefix: bool,
        /// LOCK level of the interrupt acknowledge pair.
        interrupt_lock: bool,
        /// The last clock took the first byte of an instruction.
        next_instruction: bool,
        /// Level of the READY input.
        ready: bool,
        /// Level of the INTR input.
        intr_line: bool,
        /// Level of the NMI input.
        nmi_line: bool,
        /// Consecutive clocks with a high NMI input, at most 2.
        nmi_samples: u8,
        /// A latched NMI request waits.
        nmi_pending: bool,
        /// FLAGS value that the execution unit writes at the start of the next clock.
        flags_writeback: Option<u16>,
        /// Opcode of the flag control instruction that writes FLAGS at the start of the next
        /// clock.
        flag_control_opcode: Option<u8>,
        /// The interrupt flag and the shadow were latched for this instruction boundary.
        boundary_checked: bool,
        /// Maskable interrupts are enabled at this instruction boundary.
        boundary_interrupt_enabled: bool,
        /// A single step trap waits.
        trap: bool,
        /// The last instruction blocks all interrupts for one instruction.
        all_shadow: bool,
        /// All interrupts are blocked for the next instruction.
        inhibit_all: bool,
        /// Microcode entry of the interrupt sequence that the loader starts, 0 for none.
        interrupt_entry: u16,
        /// Number of clocks run.
        cycle_count: u64,
        /// Number of instructions started.
        instruction_count: u64,
        /// IP of the executing instruction.
        instruction_ip: u16,
        /// CS of the executing instruction.
        instruction_cs: u16,
        /// IP of the instruction whose first byte the loader took last.
        next_ip: u16,
        /// CS of the instruction whose first byte the loader took last.
        next_cs: u16,
        /// Queue status of the next clock.
        next_queue_status: QueueReadState,
        /// Level of the QS0 output.
        qs0_pin: bool,
        /// Level of the QS1 output.
        qs1_pin: bool,
        /// Queue byte of the next clock.
        next_queue_byte: u8,
        /// Byte taken from the queue last.
        last_queue_byte: u8,
        /// Byte taken from the queue in the previous clock.
        queue_byte_pin: u8,
        /// State of the instruction loader, 0 to 3.
        loader: u8,
        /// Opcode that the loader took last.
        next_opcode: u8,
        /// Group decode flags of the opcode that the loader took last.
        next_group: u32,
        /// Dispatch id of the microcode word waiting for queue data.
        pending: u16,
        /// Bus cycle bridge.
        bus_bridge: BusBridge,
        /// IP that the interrupt sequence in progress returns to.
        interrupt_return_ip: u16,
    }
}

impl Intel808xState {
    /// Returns the bytes of the code fetch that the queue still has to take.
    const fn fetch_bytes_in_flight(&self) -> usize {
        let (fetching, word) = match self.bus_t_state {
            TState::T1 | TState::T2 | TState::T3 | TState::TWait => (
                matches!(self.bus_status, BusStatus::InstructionFetch),
                self.bus_word,
            ),
            TState::T4 => (
                matches!(self.last_bus_status, BusStatus::InstructionFetch),
                self.last_bus_word,
            ),
            TState::TIdle => (false, false),
        };
        if !fetching {
            0
        } else if word {
            2
        } else {
            1
        }
    }
}

impl ValidateState<Intel808xModel> for Intel808xState {
    fn validate_state(&self, model: &Intel808xModel) -> Result<(), StateValidationError> {
        if self.model != *model {
            return Err(StateValidationError::new(
                "8088/8086 state is of another model",
            ));
        }
        let queue_size = self.model.queue_size();
        if !self.queue.is_within(queue_size)
            || self.queue.len() + self.fetch_bytes_in_flight() > queue_size
        {
            return Err(StateValidationError::new(
                "8088/8086 prefetch queue is past its capacity",
            ));
        }
        if self.queue_bytes > self.queue.len() + usize::from(self.dequeueing)
            || self.queue_bytes < usize::from(self.dequeueing)
        {
            return Err(StateValidationError::new(
                "8088/8086 queue byte count exceeds the queue",
            ));
        }
        if self.loader > 3 {
            return Err(StateValidationError::new(
                "8088/8086 loader state is invalid",
            ));
        }
        if self.pending != INVALID_METHOD
            && !MC_IMAGES[self.model as usize]
                .methods
                .contains(&self.pending)
        {
            return Err(StateValidationError::new(
                "8088/8086 pending microcode method is invalid",
            ));
        }
        if self.microcode_pointer >= MICROCODE_ADDRESS_LIMIT
            || self.microcode_return >= MICROCODE_ADDRESS_LIMIT
        {
            return Err(StateValidationError::new(
                "8088/8086 microcode address is invalid",
            ));
        }
        if !matches!(
            self.interrupt_entry,
            0 | TRAP_ENTRY | NMI_ENTRY | INTR_PIN_ENTRY
        ) {
            return Err(StateValidationError::new(
                "8088/8086 interrupt entry is invalid",
            ));
        }
        if self.loader & 1 != 0
            && self.interrupt_entry == 0
            && self.next_group != MC_INSTRUCTION_TABLE[usize::from(self.next_opcode)].group
        {
            return Err(StateValidationError::new(
                "8088/8086 group of the loaded opcode is invalid",
            ));
        }
        if self.nmi_samples > NMI_SAMPLE_COUNT {
            return Err(StateValidationError::new(
                "8088/8086 NMI sample count is invalid",
            ));
        }
        if !matches!(
            self.flag_control_opcode,
            None | Some(OPCODE_CMC | OPCODE_CLC..=OPCODE_STD)
        ) {
            return Err(StateValidationError::new(
                "8088/8086 flag control opcode is invalid",
            ));
        }
        if !matches!(self.io_segment, 0..=3 | 9) || self.request.segment > 3 {
            return Err(StateValidationError::new(
                "8088/8086 transfer segment is invalid",
            ));
        }
        self.bus_bridge.validate_state(&())
    }
}

impl Intel808x {
    /// Captures the complete runtime state at the current clock.
    pub fn capture_state(&self) -> Intel808xState {
        let Self {
            registers,
            group,
            opcode,
            mod_rm,
            alu,
            alu_input,
            carry_latch,
            nx,
            f1,
            repne,
            super_zero,
            test_pin,
            interrupt_pending,
            counter,
            rni,
            in_instruction,
            word_size,
            m_is_m,
            use_memory,
            skip_rni,
            segment,
            segment_override,
            microcode_pointer,
            microcode_return,
            state,
            queue_bytes,
            model,
            intr_entry: _,
            carry,
            overflow,
            sign,
            zero,
            auxiliary,
            parity,
            queue,
            bus_t_state,
            execution_unit,
            bus_status,
            last_bus_status,
            io_segment,
            io_address,
            address_bus,
            io_index,
            io_read,
            io_write,
            committed_write,
            bus_word,
            last_bus_word,
            bhe_pin,
            status_released,
            aborted_prefetch,
            request,
            io_requested,
            prefetching,
            flushing,
            t4,
            t5,
            t6,
            halt_blocks_prefetch,
            queue_filled,
            dequeueing,
            lock,
            locking,
            read_prefix,
            interrupt_lock,
            next_instruction,
            ready,
            intr_line,
            nmi_line,
            nmi_samples,
            nmi_pending,
            flags_writeback,
            flag_control_opcode,
            boundary_checked,
            boundary_interrupt_enabled,
            trap,
            all_shadow,
            inhibit_all,
            interrupt_entry,
            cycle_count,
            instruction_count,
            instruction_ip,
            instruction_cs,
            next_ip,
            next_cs,
            next_queue_status,
            qs0_pin,
            qs1_pin,
            next_queue_byte,
            last_queue_byte,
            queue_byte_pin,
            loader,
            next_opcode,
            next_group,
            pending,
            bus_bridge,
            interrupt_return_ip,
        } = self;
        Intel808xState {
            registers: *registers,
            group: *group,
            opcode: *opcode,
            mod_rm: *mod_rm,
            alu: *alu,
            alu_input: *alu_input,
            carry_latch: *carry_latch,
            nx: *nx,
            f1: *f1,
            repne: *repne,
            super_zero: *super_zero,
            test_pin: *test_pin,
            interrupt_pending: *interrupt_pending,
            counter: *counter,
            rni: *rni,
            in_instruction: *in_instruction,
            word_size: *word_size,
            m_is_m: *m_is_m,
            use_memory: *use_memory,
            skip_rni: *skip_rni,
            segment: *segment,
            segment_override: *segment_override,
            microcode_pointer: *microcode_pointer,
            microcode_return: *microcode_return,
            state: *state,
            queue_bytes: *queue_bytes,
            model: *model,
            carry: *carry,
            overflow: *overflow,
            sign: *sign,
            zero: *zero,
            auxiliary: *auxiliary,
            parity: *parity,
            queue: *queue,
            bus_t_state: *bus_t_state,
            execution_unit: *execution_unit,
            bus_status: *bus_status,
            last_bus_status: *last_bus_status,
            io_segment: *io_segment,
            io_address: *io_address,
            address_bus: *address_bus,
            io_index: *io_index,
            io_read: *io_read,
            io_write: *io_write,
            committed_write: *committed_write,
            bus_word: *bus_word,
            last_bus_word: *last_bus_word,
            bhe_pin: *bhe_pin,
            status_released: *status_released,
            aborted_prefetch: *aborted_prefetch,
            request: *request,
            io_requested: *io_requested,
            prefetching: *prefetching,
            flushing: *flushing,
            t4: *t4,
            t5: *t5,
            t6: *t6,
            halt_blocks_prefetch: *halt_blocks_prefetch,
            queue_filled: *queue_filled,
            dequeueing: *dequeueing,
            lock: *lock,
            locking: *locking,
            read_prefix: *read_prefix,
            interrupt_lock: *interrupt_lock,
            next_instruction: *next_instruction,
            ready: *ready,
            intr_line: *intr_line,
            nmi_line: *nmi_line,
            nmi_samples: *nmi_samples,
            nmi_pending: *nmi_pending,
            flags_writeback: *flags_writeback,
            flag_control_opcode: *flag_control_opcode,
            boundary_checked: *boundary_checked,
            boundary_interrupt_enabled: *boundary_interrupt_enabled,
            trap: *trap,
            all_shadow: *all_shadow,
            inhibit_all: *inhibit_all,
            interrupt_entry: *interrupt_entry,
            cycle_count: *cycle_count,
            instruction_count: *instruction_count,
            instruction_ip: *instruction_ip,
            instruction_cs: *instruction_cs,
            next_ip: *next_ip,
            next_cs: *next_cs,
            next_queue_status: *next_queue_status,
            qs0_pin: *qs0_pin,
            qs1_pin: *qs1_pin,
            next_queue_byte: *next_queue_byte,
            last_queue_byte: *last_queue_byte,
            queue_byte_pin: *queue_byte_pin,
            loader: *loader,
            next_opcode: *next_opcode,
            next_group: *next_group,
            pending: *pending,
            bus_bridge: *bus_bridge,
            interrupt_return_ip: *interrupt_return_ip,
        }
    }

    /// Validates `state` against the model of the core and replaces the runtime state with it.
    /// The core keeps its state when the validation fails.
    pub fn restore_state(&mut self, state: Intel808xState) -> Result<(), StateValidationError> {
        let model = self.model;
        save_state::restore_root(self, state, &model)
    }
}

impl save_state::AfterRestore for Intel808x {
    fn after_restore(&mut self) {
        self.intr_entry = MC_IMAGES[self.model as usize].interrupt_entry;
    }
}

impl save_state::RestoreTarget for Intel808x {
    type State = Intel808xState;
    type ValidationContext = Intel808xModel;

    fn replace_state(&mut self, state: Self::State) {
        let Intel808xState {
            registers,
            group,
            opcode,
            mod_rm,
            alu,
            alu_input,
            carry_latch,
            nx,
            f1,
            repne,
            super_zero,
            test_pin,
            interrupt_pending,
            counter,
            rni,
            in_instruction,
            word_size,
            m_is_m,
            use_memory,
            skip_rni,
            segment,
            segment_override,
            microcode_pointer,
            microcode_return,
            state,
            queue_bytes,
            model,
            carry,
            overflow,
            sign,
            zero,
            auxiliary,
            parity,
            queue,
            bus_t_state,
            execution_unit,
            bus_status,
            last_bus_status,
            io_segment,
            io_address,
            address_bus,
            io_index,
            io_read,
            io_write,
            committed_write,
            bus_word,
            last_bus_word,
            bhe_pin,
            status_released,
            aborted_prefetch,
            request,
            io_requested,
            prefetching,
            flushing,
            t4,
            t5,
            t6,
            halt_blocks_prefetch,
            queue_filled,
            dequeueing,
            lock,
            locking,
            read_prefix,
            interrupt_lock,
            next_instruction,
            ready,
            intr_line,
            nmi_line,
            nmi_samples,
            nmi_pending,
            flags_writeback,
            flag_control_opcode,
            boundary_checked,
            boundary_interrupt_enabled,
            trap,
            all_shadow,
            inhibit_all,
            interrupt_entry,
            cycle_count,
            instruction_count,
            instruction_ip,
            instruction_cs,
            next_ip,
            next_cs,
            next_queue_status,
            qs0_pin,
            qs1_pin,
            next_queue_byte,
            last_queue_byte,
            queue_byte_pin,
            loader,
            next_opcode,
            next_group,
            pending,
            bus_bridge,
            interrupt_return_ip,
        } = state;
        *self = Self {
            registers,
            group,
            opcode,
            mod_rm,
            alu,
            alu_input,
            carry_latch,
            nx,
            f1,
            repne,
            super_zero,
            test_pin,
            interrupt_pending,
            counter,
            rni,
            in_instruction,
            word_size,
            m_is_m,
            use_memory,
            skip_rni,
            segment,
            segment_override,
            microcode_pointer,
            microcode_return,
            state,
            queue_bytes,
            model,
            intr_entry: self.intr_entry,
            carry,
            overflow,
            sign,
            zero,
            auxiliary,
            parity,
            queue,
            bus_t_state,
            execution_unit,
            bus_status,
            last_bus_status,
            io_segment,
            io_address,
            address_bus,
            io_index,
            io_read,
            io_write,
            committed_write,
            bus_word,
            last_bus_word,
            bhe_pin,
            status_released,
            aborted_prefetch,
            request,
            io_requested,
            prefetching,
            flushing,
            t4,
            t5,
            t6,
            halt_blocks_prefetch,
            queue_filled,
            dequeueing,
            lock,
            locking,
            read_prefix,
            interrupt_lock,
            next_instruction,
            ready,
            intr_line,
            nmi_line,
            nmi_samples,
            nmi_pending,
            flags_writeback,
            flag_control_opcode,
            boundary_checked,
            boundary_interrupt_enabled,
            trap,
            all_shadow,
            inhibit_all,
            interrupt_entry,
            cycle_count,
            instruction_count,
            instruction_ip,
            instruction_cs,
            next_ip,
            next_cs,
            next_queue_status,
            qs0_pin,
            qs1_pin,
            next_queue_byte,
            last_queue_byte,
            queue_byte_pin,
            loader,
            next_opcode,
            next_group,
            pending,
            bus_bridge,
            interrupt_return_ip,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel808x::test_support::{
        AccessKind, IRQ_VECTOR, MODELS, RETURN_HANDLER_SEGMENT, TestBus, assert_same_accesses,
        run_like_machine, setup,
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
    fn program_setup(model: Intel808xModel) -> (Intel808x, TestBus) {
        let (cpu, mut bus) = setup(model, &PROGRAM);
        bus.set_vector(IRQ_VECTOR, RETURN_HANDLER_SEGMENT);
        bus.interrupts.raise(IRQ_CYCLE, IRQ_VECTOR);
        (cpu, bus)
    }

    /// Returns the state of an 8088 that ran the round trip program for 20 clocks.
    fn running_state() -> (Intel808x, Intel808xState) {
        let (mut cpu, mut bus) = program_setup(Intel808xModel::I8088);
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
                let decoded: Intel808xState =
                    save_state::decode_runtime_state(&encoded, 0).expect(&context);
                let mut restored = Intel808x::new(model);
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
        let mut cpu = Intel808x::new(Intel808xModel::I8086);
        let before = cpu.clone();
        assert!(cpu.restore_state(state).is_err());
        assert_eq!(cpu, before);
    }

    #[test]
    fn restore_rejects_invalid_state() {
        let (cpu, state) = running_state();
        let mut overfull_queue = PrefetchQueue::default();
        for byte in 0..5 {
            overfull_queue.push_back(byte, u16::from(byte));
        }
        let mut wide_bridge = BusBridge::new();
        wide_bridge.start_access(0, BusStatus::MemoryRead, 3);
        let mut full_queue = PrefetchQueue::default();
        for byte in 0..4 {
            full_queue.push_back(byte, u16::from(byte));
        }
        let corruptions: [(&str, Intel808xState); 11] = [
            (
                "dequeueing an empty count",
                Intel808xState {
                    queue_bytes: 0,
                    dequeueing: true,
                    ..state.clone()
                },
            ),
            (
                "fetch into a full queue",
                Intel808xState {
                    queue: full_queue,
                    queue_bytes: 4,
                    dequeueing: false,
                    bus_t_state: TState::T4,
                    last_bus_status: BusStatus::InstructionFetch,
                    ..state.clone()
                },
            ),
            (
                "interrupt entry",
                Intel808xState {
                    interrupt_entry: TRAP_ENTRY - 1,
                    ..state.clone()
                },
            ),
            (
                "group of the loaded opcode",
                Intel808xState {
                    loader: 1,
                    interrupt_entry: 0,
                    next_group: MC_INSTRUCTION_TABLE[usize::from(state.next_opcode)].group ^ 1,
                    ..state.clone()
                },
            ),
            (
                "queue past the capacity",
                Intel808xState {
                    queue: overfull_queue,
                    ..state.clone()
                },
            ),
            (
                "queue byte count",
                Intel808xState {
                    queue_bytes: 7,
                    ..state.clone()
                },
            ),
            (
                "loader",
                Intel808xState {
                    loader: 4,
                    ..state.clone()
                },
            ),
            (
                "method id",
                Intel808xState {
                    pending: INVALID_METHOD - 1,
                    ..state.clone()
                },
            ),
            (
                "microcode address",
                Intel808xState {
                    microcode_pointer: MICROCODE_ADDRESS_LIMIT,
                    ..state.clone()
                },
            ),
            (
                "segment index",
                Intel808xState {
                    io_segment: 4,
                    ..state.clone()
                },
            ),
            (
                "bus width",
                Intel808xState {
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
