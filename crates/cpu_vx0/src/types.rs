//! Bus, T-state, register and queue status types shared by the core and its host.

save_state::runtime_state_enum! {
    /// Physical S2:S0 bus status encoding.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum BusStatus {
        /// Interrupt acknowledge cycle.
        InterruptAcknowledge = 0,
        /// I/O read cycle.
        IoRead = 1,
        /// I/O write cycle.
        IoWrite = 2,
        /// Halt status.
        Halt = 3,
        /// Instruction fetch (code read).
        InstructionFetch = 4,
        /// Memory read cycle.
        MemoryRead = 5,
        /// Memory write cycle.
        MemoryWrite = 6,
        /// Passive (no bus cycle).
        Passive = 7,
    }
}

save_state::runtime_state_enum! {
    /// Bus cycle state of the CPU in one clock.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum TState {
        /// Idle clock without a bus cycle.
        TIdle = 0,
        /// Address phase with ALE.
        T1 = 1,
        /// Status and write data phase.
        T2 = 2,
        /// Data phase, READY sampled.
        T3 = 3,
        /// Bus cycle end.
        T4 = 4,
        /// Wait state inserted by a deasserted READY.
        TWait = 5,
    }
}

/// Index into the 32-entry register file of the microcode datapath.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Register {
    /// Extra segment.
    Es = 0,
    /// Code segment.
    Cs = 1,
    /// Stack segment.
    Ss = 2,
    /// Data segment.
    Ds = 3,
    /// Instruction pointer.
    Pc = 4,
    /// Indirect address register (IND).
    Ind = 5,
    /// Operand register (OPR).
    Opr = 6,
    /// Register file slot 7 without an architectural name.
    R7 = 7,
    /// Register file slot 8 without an architectural name.
    R8 = 8,
    /// Register file slot 9 without an architectural name.
    R9 = 9,
    /// Register file slot 10 without an architectural name.
    R10 = 10,
    /// Register file slot 11 without an architectural name.
    R11 = 11,
    /// Temporary register A.
    Tmpa = 12,
    /// Temporary register B.
    Tmpb = 13,
    /// Temporary register C.
    Tmpc = 14,
    /// Flags register.
    Flags = 15,
    /// Register file slot 16 without an architectural name.
    R16 = 16,
    /// Loop counter (LC) of the microcode.
    R17 = 17,
    /// Register file slot 18 without a role in this core.
    M = 18,
    /// Register file slot 19 without a role in this core.
    R = 19,
    /// Register file slot 20 without a role in this core.
    Sigma = 20,
    /// Register file slot 21 without a role in this core.
    Ones = 21,
    /// Register file slot 22 without an architectural name.
    R22 = 22,
    /// Register file slot 23 without an architectural name.
    R23 = 23,
    /// Accumulator.
    Ax = 24,
    /// Count register.
    Cx = 25,
    /// Data register.
    Dx = 26,
    /// Base register.
    Bx = 27,
    /// Stack pointer.
    Sp = 28,
    /// Base pointer.
    Bp = 29,
    /// Source index.
    Si = 30,
    /// Destination index.
    Di = 31,
}

/// Queue status QS1:QS0 encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum QueueReadState {
    /// No queue operation.
    NoOperation = 0,
    /// First byte of an instruction taken from the queue.
    FirstByte = 1,
    /// Queue flushed.
    Flush = 2,
    /// Subsequent byte of an instruction taken from the queue.
    SubsequentByte = 3,
}
