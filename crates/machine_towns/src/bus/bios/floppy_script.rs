//! Stack frame and script of a disk BIOS floppy call that runs in steps.
//!
//! The disk BIOS writes the registers of the caller and the state of the call
//! into a frame on its own stack. The ROM stub traps once for each step of the
//! call. A step writes a script of up to eight words into the frame. The stub
//! executes the script as guest code and traps for the next step. The layout
//! and the operation codes match `utils/bios_towns/floppy_script.inc`.

use common::{Cpu, TraceSink};
use stack_vec::StackVec;

use super::{
    FLAG_CARRY,
    floppy_call::{FloppyFormat, FloppyStep},
};
use crate::bus::TownsBus;

/// Linear address of the call state in the disk BIOS stack segment F7A0h.
const FRAME_ADDRESS: u32 = 0xF_7FCE;

/// Linear address of the script area below the call state.
const SCRIPT_ADDRESS: u32 = 0xF_7FBE;

/// Words of the script area.
const SCRIPT_WORDS: usize = 8;

/// Address of the step code.
const FRAME_STEP: u32 = FRAME_ADDRESS;

/// Address of the last value of a polled register. The stub writes it.
const FRAME_INPUT: u32 = FRAME_ADDRESS + 1;

/// Address of the timeout byte. The stub sets it when a wait passed its limit.
const FRAME_TIMED_OUT: u32 = FRAME_ADDRESS + 2;

/// Address of the flags of the call.
const FRAME_CALL_FLAGS: u32 = FRAME_ADDRESS + 3;

/// Address of the selected format.
const FRAME_FORMAT: u32 = FRAME_ADDRESS + 4;

/// Address of the formats without an answer, one bit per format.
const FRAME_TRIED_FORMATS: u32 = FRAME_ADDRESS + 5;

/// Address of the ID field reads that are left.
const FRAME_ID_READS: u32 = FRAME_ADDRESS + 6;

/// Address of the cylinder of the current sector.
const FRAME_CYLINDER: u32 = FRAME_ADDRESS + 7;

/// Address of the head of the current sector.
const FRAME_HEAD: u32 = FRAME_ADDRESS + 8;

/// Address of the number of the current sector.
const FRAME_RECORD: u32 = FRAME_ADDRESS + 9;

/// Linear address of the buffer that takes the six bytes of an ID field.
pub(super) const ID_BUFFER_ADDRESS: u32 = FRAME_ADDRESS + 10;

/// Address of the memory address of the next DMA transfer.
const FRAME_DMA_ADDRESS: u32 = FRAME_ADDRESS + 16;

/// Address of the buffer address of the current sector.
const FRAME_BUFFER_ADDRESS: u32 = FRAME_ADDRESS + 20;

/// Address of the AX register of the caller.
const FRAME_AX: u32 = FRAME_ADDRESS + 24;

/// Address of the BX register of the caller.
const FRAME_BX: u32 = FRAME_ADDRESS + 26;

/// Address of the CX register of the caller.
const FRAME_CX: u32 = FRAME_ADDRESS + 28;

/// Address of the DX register of the caller.
const FRAME_DX: u32 = FRAME_ADDRESS + 30;

/// Address of the SI register of the caller.
const FRAME_SI: u32 = FRAME_ADDRESS + 32;

/// Address of the DI register of the caller.
const FRAME_DI: u32 = FRAME_ADDRESS + 34;

/// Address of the DS register of the caller.
const FRAME_DS: u32 = FRAME_ADDRESS + 36;

/// Address of the ES register of the caller.
const FRAME_ES: u32 = FRAME_ADDRESS + 38;

/// Address of the BP register of the caller.
const FRAME_BP: u32 = FRAME_ADDRESS + 40;

/// Address of the FLAGS register of the caller. The stub writes it with a guest
/// PUSHF ahead of the first step.
const FRAME_FLAGS: u32 = FRAME_ADDRESS + 42;

/// Address of the SP register of the caller at the far return address.
const FRAME_SP: u32 = FRAME_ADDRESS + 44;

/// Address of the SS register of the caller.
const FRAME_SS: u32 = FRAME_ADDRESS + 46;

/// Call flag: the head was positioned again from cylinder 0.
const FLAG_REPOSITIONED: u8 = 0x01;

/// Call flag: no format gave an ID field.
const FLAG_UNREADABLE: u8 = 0x02;

/// Call flag: the last command found no matching ID field.
const FLAG_RECORD_MISSING: u8 = 0x04;

/// Operation codes of the script words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FloppyOperation {
    /// Traps for the next step.
    NextStep = 0,
    /// Restores the registers of the caller and returns from the disk BIOS.
    Finish = 1,
    /// Waits the value in milliseconds.
    Delay = 2,
    /// Waits at most the value times 10 ms for the end of the command.
    AwaitIdle = 3,
    /// Waits at most the value times 10 ms for a ready drive.
    AwaitReady = 4,
    /// Programs and unmasks DMA channel 0 with the value as its mode.
    ProgramDma = 5,
    /// Masks DMA channel 0.
    MaskDma = 6,
}

/// Operation codes that write a register of the floppy interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum FloppyPort {
    /// Port 0200h, the MB8877 command register.
    Command = 0x10,
    /// Port 0202h, the MB8877 track register.
    Track = 0x11,
    /// Port 0204h, the MB8877 sector register.
    Sector = 0x12,
    /// Port 0206h, the MB8877 data register.
    Data = 0x13,
    /// Port 0208h, the drive control register.
    DriveControl = 0x14,
    /// Port 020Ch, the drive select register.
    DriveSelect = 0x15,
}

/// Script of one step of a floppy call.
pub(super) struct FloppyScript {
    words: StackVec<u16, SCRIPT_WORDS>,
}

impl FloppyScript {
    /// Creates an empty script.
    pub(super) const fn new() -> Self {
        Self {
            words: StackVec::new(),
        }
    }

    /// Returns whether the script holds no operation.
    pub(super) fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Adds an operation with its value.
    fn push(&mut self, operation: u8, value: u8) {
        self.words.push(u16::from_le_bytes([value, operation]));
    }

    /// Writes a register of the floppy interface.
    pub(super) fn write_port(&mut self, port: FloppyPort, value: u8) {
        self.push(port as u8, value);
    }

    /// Waits a time in milliseconds.
    pub(super) fn delay(&mut self, milliseconds: u8) {
        self.push(FloppyOperation::Delay as u8, milliseconds);
    }

    /// Waits at most `limit` times 10 ms for the end of the command.
    pub(super) fn await_idle(&mut self, limit: u8) {
        self.push(FloppyOperation::AwaitIdle as u8, limit);
    }

    /// Waits at most `limit` times 10 ms for a ready drive.
    pub(super) fn await_ready(&mut self, limit: u8) {
        self.push(FloppyOperation::AwaitReady as u8, limit);
    }

    /// Programs DMA channel 0 with a mode and the DMA address of the frame.
    pub(super) fn program_dma(&mut self, mode: u8) {
        self.push(FloppyOperation::ProgramDma as u8, mode);
    }

    /// Masks DMA channel 0.
    pub(super) fn mask_dma(&mut self) {
        self.push(FloppyOperation::MaskDma as u8, 0);
    }

    /// Returns to the caller of the disk BIOS.
    pub(super) fn finish(&mut self) {
        self.push(FloppyOperation::Finish as u8, 0);
    }
}

/// State of a floppy call between two steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FloppyCallFrame {
    /// The next step.
    pub(super) step: FloppyStep,
    /// Last value of the register that the last script polled.
    pub(super) input: u8,
    /// Whether a wait of the last script passed its limit.
    pub(super) timed_out: bool,
    /// Whether the head was positioned again from cylinder 0.
    pub(super) repositioned: bool,
    /// Whether no format gave an ID field.
    pub(super) unreadable: bool,
    /// Whether the last command found no matching ID field.
    pub(super) record_missing: bool,
    /// Selected format.
    pub(super) format: FloppyFormat,
    /// Formats without an answer, one bit per format.
    pub(super) tried_formats: u8,
    /// ID field reads that are left.
    pub(super) id_reads: u8,
    /// Cylinder of the current sector.
    pub(super) cylinder: u8,
    /// Head of the current sector.
    pub(super) head: u8,
    /// Number of the current sector.
    pub(super) record: u8,
    /// Memory address of the next DMA transfer.
    pub(super) dma_address: u32,
    /// Buffer address of the current sector.
    pub(super) buffer_address: u32,
    /// AX register of the caller.
    pub(super) ax: u16,
    /// BX register of the caller.
    pub(super) bx: u16,
    /// CX register of the caller.
    pub(super) cx: u16,
    /// Whether the caller gets CF set.
    pub(super) carry: bool,
}

impl<T: TraceSink> TownsBus<T> {
    /// Saves the registers of the caller except FLAGS in the frame. The far
    /// return address of the caller is at the stack pointer `stack_pointer`.
    pub(super) fn save_floppy_caller(&mut self, cpu: &impl Cpu, stack_pointer: u16) {
        for (address, value) in [
            (FRAME_AX, cpu.ax()),
            (FRAME_BX, cpu.bx()),
            (FRAME_CX, cpu.cx()),
            (FRAME_DX, cpu.dx()),
            (FRAME_SI, cpu.si()),
            (FRAME_DI, cpu.di()),
            (FRAME_DS, cpu.ds()),
            (FRAME_ES, cpu.es()),
            (FRAME_BP, cpu.bp()),
            (FRAME_SP, stack_pointer),
            (FRAME_SS, cpu.ss()),
        ] {
            self.hle_write_word(address, value);
        }
    }

    /// Reads the frame of the running floppy call.
    pub(super) fn load_floppy_frame(&mut self) -> FloppyCallFrame {
        let call_flags = self.hle_read_byte(FRAME_CALL_FLAGS);
        FloppyCallFrame {
            step: FloppyStep::from_code(self.hle_read_byte(FRAME_STEP)),
            input: self.hle_read_byte(FRAME_INPUT),
            timed_out: self.hle_read_byte(FRAME_TIMED_OUT) != 0,
            repositioned: call_flags & FLAG_REPOSITIONED != 0,
            unreadable: call_flags & FLAG_UNREADABLE != 0,
            record_missing: call_flags & FLAG_RECORD_MISSING != 0,
            format: FloppyFormat::from_code(self.hle_read_byte(FRAME_FORMAT)),
            tried_formats: self.hle_read_byte(FRAME_TRIED_FORMATS),
            id_reads: self.hle_read_byte(FRAME_ID_READS),
            cylinder: self.hle_read_byte(FRAME_CYLINDER),
            head: self.hle_read_byte(FRAME_HEAD),
            record: self.hle_read_byte(FRAME_RECORD),
            dma_address: self.hle_read_dword(FRAME_DMA_ADDRESS),
            buffer_address: self.hle_read_dword(FRAME_BUFFER_ADDRESS),
            ax: self.hle_read_word(FRAME_AX),
            bx: self.hle_read_word(FRAME_BX),
            cx: self.hle_read_word(FRAME_CX),
            carry: self.hle_read_word(FRAME_FLAGS) & FLAG_CARRY != 0,
        }
    }

    /// Writes the state, the result registers and CF of a floppy call to its
    /// frame.
    pub(super) fn store_floppy_frame(&mut self, frame: &FloppyCallFrame) {
        let call_flags = [
            (frame.repositioned, FLAG_REPOSITIONED),
            (frame.unreadable, FLAG_UNREADABLE),
            (frame.record_missing, FLAG_RECORD_MISSING),
        ]
        .into_iter()
        .filter(|&(set, _)| set)
        .fold(0, |flags, (_, flag)| flags | flag);
        for (address, value) in [
            (FRAME_STEP, frame.step as u8),
            (FRAME_INPUT, frame.input),
            (FRAME_TIMED_OUT, u8::from(frame.timed_out)),
            (FRAME_CALL_FLAGS, call_flags),
            (FRAME_FORMAT, frame.format as u8),
            (FRAME_TRIED_FORMATS, frame.tried_formats),
            (FRAME_ID_READS, frame.id_reads),
            (FRAME_CYLINDER, frame.cylinder),
            (FRAME_HEAD, frame.head),
            (FRAME_RECORD, frame.record),
        ] {
            self.hle_write_byte(address, value);
        }
        self.hle_write_dword(FRAME_DMA_ADDRESS, frame.dma_address);
        self.hle_write_dword(FRAME_BUFFER_ADDRESS, frame.buffer_address);
        let flags = self.hle_read_word(FRAME_FLAGS) & !FLAG_CARRY;
        for (address, value) in [
            (FRAME_AX, frame.ax),
            (FRAME_BX, frame.bx),
            (FRAME_CX, frame.cx),
            (FRAME_FLAGS, flags | u16::from(frame.carry)),
        ] {
            self.hle_write_word(address, value);
        }
    }

    /// Writes the script of a step below the call state. A script with free
    /// words ends with the trap for the next step.
    pub(super) fn store_floppy_script(&mut self, script: &FloppyScript) {
        for (address, &word) in (SCRIPT_ADDRESS..).step_by(2).zip(script.words.iter()) {
            self.hle_write_word(address, word);
        }
        if !script.words.is_full() {
            let address = SCRIPT_ADDRESS + script.words.len() as u32 * 2;
            let next_step = u16::from_le_bytes([0, FloppyOperation::NextStep as u8]);
            self.hle_write_word(address, next_step);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use common::{Bus, Cpu, SegmentRegister};

    use super::{
        super::{
            METADATA_FLOPPY_CALL, VECTOR_DISK_BIOS,
            tests::{TestCpu, hle_bus, real_mode_cpu, trap},
        },
        *,
    };
    use crate::bus::floppy::tests::advance_to;

    /// Ports of the operations that write a port, in the order of the ROM.
    const PORTS: [u16; 6] = [0x0200, 0x0202, 0x0204, 0x0206, 0x0208, 0x020C];

    /// Near return address that a call without steps keeps.
    const NEAR_RETURN: u16 = 0x1234;

    /// Runs the scheduled events for a time in microseconds.
    fn advance_microseconds(bus: &mut TownsBus, microseconds: u64) {
        let cycles = microseconds * u64::from(bus.clocks.cpu_clock_hz) / 1_000_000;
        let end = bus.current_cycle + cycles;
        advance_to(bus, end);
    }

    /// Polls a register until the bits of `mask` equal `expected`. Returns
    /// whether that happened within `limit` times 10 ms. `interrupt` runs before
    /// each poll.
    fn poll(
        bus: &mut TownsBus,
        port: u16,
        [mask, expected, limit]: [u8; 3],
        interrupt: &mut impl FnMut(&mut TownsBus),
    ) -> bool {
        for _ in 0..u32::from(limit) * 100 {
            advance_microseconds(bus, 100);
            interrupt(bus);
            let value = bus.io_read_byte(port);
            bus.hle_write_byte(FRAME_INPUT, value);
            if value & mask == expected {
                return true;
            }
        }
        bus.hle_write_byte(FRAME_TIMED_OUT, 1);
        false
    }

    /// Executes the operations of a script like the ROM stub. Returns `None`
    /// after the operation that returns to the caller.
    fn run_script(bus: &mut TownsBus, interrupt: &mut impl FnMut(&mut TownsBus)) -> Option<()> {
        for address in (SCRIPT_ADDRESS..FRAME_ADDRESS).step_by(2) {
            let [value, operation] = bus.hle_read_word(address).to_le_bytes();
            let completed = match operation {
                0 => return Some(()),
                1 => return None,
                2 => {
                    advance_microseconds(bus, u64::from(value) * 1_000);
                    true
                }
                3 => poll(bus, 0x0200, [0x01, 0x00, value], interrupt),
                4 => poll(bus, 0x0208, [0x02, 0x02, value], interrupt),
                5 => {
                    let address = bus.hle_read_dword(FRAME_DMA_ADDRESS);
                    bus.io_write_byte(0x00A1, 0);
                    bus.io_write_byte(0x00A2, 0xFF);
                    bus.io_write_byte(0x00A3, 0xFF);
                    for (port, byte) in (0x00A4..).zip(address.to_le_bytes()) {
                        bus.io_write_byte(port, byte);
                    }
                    bus.io_write_byte(0x00AA, value);
                    let mask = bus.io_read_byte(0x00AF);
                    bus.io_write_byte(0x00AF, mask & !0x01);
                    true
                }
                6 => {
                    let mask = bus.io_read_byte(0x00AF);
                    bus.io_write_byte(0x00AF, mask | 0x01);
                    true
                }
                _ => {
                    bus.io_write_byte(PORTS[usize::from(operation - 0x10)], value);
                    true
                }
            };
            if !completed {
                return Some(());
            }
        }
        Some(())
    }

    /// Runs the disk BIOS with the registers of `cpu` until it returns.
    pub(in crate::bus::bios) fn run_disk_bios(bus: &mut TownsBus, cpu: &mut TestCpu) {
        run_disk_bios_with(bus, cpu, |_| {});
    }

    /// Runs the disk BIOS like `run_disk_bios`. `interrupt` acts as guest code
    /// during the waits.
    pub(in crate::bus::bios) fn run_disk_bios_with(
        bus: &mut TownsBus,
        cpu: &mut TestCpu,
        mut interrupt: impl FnMut(&mut TownsBus),
    ) {
        let stack_pointer = cpu.sp().wrapping_sub(2);
        let near_return = cpu.segment_base(SegmentRegister::SS) + u32::from(stack_pointer);
        bus.hle_write_word(near_return, NEAR_RETURN);
        cpu.set_sp(stack_pointer);
        trap(bus, cpu, VECTOR_DISK_BIOS);
        cpu.set_sp(stack_pointer.wrapping_add(2));
        if bus.hle_read_word(near_return) == NEAR_RETURN {
            return;
        }
        assert_eq!(
            bus.hle_read_word(near_return),
            bus.stub_metadata(METADATA_FLOPPY_CALL)
        );
        bus.hle_write_word(FRAME_FLAGS, cpu.flags());
        loop {
            bus.hle_floppy_step();
            if run_script(bus, &mut interrupt).is_none() {
                break;
            }
        }
        cpu.set_ax(bus.hle_read_word(FRAME_AX));
        cpu.set_bx(bus.hle_read_word(FRAME_BX));
        cpu.set_cx(bus.hle_read_word(FRAME_CX));
        cpu.set_dx(bus.hle_read_word(FRAME_DX));
        cpu.set_flags(bus.hle_read_word(FRAME_FLAGS));
    }

    #[test]
    fn a_script_with_free_words_ends_with_the_trap_for_the_next_step() {
        let mut bus = hle_bus();
        for address in SCRIPT_ADDRESS..FRAME_ADDRESS {
            bus.hle_write_byte(address, 0xFF);
        }
        let mut script = FloppyScript::new();
        script.delay(36);
        script.write_port(FloppyPort::DriveSelect, 0x41);
        bus.store_floppy_script(&script);
        let words: Vec<u16> = (0..4)
            .map(|index| bus.hle_read_word(SCRIPT_ADDRESS + index * 2))
            .collect();
        assert_eq!(words, [0x0224, 0x1541, 0x0000, 0xFFFF]);
    }

    #[test]
    fn the_frame_keeps_the_state_of_a_call_and_the_registers_of_the_caller() {
        let mut bus = hle_bus();
        let mut cpu = real_mode_cpu();
        cpu.set_ax(0x0522);
        cpu.set_dx(0x5678);
        cpu.set_flags(0x0202);
        bus.save_floppy_caller(&cpu, 0x7000);
        bus.hle_write_word(FRAME_FLAGS, cpu.flags());
        let frame = FloppyCallFrame {
            step: FloppyStep::IdRead,
            input: 0x18,
            timed_out: true,
            repositioned: true,
            unreadable: false,
            record_missing: true,
            format: FloppyFormat::HighCapacityMfm,
            tried_formats: 0x03,
            id_reads: 63,
            cylinder: 40,
            head: 1,
            record: 9,
            dma_address: ID_BUFFER_ADDRESS,
            buffer_address: 0x0010_1234,
            ax: 0x8022,
            bx: 3,
            cx: 8,
            carry: true,
        };
        bus.store_floppy_frame(&frame);
        assert_eq!(bus.load_floppy_frame(), frame);
        assert_eq!(bus.hle_read_word(FRAME_DX), 0x5678);
        assert_eq!(bus.hle_read_word(FRAME_FLAGS), cpu.flags() | FLAG_CARRY);
        assert_eq!(bus.hle_read_word(FRAME_SP), 0x7000);
    }
}
