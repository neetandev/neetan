//! Stack frame and script of an INT 13h diskette call that runs in steps.
//!
//! The ROM stub saves the registers of the caller on the guest stack and traps
//! once for each step of the call. The frame holds the whole state of the call.
//! A step writes a script of up to eight words into the frame. The stub executes
//! the script as guest code and traps for the next step. The layout and the
//! operation codes match `utils/bios_at/floppy_script.inc`.

use common::TraceSink;
use stack_vec::StackVec;

use super::{AtBus, FLAGS_CARRY};

/// Words of the script area.
const SCRIPT_WORDS: usize = 8;

/// Bytes of the script area below the call state.
pub(super) const SCRIPT_BYTES: u32 = 16;

/// Frame offset of the step code.
const FRAME_STEP: u32 = 0;

/// Frame offset of the flags of the call.
const FRAME_STATE_FLAGS: u32 = 1;

/// Frame offset of the digital input register that the stub read.
const FRAME_INPUT: u32 = 2;

/// Frame offset of the recalibrations that failed.
const FRAME_FAILED_RECALIBRATIONS: u32 = 3;

/// Frame offset of the AX register of the caller.
const FRAME_AX: u32 = 4;

/// Frame offset of the BX register of the caller.
const FRAME_BX: u32 = 6;

/// Frame offset of the CX register of the caller.
const FRAME_CX: u32 = 8;

/// Frame offset of the DX register of the caller.
const FRAME_DX: u32 = 10;

/// Frame offset of the ES register of the caller.
const FRAME_ES: u32 = 14;

/// Frame offset of the interrupt number of the call.
const FRAME_VECTOR: u32 = 18;

/// Frame offset of the FLAGS image of the interrupted code.
const FRAME_FLAGS: u32 = 24;

/// State flag of a script that ended with a time-out. The stub sets it.
const STATE_TIMED_OUT: u8 = 0x01;

/// State flag of a call that found an active disk change line.
const STATE_DISK_CHANGED: u8 = 0x02;

/// Operation codes of the script words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FloppyOperation {
    /// Traps for the next step.
    NextStep = 0,
    /// Restores the registers of the caller and returns from the interrupt.
    Finish = 1,
    /// Waits the value in milliseconds.
    WaitMilliseconds = 2,
    /// Waits the value in eighths of a second.
    WaitEighths = 3,
    /// Writes the digital output register.
    WriteDigitalOutput = 4,
    /// Reads the digital input register into the call state.
    ReadDigitalInput = 5,
    /// Writes the data rate register.
    WriteDataRate = 6,
    /// Writes a command or parameter byte to the FDC.
    WriteData = 7,
    /// Reads result bytes of the FDC into BDA 40:42.
    ReadResults = 8,
    /// Programs DMA channel 2 with the three words that follow.
    ProgramDma = 9,
    /// Waits for the diskette interrupt.
    WaitInterrupt = 10,
}

/// Script of one step of a diskette call.
pub(super) struct FloppyScript {
    words: StackVec<u16, SCRIPT_WORDS>,
}

impl FloppyScript {
    /// Creates an empty script.
    pub(super) fn new() -> Self {
        Self {
            words: StackVec::new(),
        }
    }

    /// Returns whether the script holds no operation.
    pub(super) fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Adds an operation with its value.
    fn push(&mut self, operation: FloppyOperation, value: u8) {
        self.words
            .push(u16::from_le_bytes([value, operation as u8]));
    }

    /// Waits a number of milliseconds.
    pub(super) fn wait_milliseconds(&mut self, milliseconds: u8) {
        if milliseconds != 0 {
            self.push(FloppyOperation::WaitMilliseconds, milliseconds);
        }
    }

    /// Waits a number of eighths of a second.
    pub(super) fn wait_eighths(&mut self, eighths: u8) {
        if eighths != 0 {
            self.push(FloppyOperation::WaitEighths, eighths);
        }
    }

    /// Writes the digital output register.
    pub(super) fn write_digital_output(&mut self, value: u8) {
        self.push(FloppyOperation::WriteDigitalOutput, value);
    }

    /// Reads the digital input register into the call state.
    pub(super) fn read_digital_input(&mut self) {
        self.push(FloppyOperation::ReadDigitalInput, 0);
    }

    /// Writes the data rate register.
    pub(super) fn write_data_rate(&mut self, value: u8) {
        self.push(FloppyOperation::WriteDataRate, value);
    }

    /// Writes command and parameter bytes to the FDC.
    pub(super) fn write_data(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push(FloppyOperation::WriteData, byte);
        }
    }

    /// Reads `count` result bytes of the FDC into BDA 40:42.
    pub(super) fn read_results(&mut self, count: u8) {
        self.push(FloppyOperation::ReadResults, count);
    }

    /// Programs DMA channel 2 for `count` + 1 bytes at a linear address.
    pub(super) fn program_dma(&mut self, mode: u8, address: u32, count: u16) {
        let [address_low, address_high, page, _] = address.to_le_bytes();
        self.push(FloppyOperation::ProgramDma, mode);
        self.words.push(count);
        self.words
            .push(u16::from_le_bytes([address_low, address_high]));
        self.words.push(u16::from(page));
    }

    /// Waits at most `eighths` of a second for the diskette interrupt.
    pub(super) fn wait_interrupt(&mut self, eighths: u8) {
        self.push(FloppyOperation::WaitInterrupt, eighths);
    }

    /// Returns to the caller of the interrupt.
    pub(super) fn finish(&mut self) {
        self.push(FloppyOperation::Finish, 0);
    }
}

/// State of a diskette call between two steps, with the address of its frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FloppyCallFrame {
    /// Linear address of the call state in the frame.
    address: u32,
    /// Code of the next step.
    pub(super) step: u8,
    /// Whether the last script ended with a time-out.
    pub(super) timed_out: bool,
    /// Whether the call found an active disk change line.
    pub(super) disk_changed: bool,
    /// Digital input register of the last read.
    pub(super) input: u8,
    /// Recalibrations of the call that failed.
    pub(super) failed_recalibrations: u8,
    /// Function code or status in AH.
    pub(super) function: u8,
    /// Sector count in AL.
    pub(super) sector_count: u8,
    /// Buffer offset in BX.
    pub(super) buffer_offset: u16,
    /// Cylinder number in CH.
    pub(super) cylinder: u8,
    /// First sector number in CL.
    pub(super) sector: u8,
    /// Head number in DH.
    pub(super) head: u8,
    /// Drive number in DL.
    pub(super) drive: u8,
    /// Buffer segment in ES.
    pub(super) buffer_segment: u16,
    /// Interrupt number of the call.
    pub(super) vector: u8,
}

impl<T: TraceSink> AtBus<T> {
    /// Reads the frame of a diskette call whose state is at `address`.
    pub(super) fn load_floppy_frame(&mut self, address: u32) -> FloppyCallFrame {
        let flags = self.read_mem_byte(address + FRAME_STATE_FLAGS);
        let [sector_count, function] = self.read_mem_word(address + FRAME_AX).to_le_bytes();
        let [sector, cylinder] = self.read_mem_word(address + FRAME_CX).to_le_bytes();
        let [drive, head] = self.read_mem_word(address + FRAME_DX).to_le_bytes();
        FloppyCallFrame {
            address,
            step: self.read_mem_byte(address + FRAME_STEP),
            timed_out: flags & STATE_TIMED_OUT != 0,
            disk_changed: flags & STATE_DISK_CHANGED != 0,
            input: self.read_mem_byte(address + FRAME_INPUT),
            failed_recalibrations: self.read_mem_byte(address + FRAME_FAILED_RECALIBRATIONS),
            function,
            sector_count,
            buffer_offset: self.read_mem_word(address + FRAME_BX),
            cylinder,
            sector,
            head,
            drive,
            buffer_segment: self.read_mem_word(address + FRAME_ES),
            vector: self.read_mem_byte(address + FRAME_VECTOR),
        }
    }

    /// Writes the state and the AX register of a diskette call to its frame.
    pub(super) fn store_floppy_frame(&mut self, frame: &FloppyCallFrame) {
        let mut flags = 0;
        if frame.timed_out {
            flags |= STATE_TIMED_OUT;
        }
        if frame.disk_changed {
            flags |= STATE_DISK_CHANGED;
        }
        let address = frame.address;
        self.write_mem_byte(address + FRAME_STEP, frame.step);
        self.write_mem_byte(address + FRAME_STATE_FLAGS, flags);
        self.write_mem_byte(address + FRAME_INPUT, frame.input);
        self.write_mem_byte(
            address + FRAME_FAILED_RECALIBRATIONS,
            frame.failed_recalibrations,
        );
        self.write_mem_word(
            address + FRAME_AX,
            u16::from_le_bytes([frame.sector_count, frame.function]),
        );
    }

    /// Sets the carry flag that the caller of a diskette call receives.
    pub(super) fn set_floppy_frame_carry(&mut self, frame: &FloppyCallFrame, carry: bool) {
        let address = frame.address + FRAME_FLAGS;
        let flags = self.read_mem_word(address) & !FLAGS_CARRY;
        self.write_mem_word(address, flags | u16::from(carry));
    }

    /// Writes the script of a step below the call state. A script with free words
    /// ends with the trap for the next step.
    pub(super) fn store_floppy_script(&mut self, frame: &FloppyCallFrame, script: &FloppyScript) {
        let mut address = frame.address - SCRIPT_BYTES;
        for &word in script.words.iter() {
            self.write_mem_word(address, word);
            address += 2;
        }
        if !script.words.is_full() {
            let next_step = u16::from_le_bytes([0, FloppyOperation::NextStep as u8]);
            self.write_mem_word(address, next_step);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use common::{Bus, NoTrace};

    use super::{
        super::{
            FLOPPY_STEP_VECTOR,
            tests::{TestCpu, test_bus},
        },
        *,
    };

    /// Cycles of a millisecond of the test bus.
    const MILLISECOND_CYCLES: u64 = 50_000;

    /// Cycles between two polls of the test interpreter.
    const POLL_CYCLES: u64 = 500;

    /// Polls of the main status register before a time-out.
    const STATUS_POLLS: u32 = 0x1_0000;

    /// Linear address of the call state in the frame of a test call.
    const TEST_FRAME: u32 = 0x0007_0000;

    /// Advances the bus and serves the diskette interrupts that are due.
    fn advance_with_interrupts(bus: &mut AtBus<NoTrace>, cycles: u64) {
        let target = bus.current_cycle() + cycles;
        while bus.current_cycle() < target {
            let next = bus.next_event_cycle().unwrap_or(target);
            bus.set_current_cycle(next.clamp(bus.current_cycle() + 1, target));
            while bus.has_irq() {
                if bus.acknowledge_irq() == 0x0E {
                    bus.hle_int0eh();
                }
                bus.io_write_byte(0xA0, 0x20);
                bus.io_write_byte(0x20, 0x20);
            }
        }
    }

    /// Polls the main status register for the transfer bits `expected`.
    fn poll_status(bus: &mut AtBus<NoTrace>, expected: u8) -> bool {
        for _ in 0..STATUS_POLLS {
            if bus.io_read_byte(0x3F4) & 0xC0 == expected {
                return true;
            }
            advance_with_interrupts(bus, POLL_CYCLES);
        }
        false
    }

    /// Waits for the diskette interrupt flag and takes it.
    fn wait_interrupt(bus: &mut AtBus<NoTrace>, eighths: u8) -> bool {
        let end = bus.current_cycle() + u64::from(eighths) * 125 * MILLISECOND_CYCLES;
        while bus.current_cycle() < end {
            let flags = bus.read_byte(0x43E);
            if flags & 0x80 != 0 {
                bus.write_byte(0x43E, flags & 0x7F);
                return true;
            }
            advance_with_interrupts(bus, POLL_CYCLES);
        }
        false
    }

    /// Executes the operations of a script like the ROM stub. Returns whether the
    /// call goes on.
    fn run_script(bus: &mut AtBus<NoTrace>, address: u32) -> bool {
        let mut pointer = address - SCRIPT_BYTES;
        let next_word = |bus: &mut AtBus<NoTrace>, pointer: &mut u32| {
            let word = bus.read_mem_word(*pointer);
            *pointer += 2;
            word
        };
        while pointer < address {
            let [value, operation] = next_word(bus, &mut pointer).to_le_bytes();
            let mut completed = true;
            match operation {
                0 => return true,
                1 => return false,
                2 => advance_with_interrupts(bus, u64::from(value) * MILLISECOND_CYCLES),
                3 => advance_with_interrupts(bus, u64::from(value) * 125 * MILLISECOND_CYCLES),
                4 => bus.io_write_byte(0x3F2, value),
                5 => {
                    let input = bus.io_read_byte(0x3F7);
                    bus.write_mem_byte(address + FRAME_INPUT, input);
                }
                6 => bus.io_write_byte(0x3F7, value),
                7 => {
                    completed = poll_status(bus, 0x80);
                    if completed {
                        bus.io_write_byte(0x3F5, value);
                    }
                }
                8 => {
                    for offset in 0..u32::from(value) {
                        completed = completed && poll_status(bus, 0xC0);
                        if completed {
                            let result = bus.io_read_byte(0x3F5);
                            bus.write_mem_byte(0x442 + offset, result);
                        }
                    }
                }
                9 => {
                    bus.io_write_byte(0x0C, value);
                    bus.io_write_byte(0x0B, value);
                    for port in [0x05, 0x04] {
                        for byte in next_word(bus, &mut pointer).to_le_bytes() {
                            bus.io_write_byte(port, byte);
                        }
                    }
                    let [page, _] = next_word(bus, &mut pointer).to_le_bytes();
                    bus.io_write_byte(0x81, page);
                    bus.io_write_byte(0x0A, 0x02);
                }
                10 => completed = wait_interrupt(bus, value),
                _ => panic!("unknown operation {operation}"),
            }
            if !completed {
                let flags = bus.read_mem_byte(address + FRAME_STATE_FLAGS);
                bus.write_mem_byte(address + FRAME_STATE_FLAGS, flags | STATE_TIMED_OUT);
                return true;
            }
        }
        true
    }

    /// Runs the steps of a diskette call with the registers of `cpu` until it
    /// returns. The frame of the call is at [`TEST_FRAME`].
    pub(in crate::bus::bios) fn run_floppy_call(
        bus: &mut AtBus<NoTrace>,
        cpu: &mut TestCpu,
        vector: u8,
    ) {
        use common::Cpu;

        let address = TEST_FRAME;
        for offset in FRAME_STEP..FRAME_AX {
            bus.write_mem_byte(address + offset, 0);
        }
        for (offset, value) in [
            (FRAME_AX, cpu.ax()),
            (FRAME_BX, cpu.bx()),
            (FRAME_CX, cpu.cx()),
            (FRAME_DX, cpu.dx()),
            (FRAME_ES, cpu.es()),
            (FRAME_VECTOR, u16::from(vector)),
        ] {
            bus.write_mem_word(address + offset, value);
        }
        loop {
            // The stub pushes AX and DX below the script area.
            let mut step_cpu = TestCpu::default();
            step_cpu.set_ss(((address - SCRIPT_BYTES) >> 4) as u16 - 1);
            step_cpu.set_sp(0x10 - 4);
            bus.bios.write_trap_port(FLOPPY_STEP_VECTOR);
            bus.execute_bios_hle(&mut step_cpu);
            if !run_script(bus, address) {
                break;
            }
        }
        cpu.set_ax(bus.read_mem_word(address + FRAME_AX));
    }

    #[test]
    fn a_script_with_free_words_ends_with_the_trap_for_the_next_step() {
        let mut bus = test_bus();
        let address = 0x0002_0010;
        for offset in 0..SCRIPT_BYTES {
            bus.write_mem_byte(address - SCRIPT_BYTES + offset, 0xFF);
        }
        let frame = bus.load_floppy_frame(address);
        let mut script = FloppyScript::new();
        script.wait_milliseconds(0);
        script.wait_eighths(0);
        script.write_digital_output(0x1C);
        script.program_dma(0x46, 0x0003_5794, 0x01FF);
        bus.store_floppy_script(&frame, &script);

        let words: Vec<u16> = (0..7)
            .map(|index| bus.read_mem_word(address - SCRIPT_BYTES + index * 2))
            .collect();
        assert_eq!(
            words,
            [0x041C, 0x0946, 0x01FF, 0x5794, 0x0003, 0x0000, 0xFFFF]
        );
    }

    #[test]
    fn the_frame_keeps_the_state_of_a_call_and_the_registers_of_the_caller() {
        let mut bus = test_bus();
        let address = 0x0002_0010;
        for offset in FRAME_STEP..FRAME_AX {
            bus.write_mem_byte(address + offset, 0);
        }
        for (offset, value) in [
            (FRAME_AX, 0x0203),
            (FRAME_BX, 0x1234),
            (FRAME_CX, 0x4F05),
            (FRAME_DX, 0x0100),
            (FRAME_ES, 0x5678),
            (FRAME_VECTOR, 0x0040),
            (FRAME_FLAGS, 0x0202),
        ] {
            bus.write_mem_word(address + offset, value);
        }
        let mut frame = bus.load_floppy_frame(address);
        assert_eq!((frame.function, frame.sector_count), (0x02, 0x03));
        assert_eq!((frame.cylinder, frame.sector), (0x4F, 0x05));
        assert_eq!((frame.head, frame.drive), (0x01, 0x00));
        assert_eq!(
            (frame.buffer_segment, frame.buffer_offset),
            (0x5678, 0x1234)
        );
        assert_eq!(frame.vector, 0x40);

        frame.step = 5;
        frame.disk_changed = true;
        frame.input = 0xFF;
        frame.failed_recalibrations = 1;
        frame.function = 0x06;
        frame.sector_count = 0;
        bus.store_floppy_frame(&frame);
        bus.set_floppy_frame_carry(&frame, true);

        assert_eq!(bus.load_floppy_frame(address), frame);
        assert_eq!(bus.read_mem_word(address + FRAME_AX), 0x0600);
        assert_eq!(bus.read_mem_word(address + FRAME_FLAGS), 0x0203);
    }
}
