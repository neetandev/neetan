//! Register access and run control of the `common::Cpu` interface.
//!
//! The setters apply at an instruction boundary, for example while a yield request holds the
//! next instruction start. A setter of IP or a segment load of CS restarts the code fetch.

use super::{
    Intel286,
    descriptor_cache::DescriptorBank,
    register_file::{Register, SegmentRegister},
};

/// FLAGS bits that a write from outside the core can change.
const FLAGS_WRITABLE_MASK: u16 = 0x7FD5;
/// FLAGS bits that read as one.
const FLAGS_FIXED_BITS: u16 = 0x0002;
/// Segment limit that a segment load from outside the core writes.
const REAL_MODE_LIMIT: u16 = 0xFFFF;
/// Shift of a real mode segment base: the selector times 16.
const REAL_MODE_BASE_SHIFT: u32 = 4;

/// Returns the segment register of the core for a segment register of the `common` interface.
fn segment_register(segment: common::SegmentRegister) -> SegmentRegister {
    match segment {
        common::SegmentRegister::ES => SegmentRegister::Es,
        common::SegmentRegister::CS => SegmentRegister::Cs,
        common::SegmentRegister::SS => SegmentRegister::Ss,
        common::SegmentRegister::DS => SegmentRegister::Ds,
    }
}

impl Intel286 {
    /// Returns the IP of the next instruction after the RNI of an instruction and in the reset
    /// routine, else the IP of the executing instruction.
    pub(super) fn architectural_ip(&self) -> u16 {
        if self.instruction_finished || self.events.reset_routine {
            self.instruction_unit.next_instruction_offset()
        } else {
            self.registers.instruction_pointer
        }
    }

    /// Returns the selector of a segment register.
    fn selector(&self, segment: SegmentRegister) -> u16 {
        self.registers.selectors[segment.index()]
    }

    /// Sets the selector of a segment register. The descriptor cache keeps its value.
    fn set_selector(&mut self, segment: SegmentRegister, selector: u16) {
        self.registers.selectors[segment.index()] = selector;
    }

    /// Writes the selector of a segment register, the base of the selector times 16 and the
    /// limit FFFF. The access rights keep their value.
    fn load_real_mode_segment(&mut self, segment: SegmentRegister, selector: u16) {
        self.set_selector(segment, selector);
        let cache = &mut self.registers.caches[DescriptorBank::of_segment(segment).index()];
        cache.base = u32::from(selector) << REAL_MODE_BASE_SHIFT;
        cache.limit = REAL_MODE_LIMIT;
    }

    /// Sets IP and restarts the code fetch at it.
    fn jump_to(&mut self, ip: u16) {
        self.registers.instruction_pointer = ip;
        self.restart_code_fetch(ip);
    }
}

/// `common::Cpu` interface of the core. Inside an instruction IP is the IP of that instruction,
/// and CX of a repeated string keeps its start value until the string ends. The setters apply
/// at an instruction boundary.
impl common::Cpu for Intel286 {
    /// Runs the CPU on the bus. One cycle of the bus is one processor clock. The second
    /// interrupt acknowledge cycle of a sequence calls `acknowledge_irq` exactly once, also when
    /// `has_irq` is false by then. A pending NMI of the bus gives one edge of the NMI input and
    /// is acknowledged at that edge.
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl common::Bus) -> u64 {
        self.run_on_bus(cycles_to_run, bus)
    }

    /// Runs the RESET pulse and the reset routine at once without bus cycles. The CPU then
    /// waits with its first code fetch at FFFFF0, CS F000 and IP FFF0. The GP registers keep
    /// their values.
    fn reset(&mut self) {
        self.reset_without_bus();
    }

    /// Returns true in the halt and the shutdown state.
    fn halted(&self) -> bool {
        Intel286::halted(self)
    }

    /// Runs `reset`, writes SS and CS with the base of the selector times 16 and the limit
    /// FFFF, writes SP and IP and restarts the code fetch at CS:IP. The code fetch at FFFFF0
    /// that the reset latched is dropped. The first bus cycle is the code fetch at CS:IP.
    fn warm_reset(&mut self, ss: u16, sp: u16, cs: u16, ip: u16) {
        self.reset_without_bus();
        self.load_real_mode_segment(SegmentRegister::Ss, ss);
        self.registers.write(Register::Sp, sp);
        self.load_real_mode_segment(SegmentRegister::Cs, cs);
        self.bus.request = None;
        self.jump_to(ip);
    }

    fn ax(&self) -> u16 {
        self.registers.read(Register::Ax)
    }

    fn set_ax(&mut self, v: u16) {
        self.registers.write(Register::Ax, v);
    }

    fn bx(&self) -> u16 {
        self.registers.read(Register::Bx)
    }

    fn set_bx(&mut self, v: u16) {
        self.registers.write(Register::Bx, v);
    }

    fn cx(&self) -> u16 {
        self.registers.read(Register::Cx)
    }

    fn set_cx(&mut self, v: u16) {
        self.registers.write(Register::Cx, v);
    }

    fn dx(&self) -> u16 {
        self.registers.read(Register::Dx)
    }

    fn set_dx(&mut self, v: u16) {
        self.registers.write(Register::Dx, v);
    }

    fn sp(&self) -> u16 {
        self.registers.read(Register::Sp)
    }

    fn set_sp(&mut self, v: u16) {
        self.registers.write(Register::Sp, v);
    }

    fn bp(&self) -> u16 {
        self.registers.read(Register::Bp)
    }

    fn set_bp(&mut self, v: u16) {
        self.registers.write(Register::Bp, v);
    }

    fn si(&self) -> u16 {
        self.registers.read(Register::Si)
    }

    fn set_si(&mut self, v: u16) {
        self.registers.write(Register::Si, v);
    }

    fn di(&self) -> u16 {
        self.registers.read(Register::Di)
    }

    fn set_di(&mut self, v: u16) {
        self.registers.write(Register::Di, v);
    }

    fn es(&self) -> u16 {
        self.selector(SegmentRegister::Es)
    }

    /// Sets the ES selector. The descriptor cache keeps its value.
    fn set_es(&mut self, v: u16) {
        self.set_selector(SegmentRegister::Es, v);
    }

    fn cs(&self) -> u16 {
        self.selector(SegmentRegister::Cs)
    }

    /// Sets the CS selector. The descriptor cache keeps its value and the code fetch goes on.
    fn set_cs(&mut self, v: u16) {
        self.set_selector(SegmentRegister::Cs, v);
    }

    fn ss(&self) -> u16 {
        self.selector(SegmentRegister::Ss)
    }

    /// Sets the SS selector. The descriptor cache keeps its value.
    fn set_ss(&mut self, v: u16) {
        self.set_selector(SegmentRegister::Ss, v);
    }

    fn ds(&self) -> u16 {
        self.selector(SegmentRegister::Ds)
    }

    /// Sets the DS selector. The descriptor cache keeps its value.
    fn set_ds(&mut self, v: u16) {
        self.set_selector(SegmentRegister::Ds, v);
    }

    /// Returns the IP of the next instruction between instructions, else the IP of the
    /// executing instruction.
    fn ip(&self) -> u16 {
        self.architectural_ip()
    }

    /// Sets IP and restarts the code fetch at CS:IP.
    fn set_ip(&mut self, v: u16) {
        self.jump_to(v);
    }

    fn flags(&self) -> u16 {
        self.registers.flags
    }

    /// Sets FLAGS. Bit 1 reads as one, bits 3, 5 and 15 as zero.
    fn set_flags(&mut self, v: u16) {
        self.registers.flags = (v & FLAGS_WRITABLE_MASK) | FLAGS_FIXED_BITS;
    }

    fn cpu_type(&self) -> common::CpuType {
        common::CpuType::I286
    }

    /// Writes the selector, the base of the selector times 16 and the limit FFFF. The access
    /// rights keep their value. A load of CS restarts the code fetch at the IP of the next
    /// instruction.
    fn load_segment_real_mode(&mut self, seg: common::SegmentRegister, selector: u16) {
        let segment = segment_register(seg);
        self.load_real_mode_segment(segment, selector);
        if segment == SegmentRegister::Cs {
            self.jump_to(self.architectural_ip());
        }
    }

    fn segment_base(&self, seg: common::SegmentRegister) -> u32 {
        let bank = DescriptorBank::of_segment(segment_register(seg));
        self.registers.caches[bank.index()].base
    }
}
