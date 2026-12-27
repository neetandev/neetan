//! Stack frame and script of an INT 1Bh floppy call that runs in steps.
//!
//! The ROM stub saves the registers of the caller on the guest stack and traps
//! once for each step of the call. The frame holds the whole state of the call.
//! A step writes a script of up to eight words into the frame. The stub
//! executes the script as guest code and traps for the next step. The layout
//! and the operation codes match `utils/bios/floppy_script.inc`.

use stack_vec::StackVec;

use super::{super::Pc9801Bus, FLAGS_CARRY};
use crate::TraceSink;

/// Words of the script area.
const SCRIPT_WORDS: usize = 8;

/// Bytes of the script area below the call state.
pub(super) const SCRIPT_BYTES: u32 = 16;

/// Frame offset of the step code. Bit 7 marks an initialization that follows a
/// timeout. Bit 6 marks a call whose drive is on the wanted cylinder.
const FRAME_STEP: u32 = 0;

/// Frame offset of the attempts in the low nibble and the counter of the
/// current step in the high nibble.
const FRAME_PROGRESS: u32 = 1;

/// Frame offset of the input byte. The stub stores an FDC result byte or the
/// external input register.
const FRAME_INPUT: u32 = 2;

/// Frame offset of the MSR port of the FDC. The stub sets bit 0 after a
/// timeout.
const FRAME_INTERFACE: u32 = 3;

/// Frame offset of the end of the wait for a ready drive.
const FRAME_READY_WAIT_END: u32 = 4;

/// Frame offset of the AX register of the caller.
const FRAME_AX: u32 = 6;

/// Frame offset of the BX register of the caller.
const FRAME_BX: u32 = 8;

/// Frame offset of the CX register of the caller.
const FRAME_CX: u32 = 10;

/// Frame offset of the DX register of the caller.
const FRAME_DX: u32 = 12;

/// Frame offset of the BP register of the caller.
const FRAME_BP: u32 = 14;

/// Frame offset of the ES register of the caller.
const FRAME_ES: u32 = 16;

/// Frame offset of the FLAGS image of the interrupted code.
const FRAME_FLAGS: u32 = 28;

/// Step code bit of an initialization that follows a timeout.
const STEP_REINITIALIZES: u8 = 0x80;

/// Step code bit of a call whose drive is on the wanted cylinder.
const STEP_ON_CYLINDER: u8 = 0x40;

/// Interface byte bit that reports a timeout.
const INTERFACE_TIMED_OUT: u8 = 0x01;

/// Largest value of one delay operation.
const DELAY_UNITS_MAX: u16 = 0xFF;

/// Operation codes of the script words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FloppyOperation {
    /// Traps for the next step.
    NextStep = 0,
    /// Restores the registers of the caller and returns from INT 1Bh.
    Finish = 1,
    /// Waits the value times 400h `LOOP` instructions.
    Delay = 2,
    /// Writes a command byte after the FDC ended its previous command.
    WriteCommand = 3,
    /// Writes a parameter byte.
    WriteParameter = 4,
    /// Reads a result byte into the input byte.
    ReadResult = 5,
    /// Sets slave IMR bits.
    MaskInterrupt = 6,
    /// Clears slave IMR bits.
    UnmaskInterrupt = 7,
    /// Waits until all interrupt flags of the value are set.
    WaitInterrupt = 8,
    /// Reads the external input register of the FDC into the input byte.
    ReadInputRegister = 9,
}

/// Operation codes that write a port of the floppy interfaces or of the DMA
/// controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum FloppyPort {
    /// Port 94h, the control register of the 1 MB interface.
    Control1Mb = 0x10,
    /// Port CCh, the control register of the 640 KB interface.
    Control640Kb = 0x11,
    /// Port BEh, the interface mode of the dual mode drives.
    InterfaceMode = 0x12,
    /// Port 04BEh, the access mode of the drives with 1.44 MB access.
    AccessMode = 0x13,
    /// Port 19h, which selects the low byte of the next DMA address or count.
    DmaBytePointer = 0x14,
    /// Port 17h, the mode of a DMA channel.
    DmaMode = 0x15,
    /// Port 15h, the mask of a DMA channel.
    DmaMask = 0x16,
    /// Port 09h, the address of DMA channel 2.
    DmaAddress2 = 0x17,
    /// Port 23h, the address bits 16 to 19 of DMA channel 2.
    DmaBank2 = 0x18,
    /// Port 0Bh, the byte count of DMA channel 2.
    DmaCount2 = 0x19,
    /// Port 0Dh, the address of DMA channel 3.
    DmaAddress3 = 0x1A,
    /// Port 25h, the address bits 16 to 19 of DMA channel 3.
    DmaBank3 = 0x1B,
    /// Port 0Fh, the byte count of DMA channel 3.
    DmaCount3 = 0x1C,
}

/// Script of one step of a floppy call.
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

    fn push(&mut self, operation: u8, value: u8) {
        self.words.push(u16::from_le_bytes([value, operation]));
    }

    /// Writes a port of the floppy interfaces or of the DMA controller.
    pub(super) fn write_port(&mut self, port: FloppyPort, value: u8) {
        self.push(port as u8, value);
    }

    /// Writes the low byte and then the high byte of a word to a port.
    pub(super) fn write_port_word(&mut self, port: FloppyPort, value: u16) {
        for byte in value.to_le_bytes() {
            self.write_port(port, byte);
        }
    }

    /// Waits `units` times 400h `LOOP` instructions.
    pub(super) fn delay(&mut self, units: u16) {
        let mut left = units;
        while left > 0 {
            let part = left.min(DELAY_UNITS_MAX);
            self.push(FloppyOperation::Delay as u8, part as u8);
            left -= part;
        }
    }

    /// Writes an FDC command with its parameters.
    pub(super) fn command(&mut self, command: u8, parameters: &[u8]) {
        self.push(FloppyOperation::WriteCommand as u8, command);
        self.parameters(parameters);
    }

    /// Writes further parameters of an FDC command.
    pub(super) fn parameters(&mut self, parameters: &[u8]) {
        for &parameter in parameters {
            self.push(FloppyOperation::WriteParameter as u8, parameter);
        }
    }

    /// Reads an FDC result byte into the input byte of the call.
    pub(super) fn read_result(&mut self) {
        self.push(FloppyOperation::ReadResult as u8, 0);
    }

    /// Reads the external input register of the FDC into the input byte of the
    /// call.
    pub(super) fn read_input_register(&mut self) {
        self.push(FloppyOperation::ReadInputRegister as u8, 0);
    }

    /// Sets bits of the slave IMR.
    pub(super) fn mask_interrupt(&mut self, mask: u8) {
        self.push(FloppyOperation::MaskInterrupt as u8, mask);
    }

    /// Clears bits of the slave IMR.
    pub(super) fn unmask_interrupt(&mut self, mask: u8) {
        self.push(FloppyOperation::UnmaskInterrupt as u8, mask);
    }

    /// Waits at most `rounds` times 10000h polls for all interrupt flags of
    /// `flags`. The low nibble names the units of the 1 MB interface and the
    /// high nibble the units of the 640 KB interface.
    pub(super) fn wait_interrupt(&mut self, flags: u8, rounds: u8) {
        self.push(FloppyOperation::WaitInterrupt as u8, flags);
        self.words.push(u16::from(rounds));
    }

    /// Returns to the caller of INT 1Bh.
    pub(super) fn finish(&mut self) {
        self.push(FloppyOperation::Finish as u8, 0);
    }
}

/// State of a floppy call between two steps, with the address of its frame.
#[derive(Debug, Clone, Copy)]
pub(super) struct FloppyCallFrame {
    /// Linear address of the call state in the frame.
    address: u32,
    /// Code of the next step.
    pub(super) step: u8,
    /// Whether the running initialization follows a timeout.
    pub(super) reinitializes: bool,
    /// Whether the drive is on the wanted cylinder.
    pub(super) on_cylinder: bool,
    /// Attempts that are left, the current one included.
    pub(super) attempts: u8,
    /// Repetitions of the current step.
    pub(super) counter: u8,
    /// FDC result byte, external input register or result of a recalibration.
    pub(super) input: u8,
    /// MSR port of the FDC.
    pub(super) status_port: u8,
    /// Whether the last script ended with a timeout.
    pub(super) timed_out: bool,
    /// End of the wait for a ready drive in milliseconds. The value wraps.
    pub(super) ready_wait_end: u16,
    /// Command with its modifier bits in AH.
    pub(super) command: u8,
    /// Device type and unit number in AL.
    pub(super) device: u8,
    /// Transfer size in BX.
    pub(super) transfer_bytes: u16,
    /// Cylinder number in CL.
    pub(super) cylinder: u8,
    /// Size code in CH.
    pub(super) size_code: u8,
    /// Record number in DL.
    pub(super) record: u8,
    /// Head number in DH.
    pub(super) head: u8,
    /// Buffer offset in BP.
    pub(super) buffer_offset: u16,
    /// Buffer segment in ES.
    pub(super) buffer_segment: u16,
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Reads the frame of a floppy call whose state is at `address`.
    pub(super) fn load_floppy_frame(&mut self, address: u32) -> FloppyCallFrame {
        let step = self.read_mem_byte(address + FRAME_STEP);
        let progress = self.read_mem_byte(address + FRAME_PROGRESS);
        let interface = self.read_mem_byte(address + FRAME_INTERFACE);
        let [device, command] = self.read_mem_word(address + FRAME_AX).to_le_bytes();
        let [cylinder, size_code] = self.read_mem_word(address + FRAME_CX).to_le_bytes();
        let [record, head] = self.read_mem_word(address + FRAME_DX).to_le_bytes();
        FloppyCallFrame {
            address,
            step: step & !(STEP_REINITIALIZES | STEP_ON_CYLINDER),
            reinitializes: step & STEP_REINITIALIZES != 0,
            on_cylinder: step & STEP_ON_CYLINDER != 0,
            attempts: progress & 0x0F,
            counter: progress >> 4,
            input: self.read_mem_byte(address + FRAME_INPUT),
            status_port: interface & !INTERFACE_TIMED_OUT,
            timed_out: interface & INTERFACE_TIMED_OUT != 0,
            ready_wait_end: self.read_mem_word(address + FRAME_READY_WAIT_END),
            command,
            device,
            transfer_bytes: self.read_mem_word(address + FRAME_BX),
            cylinder,
            size_code,
            record,
            head,
            buffer_offset: self.read_mem_word(address + FRAME_BP),
            buffer_segment: self.read_mem_word(address + FRAME_ES),
        }
    }

    /// Writes the state and the AX, CX and DX registers of a floppy call to its
    /// frame.
    pub(super) fn store_floppy_frame(&mut self, frame: &FloppyCallFrame) {
        let reinitializes = if frame.reinitializes {
            STEP_REINITIALIZES
        } else {
            0
        };
        let on_cylinder = if frame.on_cylinder {
            STEP_ON_CYLINDER
        } else {
            0
        };
        let address = frame.address;
        self.write_mem_byte(
            address + FRAME_STEP,
            frame.step | reinitializes | on_cylinder,
        );
        self.write_mem_byte(
            address + FRAME_PROGRESS,
            frame.attempts | frame.counter << 4,
        );
        self.write_mem_byte(address + FRAME_INPUT, frame.input);
        self.write_mem_byte(address + FRAME_INTERFACE, frame.status_port);
        self.write_mem_word(address + FRAME_READY_WAIT_END, frame.ready_wait_end);
        for (offset, bytes) in [
            (FRAME_AX, [frame.device, frame.command]),
            (FRAME_CX, [frame.cylinder, frame.size_code]),
            (FRAME_DX, [frame.record, frame.head]),
        ] {
            self.write_mem_word(address + offset, u16::from_le_bytes(bytes));
        }
    }

    /// Sets the carry flag that the caller of a floppy call receives.
    pub(super) fn set_floppy_frame_carry(&mut self, frame: &FloppyCallFrame, carry: bool) {
        let address = frame.address + FRAME_FLAGS;
        let flags = self.read_mem_word(address) & !FLAGS_CARRY;
        self.write_mem_word(address, flags | u16::from(carry));
    }

    /// Writes the script of a step below the call state. A script with free
    /// words ends with the trap for the next step.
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
    use common::{Bus, Cpu, CpuMode, MachineModel, NoTrace};

    use super::{
        super::{floppy_call::FloppyService, tests::TestCpu},
        *,
    };

    /// Cycles that one poll of the interpreter takes at most.
    const POLL_CYCLES: u64 = 50_000;

    /// Cycles of one delay unit.
    const DELAY_UNIT_CYCLES: u64 = 0x400 * 13;

    /// Polls of a wait round.
    const ROUND_POLLS: u64 = 8;

    /// Linear address of the call state in the frame of a test call.
    const TEST_FRAME: u32 = 0x0007_0000;

    /// Ports of the operations that write a port, in the order of the ROM.
    const PORTS: [u16; 13] = [
        0x0094, 0x00CC, 0x00BE, 0x04BE, 0x0019, 0x0017, 0x0015, 0x0009, 0x0023, 0x000B, 0x000D,
        0x0025, 0x000F,
    ];

    /// Advances the bus and serves the interrupts that are due. The FDC
    /// interrupts run their HLE handler.
    pub(in crate::bus::bios) fn advance_with_interrupts(bus: &mut Pc9801Bus<NoTrace>, cycles: u64) {
        let target = bus.current_cycle() + cycles;
        while bus.current_cycle() < target {
            let next = bus.next_event_cycle().unwrap_or(target);
            bus.set_current_cycle(next.clamp(bus.current_cycle() + 1, target));
            while bus.has_irq() {
                match bus.acknowledge_irq() {
                    0x12 => bus.hle_int12h(&mut TestCpu::default()),
                    0x13 => bus.hle_int13h(&mut TestCpu::default()),
                    _ => {}
                }
                bus.io_write_byte(0x08, 0x20);
                bus.io_write_byte(0x00, 0x20);
            }
        }
    }

    /// Polls an FDC status port for the bits of `expected` under `mask`.
    fn poll_status(bus: &mut Pc9801Bus<NoTrace>, port: u16, mask: u8, expected: u8) -> bool {
        for _ in 0..0x1_0000u32 {
            if bus.io_read_byte(port) & mask == expected {
                return true;
            }
            advance_with_interrupts(bus, 100);
        }
        false
    }

    /// Executes the operations of a script like the ROM stub. Returns `None`
    /// after the operation that returns to the caller.
    fn run_script(bus: &mut Pc9801Bus<NoTrace>, address: u32) -> Option<()> {
        let mut pointer = address - SCRIPT_BYTES;
        while pointer < address {
            let [value, operation] = bus.read_mem_word(pointer).to_le_bytes();
            pointer += 2;
            let status_port = u16::from(bus.read_mem_byte(address + FRAME_INTERFACE));
            let mut completed = true;
            match operation {
                0 => return Some(()),
                1 => return None,
                2 => advance_with_interrupts(bus, u64::from(value) * DELAY_UNIT_CYCLES),
                3 | 4 => {
                    completed = (operation == 4 || poll_status(bus, status_port, 0x10, 0x00))
                        && poll_status(bus, status_port, 0xC0, 0x80);
                    if completed {
                        bus.io_write_byte(status_port + 2, value);
                    }
                }
                5 => {
                    completed = poll_status(bus, status_port, 0xC0, 0xC0);
                    if completed {
                        let result = bus.io_read_byte(status_port + 2);
                        bus.write_mem_byte(address + FRAME_INPUT, result);
                    }
                }
                6 | 7 => {
                    let mask = bus.io_read_byte(0x0A);
                    let mask = if operation == 6 {
                        mask | value
                    } else {
                        mask & !value
                    };
                    bus.io_write_byte(0x0A, mask);
                }
                8 => {
                    let rounds = bus.read_mem_byte(pointer);
                    pointer += 2;
                    let flags = if value & 0x0F != 0 { 0x055E } else { 0x055F };
                    let mut polls = u64::from(rounds) * ROUND_POLLS;
                    while polls > 0 && bus.read_byte(flags) & value != value {
                        advance_with_interrupts(bus, POLL_CYCLES);
                        polls -= 1;
                    }
                    completed = polls > 0;
                }
                9 => {
                    let input = bus.io_read_byte(status_port + 4);
                    bus.write_mem_byte(address + FRAME_INPUT, input);
                }
                _ => bus.io_write_byte(PORTS[usize::from(operation - 0x10)], value),
            }
            if !completed {
                let interface = bus.read_mem_byte(address + FRAME_INTERFACE);
                bus.write_mem_byte(address + FRAME_INTERFACE, interface | INTERFACE_TIMED_OUT);
                return Some(());
            }
        }
        Some(())
    }

    /// Runs INT 1Bh with the registers of `cpu` until it returns. A call that
    /// runs in steps gets its frame at [`TEST_FRAME`].
    pub(in crate::bus::bios) fn run_int1bh(bus: &mut Pc9801Bus<NoTrace>, cpu: &mut TestCpu) {
        run_int1bh_with(bus, cpu, |_, _| {});
    }

    /// Runs INT 1Bh like `run_int1bh`. `interrupt` acts as guest code before
    /// each script and gets the code of the step that follows the script.
    pub(in crate::bus::bios) fn run_int1bh_with(
        bus: &mut Pc9801Bus<NoTrace>,
        cpu: &mut TestCpu,
        mut interrupt: impl FnMut(&mut Pc9801Bus<NoTrace>, u8),
    ) {
        bus.hle_int1bh(cpu);
        if cpu.flags() & FLAGS_CARRY == 0 {
            return;
        }
        let address = TEST_FRAME;
        for offset in FRAME_STEP..FRAME_AX {
            bus.write_mem_byte(address + offset, 0);
        }
        for (offset, value) in [
            (FRAME_AX, cpu.ax()),
            (FRAME_BX, cpu.bx()),
            (FRAME_CX, cpu.cx()),
            (FRAME_DX, cpu.dx()),
            (FRAME_BP, cpu.bp()),
            (FRAME_ES, cpu.es()),
        ] {
            bus.write_mem_word(address + offset, value);
        }
        loop {
            bus.run_floppy_step(address, FloppyService::SystemBios);
            let step = bus.load_floppy_frame(address).step;
            interrupt(bus, step);
            if run_script(bus, address).is_none() {
                break;
            }
        }
        cpu.set_ax(bus.read_mem_word(address + FRAME_AX));
        cpu.set_cx(bus.read_mem_word(address + FRAME_CX));
        cpu.set_dx(bus.read_mem_word(address + FRAME_DX));
    }

    #[test]
    fn a_script_with_free_words_ends_with_the_trap_for_the_next_step() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48_000);
        let address = 0x0002_0010;
        for offset in 0..SCRIPT_BYTES {
            bus.write_mem_byte(address - SCRIPT_BYTES + offset, 0xFF);
        }
        let frame = bus.load_floppy_frame(address);
        let mut script = FloppyScript::new();
        script.delay(300);
        script.write_port(FloppyPort::AccessMode, 0x31);
        bus.store_floppy_script(&frame, &script);

        let words: Vec<u16> = (0..5)
            .map(|index| bus.read_mem_word(address - SCRIPT_BYTES + index * 2))
            .collect();
        assert_eq!(words, [0x02FF, 0x022D, 0x1331, 0x0000, 0xFFFF]);
    }

    #[test]
    fn the_frame_keeps_the_state_of_a_call_and_the_registers_of_the_caller() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48_000);
        let address = 0x0002_0010;
        for (offset, value) in [
            (FRAME_AX, 0x1791),
            (FRAME_BX, 0x2000),
            (FRAME_CX, 0x030A),
            (FRAME_DX, 0x0102),
            (FRAME_BP, 0x1234),
            (FRAME_ES, 0x5678),
        ] {
            bus.write_mem_word(address + offset, value);
        }
        let mut frame = bus.load_floppy_frame(address);
        assert_eq!((frame.command, frame.device), (0x17, 0x91));
        assert_eq!((frame.cylinder, frame.head), (0x0A, 0x01));
        assert_eq!((frame.size_code, frame.record), (0x03, 0x02));
        assert_eq!(frame.transfer_bytes, 0x2000);
        assert_eq!(
            (frame.buffer_segment, frame.buffer_offset),
            (0x5678, 0x1234)
        );

        frame.step = 5;
        frame.reinitializes = true;
        frame.attempts = 8;
        frame.counter = 15;
        frame.input = 0x27;
        frame.status_port = 0xC8;
        frame.ready_wait_end = 0xFEDC;
        frame.cylinder = 0x0B;
        bus.store_floppy_frame(&frame);
        bus.set_floppy_frame_carry(&frame, true);
        let loaded = bus.load_floppy_frame(address);

        assert_eq!(format!("{loaded:?}"), format!("{frame:?}"));
        assert_eq!(bus.read_mem_word(address + FRAME_CX), 0x030B);
        assert_eq!(bus.read_mem_word(address + FRAME_FLAGS) & 1, 1);
    }
}
