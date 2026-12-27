//! BIOS HLE handler implementations.
//!
//! Each handler reads/writes CPU registers directly via the `Cpu` trait.
//! The ROM stubs save AX/DX on the stack (clobbered by the trap OUT),
//! write the vector number to the trap port, and IRET. The Rust side
//! restores AX/DX from the stack before dispatching to the handler.

mod bootstrap;
mod cmt_printer;
mod comed;
mod crt;
mod disk;
mod extended_screen;
mod floppy_call;
mod floppy_interrupt;
mod floppy_script;
mod floppy_transfer;
mod graphics;
mod keyboard;
mod pmode;
mod port_writes;
mod serial_rs232c;
mod timer;

use common::{Cpu, CpuAccess, SegmentRegister, inspect::capture_x86_snapshot, warn};
pub(super) use disk::{F2DD_MODE, F2DD_POINTER, F2HD_MODE, F2HD_POINTER};
pub(super) use graphics::{PRXDUPD_5MHZ_ALLOWED, PRXDUPD_ADDRESS};
pub(super) use port_writes::PORT_WRITE_CAPACITY;

use super::{
    Pc9801Bus,
    dos_adapter::{DosCursorAccess, DosDiskIo, DosMemoryAccess},
};
use crate::{TraceSink, memory::Pc9801Memory};

/// Segment of the BIOS code in the HLE ROM.
pub(super) const BIOS_CODE_SEGMENT: u16 = 0xFD80;

/// ROM offset of the BIOS code region and its metadata header.
pub(super) const BIOS_CODE_OFFSET: usize = 0x15800;

const PAGE_PRESENT: u32 = 0x01;
const PAGE_ACCESSED: u32 = 0x20;
const PAGE_DIRTY: u32 = 0x40;

/// FLAGS carry bit. Set, it requests a change of an IR mask bit, the steps of an
/// INT 1Bh floppy call, or an INT 1Bh call of the bootstrap.
const FLAGS_CARRY: u16 = 0x0001;

/// Interrupt vector of the disk BIOS.
const DISK_BIOS_VECTOR: u8 = 0x1B;

/// Trap code of the start of the bootstrap.
const BOOTSTRAP_VECTOR: u8 = 0xF0;

/// Trap code of the next step of the bootstrap.
const BOOT_STEP_VECTOR: u8 = 0xF1;

/// Trap code of the next step of a floppy call.
const FLOPPY_STEP_VECTOR: u8 = 0xF4;

/// FLAGS zero bit. Set together with the carry bit, it requests the IR mask.
/// Clear with the carry bit set, it requests the IR unmask.
const FLAGS_ZERO: u16 = 0x0040;

/// Requested change of the mask bit of one IR line in the master PIC IMR
/// (I/O port 0002h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InterruptMaskChange {
    /// Leaves the IMR unchanged.
    Keep,
    /// Sets the mask bit.
    Mask,
    /// Clears the mask bit.
    Unmask,
}

/// Encodes the IR mask change in CF and ZF. CF clear keeps the IMR, CF set
/// with ZF clear unmasks the line and CF set with ZF set masks the line.
pub(super) fn request_interrupt_mask_change(cpu: &mut impl Cpu, change: InterruptMaskChange) {
    let flags = cpu.flags() & !(FLAGS_CARRY | FLAGS_ZERO);
    let flags = match change {
        InterruptMaskChange::Keep => flags,
        InterruptMaskChange::Mask => flags | FLAGS_CARRY | FLAGS_ZERO,
        InterruptMaskChange::Unmask => flags | FLAGS_CARRY,
    };
    cpu.set_flags(flags);
}

fn iret_stack_base(cpu: &impl Cpu) -> u32 {
    cpu.segment_base(SegmentRegister::SS)
        .wrapping_add(u32::from(cpu.sp()))
}

fn hle_read_dword(memory: &Pc9801Memory, address: u32) -> u32 {
    memory.read_byte(address) as u32
        | ((memory.read_byte(address + 1) as u32) << 8)
        | ((memory.read_byte(address + 2) as u32) << 16)
        | ((memory.read_byte(address + 3) as u32) << 24)
}

fn hle_write_dword(memory: &mut Pc9801Memory, address: u32, value: u32) {
    memory.write_byte(address, value as u8);
    memory.write_byte(address + 1, (value >> 8) as u8);
    memory.write_byte(address + 2, (value >> 16) as u8);
    memory.write_byte(address + 3, (value >> 24) as u8);
}

fn hle_page_translate_access(
    cr0: u32,
    cr3: u32,
    linear: u32,
    write: bool,
    memory: &mut Pc9801Memory,
) -> u32 {
    if cr0 & 0x8000_0001 != 0x8000_0001 {
        return linear;
    }
    let dir_idx = (linear >> 22) & 0x3FF;
    let tbl_idx = (linear >> 12) & 0x3FF;
    let offset = linear & 0xFFF;
    let pde_addr = (cr3 & 0xFFFFF000) + dir_idx * 4;
    let pde = hle_read_dword(memory, pde_addr);
    if pde & PAGE_PRESENT == 0 {
        return linear;
    }
    let pte_addr = (pde & 0xFFFFF000) + tbl_idx * 4;
    let pte = hle_read_dword(memory, pte_addr);
    if pte & PAGE_PRESENT == 0 {
        return linear;
    }

    let accessed_pde = pde | PAGE_ACCESSED;
    if accessed_pde != pde {
        hle_write_dword(memory, pde_addr, accessed_pde);
    }

    let mut accessed_pte = pte | PAGE_ACCESSED;
    if write {
        accessed_pte |= PAGE_DIRTY;
    }
    if accessed_pte != pte {
        hle_write_dword(memory, pte_addr, accessed_pte);
    }

    (pte & 0xFFFFF000) | offset
}

pub(super) fn hle_page_translate_read(
    cr0: u32,
    cr3: u32,
    linear: u32,
    memory: &mut Pc9801Memory,
) -> u32 {
    hle_page_translate_access(cr0, cr3, linear, false, memory)
}

pub(super) fn hle_page_translate_write(
    cr0: u32,
    cr3: u32,
    linear: u32,
    memory: &mut Pc9801Memory,
) -> u32 {
    hle_page_translate_access(cr0, cr3, linear, true, memory)
}

/// Read-only linear-to-physical translation for HLE accessors that only hold
/// an immutable memory reference and therefore cannot update the accessed and
/// dirty bits. Returns the linear address unchanged when paging is disabled or
/// the mapping is not present.
pub(super) fn hle_page_translate_read_only(
    cr0: u32,
    cr3: u32,
    linear: u32,
    memory: &Pc9801Memory,
) -> u32 {
    if cr0 & 0x8000_0001 != 0x8000_0001 {
        return linear;
    }
    let dir_idx = (linear >> 22) & 0x3FF;
    let tbl_idx = (linear >> 12) & 0x3FF;
    let offset = linear & 0xFFF;
    let pde_addr = (cr3 & 0xFFFFF000) + dir_idx * 4;
    let pde = hle_read_dword(memory, pde_addr);
    if pde & PAGE_PRESENT == 0 {
        return linear;
    }
    let pte_addr = (pde & 0xFFFFF000) + tbl_idx * 4;
    let pte = hle_read_dword(memory, pte_addr);
    if pte & PAGE_PRESENT == 0 {
        return linear;
    }
    (pte & 0xFFFFF000) | offset
}

fn boot_sector_has_signature(data: &[u8]) -> bool {
    data.len() >= 0x400 && data[0x3FE] == 0x55 && data[0x3FF] == 0xAA
}

/// Computes the CGROM byte offset for a Kanji character given JIS row/col.
///
/// The font ROM uses an interleaved layout: each JIS column occupies a 4096-byte block,
/// with rows packed at 16-byte intervals within. Left half at the computed offset,
/// right half at offset + 0x800.
fn cgrom_kanji_offset(jis_row: u8, jis_col: u8) -> u32 {
    let col = (jis_col & 0x7F) as u32;
    let row = (jis_row.wrapping_sub(0x20) & 0x7F) as u32;
    col * 0x1000 + row * 16
}

/// Converts a real mode segment and offset into a linear address.
fn real_mode_address(segment: u16, offset: u16) -> u32 {
    (u32::from(segment) << 4).wrapping_add(u32::from(offset))
}

fn reverse_bits(b: u8) -> u8 {
    let mut v = b;
    v = (v & 0xF0) >> 4 | (v & 0x0F) << 4;
    v = (v & 0xCC) >> 2 | (v & 0x33) << 2;
    (v & 0xAA) >> 1 | (v & 0x55) << 1
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Configures paging state used by HLE BIOS routines (SASI, INT 1Fh, etc.).
    /// When paging is active (CR0.PG + CR0.PE), HLE memory accesses translate
    /// linear addresses through the page tables rooted at CR3.
    pub fn set_hle_paging(&mut self, cr0: u32, cr3: u32) {
        self.hle_cr0 = cr0;
        self.hle_cr3 = cr3;
    }

    /// Executes the pending BIOS HLE operation with direct CPU register access.
    pub(crate) fn execute_bios_hle(&mut self, cpu: &mut impl Cpu) {
        let vector = self.bios.pending_vector();
        self.bios.clear_hle_pending();

        // The assembly stub pushes AX and DX before clobbering them with the
        // trap port address and vector number. Restore the caller's original
        // values and adjust SP so the IRET frame sits at SS:SP+0.
        device::bios::restore_trap_registers(cpu, |address| self.read_mem_word(address));

        if vector == FLOPPY_STEP_VECTOR {
            self.hle_floppy_step(cpu);
            return;
        }

        let function = cpu.ah();
        let subfunction = cpu.al();
        self.trace_call(
            common::trace_id::provider::PC98_BIOS,
            common::TraceCallInterface::Interrupt(u32::from(vector)),
            Some(u64::from(function)),
            Some(u64::from(subfunction)),
            common::TraceCallPhase::Enter,
            None,
        );

        match vector {
            0x08 => self.hle_int08h(cpu),
            0x09 => self.hle_int09h(cpu),
            0x0A => self.display_control.state.vsync_irq_enabled = true,
            0x0C => self.hle_int0ch(cpu),
            0x12 => self.hle_int12h(cpu),
            0x13 => self.hle_int13h(cpu),
            0x18 => {
                self.hle_int18h(cpu);
                self.push_bios_port_writes(cpu);
            }
            0x19 => self.hle_int19h(cpu),
            0x1A => self.hle_int1ah(cpu),
            DISK_BIOS_VECTOR => {
                self.hle_int1bh(cpu);
                if Self::floppy_steps_are_requested(cpu) {
                    return;
                }
            }
            0x1C => self.hle_int1ch(cpu),
            0x1F => self.hle_int1fh(cpu),
            vector
                if dos::trap::SERVED_INTERRUPT_VECTORS.contains(&vector)
                    || dos::DosTrapCode::from_code(vector).is_some() =>
            {
                if let Some(mut neetan_dos) = self.dos.take() {
                    // Capture the guest registers at dispatch entry so the
                    // boundary call events and every event emitted during the
                    // HLE handler carry an atomic snapshot. The handler runs to
                    // completion as one CPU step, so a post-return snapshot
                    // would show clobbered registers.
                    let trace_cycle = self.current_cycle;
                    let trace_clock_hz = self.clocks.cpu_clock_hz;
                    if T::ENABLED
                        && let Some(processor) = self.tracer.snapshot_request()
                    {
                        let snapshot = capture_x86_snapshot(processor, &*cpu);
                        self.tracer.set_pending_snapshot(snapshot);
                    }
                    let dos_entry = dos::DosEntry::from_trap_port_byte(vector);
                    let dos_interface = match dos_entry {
                        dos::DosEntry::Interrupt(vector) => {
                            common::TraceCallInterface::Interrupt(u32::from(vector))
                        }
                        dos::DosEntry::Trap(trap) => {
                            common::TraceCallInterface::EntryPoint(u64::from(trap.code()))
                        }
                    };
                    self.trace_call(
                        common::trace_id::provider::NEETAN_DOS,
                        dos_interface,
                        Some(u64::from(function)),
                        Some(u64::from(subfunction)),
                        common::TraceCallPhase::Enter,
                        None,
                    );
                    let result = {
                        let mut cpu_access = common::CpuRegisterAccess(cpu);
                        let access_page = self.access_page_index();
                        let mut mem_access = DosMemoryAccess::with_paging(
                            &mut self.memory,
                            access_page,
                            self.b_bank_ems,
                            self.vram_ems_bank,
                            self.hle_cr0,
                            self.hle_cr3,
                        );
                        let mut disk_io = DosDiskIo {
                            floppy: &mut self.floppy,
                            sasi: &mut self.sasi,
                            ide: &mut self.ide,
                            machine_model: self.machine_model,
                            current_cycle: self.current_cycle,
                        };
                        let mut cursor_access = DosCursorAccess(&mut self.gdc_master.state);
                        let mut dos_trace = dos::trace_bridge::TraceSinkBridge {
                            sink: &mut self.tracer,
                            cycle: trace_cycle,
                            clock_hz: trace_clock_hz,
                        };
                        neetan_dos.dispatch(
                            dos_entry,
                            &mut cpu_access,
                            &mut mem_access,
                            &mut disk_io,
                            &mut cursor_access,
                            &mut dos_trace,
                        );
                        cpu_access.ax()
                    };
                    // The exit call event still carries the entry snapshot, so
                    // the syscall arguments stay visible on either boundary.
                    self.trace_call(
                        common::trace_id::provider::NEETAN_DOS,
                        dos_interface,
                        Some(u64::from(function)),
                        Some(u64::from(subfunction)),
                        common::TraceCallPhase::Exit,
                        Some(u64::from(result)),
                    );
                    if T::ENABLED {
                        self.tracer.clear_pending_snapshot();
                    }
                    self.dos = Some(neetan_dos);
                }
            }
            0xD2 => {}
            BOOTSTRAP_VECTOR => self.hle_bootstrap(cpu),
            BOOT_STEP_VECTOR => self.hle_boot_step(cpu),
            0xF3 => self.hle_n88_basic_entry(),
            _ => {}
        }

        self.trace_call(
            common::trace_id::provider::PC98_BIOS,
            common::TraceCallInterface::Interrupt(u32::from(vector)),
            Some(u64::from(function)),
            Some(u64::from(subfunction)),
            common::TraceCallPhase::Exit,
            Some(u64::from(cpu.ax())),
        );
    }

    fn hle_n88_basic_entry(&mut self) {
        warn!("N88-BASIC ROM entry invoked; this software requires an original ROM to run");
    }

    fn hle_linear_address(&self, cpu: &impl Cpu, seg: SegmentRegister, off: u32) -> u32 {
        cpu.segment_base(seg).wrapping_add(off)
    }

    fn hle_physical_address(
        &mut self,
        cpu: &impl Cpu,
        seg: SegmentRegister,
        off: u32,
        write: bool,
    ) -> u32 {
        let linear = self.hle_linear_address(cpu, seg, off);
        hle_page_translate_access(self.hle_cr0, self.hle_cr3, linear, write, &mut self.memory)
    }

    fn hle_read_byte(&mut self, cpu: &impl Cpu, seg: SegmentRegister, off: u32) -> u8 {
        let phys = self.hle_physical_address(cpu, seg, off, false);
        self.read_byte_direct(phys)
    }

    fn hle_write_byte(&mut self, cpu: &impl Cpu, seg: SegmentRegister, off: u32, value: u8) {
        let phys = self.hle_physical_address(cpu, seg, off, true);
        self.write_byte_with_access_page(phys, value);
    }

    fn set_iret_cf(&mut self, cpu: &impl Cpu, error: bool) {
        let base = iret_stack_base(cpu);
        let flags_addr = base + 0x04;
        let mut flags = self.read_mem_word(flags_addr);
        if error {
            flags |= 0x0001;
        } else {
            flags &= !0x0001;
        }
        self.write_mem_word(flags_addr, flags);
    }

    fn write_result_ah_cf(&mut self, cpu: &mut impl Cpu, result_ah: u8) {
        cpu.set_ah(result_ah);
        self.set_iret_cf(cpu, result_ah >= 0x20);
    }

    fn read_mem_byte(&mut self, addr: u32) -> u8 {
        let phys = hle_page_translate_read(self.hle_cr0, self.hle_cr3, addr, &mut self.memory);
        self.read_byte_with_access_page(phys)
    }

    pub(super) fn read_mem_word(&mut self, addr: u32) -> u16 {
        u16::from(self.read_mem_byte(addr)) | (u16::from(self.read_mem_byte(addr + 1)) << 8)
    }

    fn write_mem_byte(&mut self, addr: u32, value: u8) {
        let phys = hle_page_translate_write(self.hle_cr0, self.hle_cr3, addr, &mut self.memory);
        self.write_byte_with_access_page(phys, value);
    }

    fn write_mem_word(&mut self, addr: u32, value: u16) {
        self.write_mem_byte(addr, value as u8);
        self.write_mem_byte(addr + 1, (value >> 8) as u8);
    }

    fn ram_read_u16(&self, addr: usize) -> u16 {
        u16::from_le_bytes([self.memory.state.ram[addr], self.memory.state.ram[addr + 1]])
    }

    fn ram_write_u16(&mut self, addr: usize, value: u16) {
        let bytes = value.to_le_bytes();
        self.memory.state.ram[addr] = bytes[0];
        self.memory.state.ram[addr + 1] = bytes[1];
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, Cpu, CpuMode, CpuType, MachineModel, NoTrace, SegmentRegister};
    use device::{
        disk::{HddFormat, HddGeometry, HddImage},
        floppy::{
            FloppyImage,
            d88::{
                D88_SINGLE_DENSITY_FLAG, D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_ID_ADDRESS_MARK,
                D88Disk, D88MediaType, D88Sector,
            },
        },
    };

    use super::{
        PAGE_ACCESSED, PAGE_DIRTY,
        disk::{SLAVE_PIC_MASK_FDC_1MB, SLAVE_PIC_MASK_FDC_640K},
        floppy_script::tests::run_int1bh,
        hle_page_translate_read, hle_page_translate_write, hle_read_dword, hle_write_dword,
    };
    use crate::{BootDevice, Pc9801Bus, memory::Pc9801Memory, scheduler::Event98};

    #[derive(Default)]
    pub(super) struct TestCpu {
        ax: u16,
        bx: u16,
        cx: u16,
        dx: u16,
        sp: u16,
        bp: u16,
        si: u16,
        di: u16,
        es: u16,
        cs: u16,
        ss: u16,
        ds: u16,
        ip: u16,
        flags: u16,
        es_base: u32,
        cs_base: u32,
        ss_base: u32,
        ds_base: u32,
    }

    impl TestCpu {
        pub(super) fn set_segment_base_for_test(&mut self, seg: SegmentRegister, base: u32) {
            match seg {
                SegmentRegister::ES => self.es_base = base,
                SegmentRegister::CS => self.cs_base = base,
                SegmentRegister::SS => self.ss_base = base,
                SegmentRegister::DS => self.ds_base = base,
            }
        }
    }

    impl Cpu for TestCpu {
        fn run_for(&mut self, _cycles_to_run: u64, _bus: &mut impl Bus) -> u64 {
            0
        }

        fn reset(&mut self) {}

        fn halted(&self) -> bool {
            false
        }

        fn ax(&self) -> u16 {
            self.ax
        }

        fn set_ax(&mut self, v: u16) {
            self.ax = v;
        }

        fn bx(&self) -> u16 {
            self.bx
        }

        fn set_bx(&mut self, v: u16) {
            self.bx = v;
        }

        fn cx(&self) -> u16 {
            self.cx
        }

        fn set_cx(&mut self, v: u16) {
            self.cx = v;
        }

        fn dx(&self) -> u16 {
            self.dx
        }

        fn set_dx(&mut self, v: u16) {
            self.dx = v;
        }

        fn sp(&self) -> u16 {
            self.sp
        }

        fn set_sp(&mut self, v: u16) {
            self.sp = v;
        }

        fn bp(&self) -> u16 {
            self.bp
        }

        fn set_bp(&mut self, v: u16) {
            self.bp = v;
        }

        fn si(&self) -> u16 {
            self.si
        }

        fn set_si(&mut self, v: u16) {
            self.si = v;
        }

        fn di(&self) -> u16 {
            self.di
        }

        fn set_di(&mut self, v: u16) {
            self.di = v;
        }

        fn es(&self) -> u16 {
            self.es
        }

        fn set_es(&mut self, v: u16) {
            self.es = v;
            self.es_base = u32::from(v) << 4;
        }

        fn cs(&self) -> u16 {
            self.cs
        }

        fn set_cs(&mut self, v: u16) {
            self.cs = v;
            self.cs_base = u32::from(v) << 4;
        }

        fn ss(&self) -> u16 {
            self.ss
        }

        fn set_ss(&mut self, v: u16) {
            self.ss = v;
            self.ss_base = u32::from(v) << 4;
        }

        fn ds(&self) -> u16 {
            self.ds
        }

        fn set_ds(&mut self, v: u16) {
            self.ds = v;
            self.ds_base = u32::from(v) << 4;
        }

        fn ip(&self) -> u16 {
            self.ip
        }

        fn set_ip(&mut self, v: u16) {
            self.ip = v;
        }

        fn flags(&self) -> u16 {
            self.flags
        }

        fn set_flags(&mut self, v: u16) {
            self.flags = v;
        }

        fn cpu_type(&self) -> CpuType {
            CpuType::I386
        }

        fn load_segment_real_mode(&mut self, seg: SegmentRegister, selector: u16) {
            match seg {
                SegmentRegister::ES => self.set_es(selector),
                SegmentRegister::CS => self.set_cs(selector),
                SegmentRegister::SS => self.set_ss(selector),
                SegmentRegister::DS => self.set_ds(selector),
            }
        }

        fn segment_base(&self, seg: SegmentRegister) -> u32 {
            match seg {
                SegmentRegister::ES => self.es_base,
                SegmentRegister::CS => self.cs_base,
                SegmentRegister::SS => self.ss_base,
                SegmentRegister::DS => self.ds_base,
            }
        }
    }

    fn test_bus() -> Pc9801Bus<NoTrace> {
        Pc9801Bus::new(MachineModel::PC9801RA, CpuMode::Low, 48000)
    }

    fn test_memory() -> Pc9801Memory {
        Pc9801Memory::new(MachineModel::PC9801RA, 0x400000)
    }

    fn write_bus_dword(bus: &mut Pc9801Bus<NoTrace>, address: u32, value: u32) {
        bus.write_byte(address, value as u8);
        bus.write_byte(address + 1, (value >> 8) as u8);
        bus.write_byte(address + 2, (value >> 16) as u8);
        bus.write_byte(address + 3, (value >> 24) as u8);
    }

    fn setup_hle_page_tables(bus: &mut Pc9801Bus<NoTrace>) {
        const PAGE_PRESENT_WRITE: u32 = 0x03;
        let page_dir = 0x0008_0000;
        let page_table = 0x0008_1000;

        write_bus_dword(bus, page_dir, page_table | PAGE_PRESENT_WRITE);
        for page in 0..256u32 {
            write_bus_dword(
                bus,
                page_table + page * 4,
                (page * 0x1000) | PAGE_PRESENT_WRITE,
            );
        }

        write_bus_dword(bus, page_table + 0x20 * 4, 0x0003_0000 | PAGE_PRESENT_WRITE);
        bus.set_hle_paging(0x8000_0001, page_dir);
    }

    fn write_bus_word(bus: &mut Pc9801Bus<NoTrace>, address: u32, value: u16) {
        bus.write_byte(address, value as u8);
        bus.write_byte(address + 1, (value >> 8) as u8);
    }

    pub(super) fn read_bus_word(bus: &mut Pc9801Bus<NoTrace>, address: u32) -> u16 {
        u16::from(bus.read_byte(address)) | (u16::from(bus.read_byte(address + 1)) << 8)
    }

    fn test_hdm_floppy(first_sector_byte: u8) -> FloppyImage {
        let mut data = vec![0u8; 1_261_568];
        data[0] = first_sector_byte;
        FloppyImage::from_hdm_bytes(&data).unwrap()
    }

    #[test]
    fn hle_translate_read_sets_accessed_bits() {
        let mut memory = test_memory();
        let cr0 = 0x8000_0001;
        let cr3 = 0x0000_1000;
        let linear = 0x0040_1234;
        let pde_addr = cr3 + 4;
        let pte_addr = 0x0000_2004;

        hle_write_dword(&mut memory, pde_addr, 0x0000_2003);
        hle_write_dword(&mut memory, pte_addr, 0x0000_3003);

        let physical = hle_page_translate_read(cr0, cr3, linear, &mut memory);

        assert_eq!(physical, 0x0000_3234);
        assert_eq!(
            hle_read_dword(&memory, pde_addr),
            0x0000_2003 | PAGE_ACCESSED
        );
        assert_eq!(
            hle_read_dword(&memory, pte_addr),
            0x0000_3003 | PAGE_ACCESSED
        );
    }

    #[test]
    fn hle_translate_write_sets_accessed_and_dirty_bits() {
        let mut memory = test_memory();
        let cr0 = 0x8000_0001;
        let cr3 = 0x0000_1000;
        let linear = 0x0040_1234;
        let pde_addr = cr3 + 4;
        let pte_addr = 0x0000_2004;

        hle_write_dword(&mut memory, pde_addr, 0x0000_2003);
        hle_write_dword(&mut memory, pte_addr, 0x0000_3003);

        let physical = hle_page_translate_write(cr0, cr3, linear, &mut memory);

        assert_eq!(physical, 0x0000_3234);
        assert_eq!(
            hle_read_dword(&memory, pde_addr),
            0x0000_2003 | PAGE_ACCESSED
        );
        assert_eq!(
            hle_read_dword(&memory, pte_addr),
            0x0000_3003 | PAGE_ACCESSED | PAGE_DIRTY
        );
    }

    #[test]
    fn hle_translate_non_present_returns_linear_without_side_effects() {
        let mut memory = test_memory();
        let cr0 = 0x8000_0001;
        let cr3 = 0x0000_1000;
        let linear = 0x0040_1234;
        let pde_addr = cr3 + 4;

        hle_write_dword(&mut memory, pde_addr, 0x0000_2002);

        let physical = hle_page_translate_write(cr0, cr3, linear, &mut memory);

        assert_eq!(physical, linear);
        assert_eq!(hle_read_dword(&memory, pde_addr), 0x0000_2002);
    }

    #[test]
    fn hle_translate_paging_disabled_returns_linear() {
        let mut memory = test_memory();
        let linear = 0x0040_1234;

        let physical = hle_page_translate_write(0, 0x0000_1000, linear, &mut memory);

        assert_eq!(physical, linear);
    }

    #[test]
    fn execute_bios_hle_restores_saved_registers_from_paged_stack() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_sp(0);
        cpu.set_segment_base_for_test(SegmentRegister::SS, 0x0002_0000);

        write_bus_word(&mut bus, 0x0002_0000, 0xAAAA);
        write_bus_word(&mut bus, 0x0002_0002, 0xBBBB);
        write_bus_word(&mut bus, 0x0003_0000, 0x5678);
        write_bus_word(&mut bus, 0x0003_0002, 0x0500);
        bus.bios.write_trap_port(0x1C);

        bus.execute_bios_hle(&mut cpu);

        assert_eq!(cpu.dx(), 0x5678);
        assert_eq!(cpu.ax(), 0x0500);
        assert_eq!(cpu.sp(), 0x0004);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0000), 0xAAAA);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0002), 0xBBBB);
    }

    #[test]
    fn execute_bios_hle_pushes_the_int18h_port_write_frame_on_the_paged_stack() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_sp(0x0010);
        cpu.set_bx(0x2222);
        cpu.set_cx(0x3333);
        cpu.set_segment_base_for_test(SegmentRegister::SS, 0x0002_0000);

        write_bus_word(&mut bus, 0x0003_0010, 0x5678);
        write_bus_word(&mut bus, 0x0003_0012, 0x4000);
        bus.bios.write_trap_port(0x18);

        bus.execute_bios_hle(&mut cpu);

        assert_eq!(cpu.sp(), 0x0008);
        let frame: Vec<u16> = (0..6)
            .map(|index| read_bus_word(&mut bus, 0x0003_0008 + 2 * index))
            .collect();
        assert_eq!(frame, [1, 0x0A0D, 0x2222, 0x3333, 0x5678, 0x4000]);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0008), 0);
        assert_eq!(read_bus_word(&mut bus, 0x0002_000A), 0);
    }

    #[test]
    fn int1bh_fdd_read_gives_the_dma_controller_the_linear_address() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        bus.insert_floppy(0, test_hdm_floppy(0xA5), None);

        let mut cpu = TestCpu::default();
        cpu.set_ax(0x4690);
        cpu.set_bx(1024);
        cpu.set_cx(0x0300);
        cpu.set_dx(0x0001);
        cpu.set_bp(0);
        cpu.set_es(0x2000);

        run_int1bh(&mut bus, &mut cpu);

        assert_eq!(cpu.ah(), 0x00);
        assert_eq!(bus.read_byte(0x0002_0000), 0xA5);
        assert_eq!(bus.read_byte(0x0003_0000), 0x00, "the page of the buffer");
    }

    /// Bytes of an EMS page.
    const EMS_PAGE_BYTES: u32 = 0x4000;

    /// Returns `count` bytes from the linear address `address`.
    fn read_bus_bytes(bus: &mut Pc9801Bus<NoTrace>, address: u32, count: u32) -> Vec<u8> {
        (address..address + count)
            .map(|address| bus.read_byte(address))
            .collect()
    }

    /// Reads the sector R3 with INT 1Bh into the buffer at offset 0000h of
    /// `segment`.
    fn read_sector_3_into(bus: &mut Pc9801Bus<NoTrace>, segment: u16) {
        let result = int1bh_floppy_call_at(bus, (0x56, 0x90), (0, 0, 3, 3), 1024, segment);
        assert_eq!(result, 0x00);
    }

    #[test]
    fn int1bh_fdd_read_reaches_the_ems_page_of_a_page_frame_slot() {
        const FIRST_PAGE: u32 = 0x0012_0000;
        const SECOND_PAGE: u32 = FIRST_PAGE + EMS_PAGE_BYTES;
        for machine_model in [MachineModel::PC9801RA, MachineModel::PC9821AP] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.insert_floppy(0, test_defect_floppy(0x00), None);
            bus.memory.enable_ems_page_frame();
            bus.memory.map_ems_page_frame_slot(1, Some(FIRST_PAGE));
            read_sector_3_into(&mut bus, 0xC400);
            assert_eq!(read_bus_bytes(&mut bus, 0x000C_4000, 1025)[1023..], [3, 0]);

            bus.memory.map_ems_page_frame_slot(1, Some(SECOND_PAGE));
            assert_eq!(read_bus_bytes(&mut bus, 0x000C_4000, 1024), [0; 1024]);
            bus.memory.map_ems_page_frame_slot(2, Some(FIRST_PAGE));
            assert_eq!(read_bus_bytes(&mut bus, 0x000C_8000, 1024), [3; 1024]);
            let page = |address| (0..1024).map(move |offset| address + offset);
            assert!(page(FIRST_PAGE).all(|address| bus.memory.read_byte(address) == 3));
            assert!(page(SECOND_PAGE).all(|address| bus.memory.read_byte(address) == 0));
        }
    }

    #[test]
    fn int1bh_fdd_read_reaches_the_upper_memory_blocks() {
        const BACKING: u32 = 0x0014_0000;
        for backing in [None, Some(BACKING)] {
            let mut bus = test_bus();
            bus.insert_floppy(0, test_defect_floppy(0x00), None);
            bus.memory.enable_ems_page_frame();
            bus.memory.enable_umb_region(backing);
            read_sector_3_into(&mut bus, 0xD200);
            assert_eq!(
                read_bus_bytes(&mut bus, 0x000D_2000, 1024),
                [3; 1024],
                "{backing:?}"
            );
            assert_eq!(bus.read_byte(0x000D_2400), 0, "{backing:?}");
            // The region starts at C0000h.
            let stored = bus.memory.read_byte(BACKING + 0x1_2000);
            assert_eq!(stored, if backing.is_some() { 3 } else { 0 });
        }
    }

    /// Writes the buffer at offset 0000h of `segment` to the sector R3 with
    /// INT 1Bh and returns the data of the sector.
    fn write_sector_3_from(bus: &mut Pc9801Bus<NoTrace>, segment: u16) -> Vec<u8> {
        let result = int1bh_floppy_call_at(bus, (0x55, 0x90), (0, 0, 3, 3), 1024, segment);
        assert_eq!(result, 0x00);
        let floppy = bus.floppy.drive(0).expect("the disk is inserted");
        let sector = floppy.sector_at_index(0, 2).expect("the sector exists");
        sector.data.clone()
    }

    #[test]
    fn int1bh_fdd_write_takes_the_ems_page_of_a_page_frame_slot() {
        const FIRST_PAGE: u32 = 0x0012_0000;
        const SECOND_PAGE: u32 = FIRST_PAGE + EMS_PAGE_BYTES;
        for machine_model in [MachineModel::PC9801RA, MachineModel::PC9821AP] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.insert_floppy(0, test_defect_floppy(0x00), None);
            bus.memory.enable_ems_page_frame();
            for (page, value) in [(FIRST_PAGE, 0xA1), (SECOND_PAGE, 0xA2)] {
                bus.memory.map_ems_page_frame_slot(1, Some(page));
                for offset in 0..1024 {
                    bus.write_byte(0x000C_4000 + offset, value);
                }
            }
            assert_eq!(write_sector_3_from(&mut bus, 0xC400), [0xA2; 1024]);
            bus.memory.map_ems_page_frame_slot(1, Some(FIRST_PAGE));
            assert_eq!(write_sector_3_from(&mut bus, 0xC400), [0xA1; 1024]);
        }
    }

    #[test]
    fn int1bh_fdd_write_takes_the_upper_memory_blocks() {
        for backing in [None, Some(0x0014_0000)] {
            let mut bus = test_bus();
            bus.insert_floppy(0, test_defect_floppy(0x00), None);
            bus.memory.enable_ems_page_frame();
            bus.memory.enable_umb_region(backing);
            for offset in 0..1024 {
                bus.write_byte(0x000D_2000 + offset, 0xA3);
            }
            let data = write_sector_3_from(&mut bus, 0xD200);
            assert_eq!(data, [0xA3; 1024], "{backing:?}");
        }
    }

    #[test]
    fn int1bh_fdd_writes_and_formats_return_the_fdc_errors() {
        const WRITE: u8 = 0x75;
        const FORMAT: u8 = 0x7D;
        for machine_model in DUAL_MODE_MODELS {
            for (media_type, device, size_code, sectors) in [
                (D88MediaType::Disk2HD, 0x90, 3, 8),
                (D88MediaType::Disk2DD, 0x70, 2, 9),
            ] {
                let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
                bus.initialize_post_boot_state();
                activate_interface(&mut bus, device);
                let mut track = test_track(0, 1..=sectors, size_code);
                track[1].status = 0xA0;
                let floppy = |protected| {
                    FloppyImage::from_d88(D88Disk::from_tracks(
                        String::new(),
                        protected,
                        media_type,
                        vec![Some(track.clone())],
                    ))
                };
                bus.insert_floppy(0, floppy(false), None);
                let sector_bytes = 128 << size_code;
                let other_density = device ^ 0x80;
                for (name, command, device, record, bytes, result) in [
                    ("success", WRITE, device, 1, sector_bytes, 0x00),
                    ("ID CRC", WRITE, device, 2, sector_bytes, 0xA0),
                    ("no sector", WRITE, device, 20, sector_bytes, 0xC0),
                    (
                        "past the EOT",
                        WRITE,
                        device,
                        sectors,
                        2 * sector_bytes,
                        0x30,
                    ),
                    ("no disk", WRITE, device | 1, 1, sector_bytes, 0x60),
                    ("density", WRITE, other_density, 1, sector_bytes, 0xE0),
                    ("no disk", FORMAT, device | 1, 1, 32, 0x60),
                ] {
                    let sector = (0, 0, record, size_code);
                    assert_eq!(
                        int1bh_floppy_call(&mut bus, (command, device), sector, bytes),
                        result,
                        "{machine_model:?} {command:02X}h {device:02X}h {name}"
                    );
                }

                let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
                bus.initialize_post_boot_state();
                activate_interface(&mut bus, device);
                bus.insert_floppy(0, floppy(true), None);
                let before = bus.floppy_image_bytes(0);
                for command in [WRITE, FORMAT] {
                    let sector = (0, 0, 1, size_code);
                    assert_eq!(
                        int1bh_floppy_call(&mut bus, (command, device), sector, 32),
                        0x70,
                        "{machine_model:?} {command:02X}h {device:02X}h protected"
                    );
                }
                assert_eq!(bus.floppy_image_bytes(0), before);
            }
        }
    }

    #[test]
    fn int1bh_fdd_calls_write_and_read_deleted_data() {
        for machine_model in DUAL_MODE_MODELS {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            bus.insert_floppy(0, test_defect_floppy(0x00), None);
            for offset in 0..1024 {
                bus.write_byte(0x0002_0000 + offset, 0x5A);
            }
            for (command, result) in [(0x59, 0x00), (0x56, 0x10), (0x5C, 0x00), (0x55, 0x00)] {
                let sector = (0, 0, 3, 3);
                assert_eq!(
                    int1bh_floppy_call(&mut bus, (command, 0x90), sector, 1024),
                    result,
                    "{machine_model:?} {command:02X}h"
                );
                assert_eq!(bus.read_byte(0x0002_03FF), 0x5A, "{machine_model:?}");
            }
            let result = int1bh_floppy_call(&mut bus, (0x5C, 0x90), (0, 0, 3, 3), 1024);
            assert_eq!(result, 0x10, "{machine_model:?}");
        }
    }

    #[test]
    fn int1bh_fdd_functions_without_an_operation_only_seek() {
        for machine_model in DUAL_MODE_MODELS {
            let mut bus = test_boot(
                machine_model,
                [test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new())],
                None,
            );
            for (function, cylinder) in [(0x18, 5), (0x1B, 6), (0x1F, 7)] {
                let sector = (cylinder, 0, 0, 0);
                let result = int1bh_floppy_call(&mut bus, (function, 0x90), sector, 0);
                assert_eq!(result, 0x00, "{machine_model:?} {function:02X}h");
                assert_eq!(bus.memory.state.ram[0x056B], cylinder, "{machine_model:?}");
            }
            for function in [0x08, 0x0B, 0x0F] {
                let result = int1bh_floppy_call(&mut bus, (function, 0x91), (0, 0, 0, 0), 0);
                assert_eq!(result, 0x00, "{machine_model:?} {function:02X}h");
            }
        }
    }

    /// The forced ready signal of the 640 KB interface reports an empty drive
    /// as ready. The PC-9801VM generation checks the ready line of the drive
    /// before the sense.
    #[test]
    fn int1bh_fdd_sense_of_an_empty_640k_drive_follows_the_generation() {
        use MachineModel::{PC9801RA, PC9801RS, PC9801VM, PC9801VX, PC9821AP, PC9821AS};
        for (machine_model, results) in [
            (PC9801VM, [0x60, 0x68, 0x60]),
            (PC9801VX, [0x60, 0x68, 0x60]),
            (PC9801RS, [0x07, 0x0F, 0x0F]),
            (PC9801RA, [0x07, 0x0F, 0x0F]),
            (PC9821AS, [0x07, 0x0F, 0x0F]),
            (PC9821AP, [0x07, 0x0F, 0x0F]),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            activate_interface(&mut bus, 0x70);
            for (command, expected) in [0x04, 0x84, 0xC4].into_iter().zip(results) {
                assert_eq!(
                    int1bh_floppy_call(&mut bus, (command, 0x71), (0, 0, 0, 0), 0),
                    expected,
                    "{machine_model:?} {command:02X}h"
                );
            }
        }
    }

    /// Builds a 1024-byte sector of cylinder 0 filled with `fill`.
    fn test_sector(head: u8, record: u8, status: u8, fill: u8) -> D88Sector {
        test_sector_with_size(head, record, 3, status, fill)
    }

    /// Builds a sector of cylinder 0 with the size code `size_code`, filled
    /// with `fill`.
    fn test_sector_with_size(
        head: u8,
        record: u8,
        size_code: u8,
        status: u8,
        fill: u8,
    ) -> D88Sector {
        D88Sector {
            cylinder: 0,
            head,
            record,
            size_code,
            sector_count: 3,
            mfm_flag: 0x00,
            deleted: 0x00,
            status,
            reserved: [0; 5],
            data: vec![fill; 128 << size_code],
            source_offset: None,
        }
    }

    /// Builds a 2HD floppy from the sectors of track 0 (head 0) and track 1
    /// (head 1).
    fn test_floppy_from_tracks(head_0: Vec<D88Sector>, head_1: Vec<D88Sector>) -> FloppyImage {
        test_floppy_of_media(D88MediaType::Disk2HD, head_0, head_1)
    }

    /// Builds a floppy of the given media type from the sectors of track 0
    /// (head 0) and track 1 (head 1).
    fn test_floppy_of_media(
        media_type: D88MediaType,
        head_0: Vec<D88Sector>,
        head_1: Vec<D88Sector>,
    ) -> FloppyImage {
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            media_type,
            vec![Some(head_0), Some(head_1)],
        ))
    }

    /// Builds the sectors `records` of one track, each filled with its record
    /// number.
    fn test_track(
        head: u8,
        records: impl IntoIterator<Item = u8>,
        size_code: u8,
    ) -> Vec<D88Sector> {
        records
            .into_iter()
            .map(|record| test_sector_with_size(head, record, size_code, 0x00, record))
            .collect()
    }

    /// Builds a track with `count` sectors of 512 bytes that hold zeros.
    fn zeroed_track(count: u8) -> Vec<D88Sector> {
        let mut track = test_track(0, 1..=count, 2);
        for sector in &mut track {
            sector.data.fill(0);
        }
        track
    }

    /// Returns the sectors of `track` recorded in FM.
    fn recorded_in_fm(mut track: Vec<D88Sector>) -> Vec<D88Sector> {
        for sector in &mut track {
            sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        }
        track
    }

    /// Returns `track` with the ID address mark of `record` missing.
    fn without_id_mark(mut track: Vec<D88Sector>, record: u8) -> Vec<D88Sector> {
        for sector in &mut track {
            if sector.record == record {
                sector.status = D88_STATUS_NO_ID_ADDRESS_MARK;
            }
        }
        track
    }

    /// Builds a 2HD floppy whose track 0 holds the sectors R1 to R3, each
    /// filled with its record number. Sector R2 carries `defect_status`.
    /// Track 1 holds the sectors R1 to R3 of head 1 filled with 99h.
    fn test_defect_floppy(defect_status: u8) -> FloppyImage {
        test_floppy_from_tracks(
            (1..=3u8)
                .map(|record| {
                    let status = if record == 2 { defect_status } else { 0x00 };
                    test_sector(0, record, status, record)
                })
                .collect(),
            (1..=3u8)
                .map(|record| test_sector(1, record, 0x00, 0x99))
                .collect(),
        )
    }

    /// Runs the INT 1Bh floppy call AH, AL for `bytes` bytes of the sector
    /// C/H/R/N with the buffer 2000:0000 and returns the result in AH.
    fn int1bh_floppy_call(
        bus: &mut Pc9801Bus<NoTrace>,
        command: (u8, u8),
        sector: (u8, u8, u8, u8),
        bytes: u16,
    ) -> u8 {
        int1bh_floppy_call_at(bus, command, sector, bytes, 0x2000)
    }

    /// Runs the INT 1Bh floppy call like `int1bh_floppy_call` with the buffer at
    /// offset 0000h of `segment`.
    fn int1bh_floppy_call_at(
        bus: &mut Pc9801Bus<NoTrace>,
        (ah, al): (u8, u8),
        (cylinder, head, record, size_code): (u8, u8, u8, u8),
        bytes: u16,
        segment: u16,
    ) -> u8 {
        let mut cpu = TestCpu::default();
        cpu.set_ax(u16::from(ah) << 8 | u16::from(al));
        cpu.set_bx(bytes);
        cpu.set_cx(u16::from(size_code) << 8 | u16::from(cylinder));
        cpu.set_dx(u16::from(head) << 8 | u16::from(record));
        cpu.set_bp(0);
        cpu.set_es(segment);
        cpu.set_segment_base_for_test(SegmentRegister::ES, u32::from(segment) << 4);
        run_int1bh(bus, &mut cpu);
        cpu.ah()
    }

    /// Reads three sectors from R1 of cylinder 0, head 0 with INT 1Bh and the
    /// command `ah` into 2000:0000 and returns the result in AH.
    fn int1bh_read_three_sectors(bus: &mut Pc9801Bus<NoTrace>, ah: u8) -> u8 {
        int1bh_floppy_call(bus, (ah, 0x90), (0, 0, 1, 3), 3 * 1024)
    }

    /// INT 1Bh read data with MF and seek.
    const READ_DATA: u8 = 0x56;

    /// INT 1Bh read data with MT, MF and seek.
    const READ_DATA_MULTI_TRACK: u8 = 0xD6;

    #[test]
    fn int1bh_fdd_read_transfers_a_sector_with_a_data_crc_error_and_stops() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xB0), None);

        assert_eq!(int1bh_read_three_sectors(&mut bus, READ_DATA), 0xB0);
        assert_eq!(bus.read_byte(0x0002_0000), 1);
        assert_eq!(bus.read_byte(0x0002_0400), 2);
        assert_eq!(bus.read_byte(0x0002_07FF), 2);
        assert_eq!(bus.read_byte(0x0002_0800), 0);
    }

    #[test]
    fn int1bh_fdd_multi_track_read_stops_at_a_data_crc_error_on_head_0() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xB0), None);

        assert_eq!(
            int1bh_read_three_sectors(&mut bus, READ_DATA_MULTI_TRACK),
            0xB0
        );
        assert_eq!(bus.read_byte(0x0002_0400), 2);
        assert_eq!(bus.read_byte(0x0002_0800), 0);
    }

    #[test]
    fn int1bh_fdd_read_stops_before_a_sector_with_an_id_crc_error() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xA0), None);

        assert_eq!(int1bh_read_three_sectors(&mut bus, READ_DATA), 0xA0);
        assert_eq!(bus.read_byte(0x0002_0000), 1);
        assert_eq!(bus.read_byte(0x0002_0400), 0);
    }

    #[test]
    fn int1bh_fdd_read_stops_before_a_sector_without_a_data_address_mark() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xF0), None);

        assert_eq!(int1bh_read_three_sectors(&mut bus, READ_DATA), 0xF0);
        assert_eq!(bus.read_byte(0x0002_0400), 0);
    }

    #[test]
    fn int1bh_fdd_read_misses_a_sector_without_an_id_address_mark() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xE0), None);

        assert_eq!(int1bh_read_three_sectors(&mut bus, READ_DATA), 0xE0);
        assert_eq!(bus.read_byte(0x0002_0400), 0);
    }

    #[test]
    fn int1bh_fdd_multi_track_read_keeps_the_head_at_a_sector_without_an_id_address_mark() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xE0), None);

        assert_eq!(
            int1bh_read_three_sectors(&mut bus, READ_DATA_MULTI_TRACK),
            0xE0
        );
        assert_eq!(bus.read_byte(0x0002_0000), 1);
        assert_eq!(bus.read_byte(0x0002_0400), 0);
    }

    #[test]
    fn int1bh_fdd_read_takes_the_readable_copy_after_a_copy_without_an_id_address_mark() {
        let mut bus = test_bus();
        let floppy = test_floppy_from_tracks(
            vec![
                test_sector(0, 1, 0x00, 1),
                test_sector(0, 2, 0xE0, 0xEE),
                test_sector(0, 2, 0x00, 2),
                test_sector(0, 3, 0x00, 3),
            ],
            Vec::new(),
        );
        bus.insert_floppy(0, floppy, None);

        assert_eq!(int1bh_read_three_sectors(&mut bus, READ_DATA), 0x00);
        assert_eq!(bus.read_byte(0x0002_0400), 2);
        assert_eq!(bus.read_byte(0x0002_0800), 3);
    }

    #[test]
    fn int1bh_fdd_missing_sector_result_follows_the_readable_ids_of_the_track() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0x00), None);

        for function in [0x05, 0x06] {
            let mfm = 0x50 | function;
            let fm = 0x10 | function;
            for (name, command, cylinder, record, size_code, expected) in [
                ("other record", (mfm, 0x90), 0, 9, 3, 0xC0),
                ("other size code", (mfm, 0x90), 0, 1, 1, 0xC0),
                ("unformatted track", (mfm, 0x90), 1, 1, 3, 0xE0),
                ("FM command on an MFM track", (fm, 0x90), 0, 9, 3, 0xE0),
                ("640 KB access to a 2HD disk", (mfm, 0x10), 0, 9, 3, 0xE0),
            ] {
                let sector = (cylinder, 0, record, size_code);
                let result = int1bh_floppy_call(&mut bus, command, sector, 128 << size_code);
                assert_eq!(result, expected, "function {function:#04X}, {name}");
            }
        }
    }

    /// Row of a table test of the INT 1Bh floppy read and write.
    struct TransferCase {
        /// Description of the row.
        name: &'static str,
        /// Disk in drive 0.
        floppy: FloppyImage,
        /// AH without the function code, and AL.
        command: (u8, u8),
        /// Head and record of the first sector.
        first: (u8, u8),
        /// Number of bytes in BX.
        bytes: u16,
        /// Result in AH.
        result: u8,
        /// Number of sectors that the call transfers.
        transferred: usize,
    }

    /// Models whose floppy drives take 1 MB and 640 KB disks.
    const DUAL_MODE_MODELS: [MachineModel; 6] = [
        MachineModel::PC9801VM,
        MachineModel::PC9801VX,
        MachineModel::PC9801RS,
        MachineModel::PC9801RA,
        MachineModel::PC9821AS,
        MachineModel::PC9821AP,
    ];

    /// Unmasks the interrupts of both FDCs and selects the interface mode of a
    /// device type.
    fn activate_interface(bus: &mut Pc9801Bus<NoTrace>, device: u8) {
        bus.pic.state.chips[1].imr &= !(SLAVE_PIC_MASK_FDC_640K | SLAVE_PIC_MASK_FDC_1MB);
        bus.select_floppy_interface_mode(!matches!(device, 0x70 | 0xF0));
    }

    /// Runs the read and the write of a case on `machine_model`. The buffer of
    /// the write holds zeros. The sectors of the disk hold no zeros.
    fn check_transfer_case(machine_model: MachineModel, case: &TransferCase) {
        let (modifiers, device) = case.command;
        let (head, record) = case.first;
        let size_code = [0, 1]
            .iter()
            .find_map(|&track| case.floppy.sector_at_index(track, 0))
            .expect("the disk holds a sector")
            .size_code;
        for function in [0x05, 0x06] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48000);
            bus.initialize_post_boot_state();
            activate_interface(&mut bus, device);
            bus.insert_floppy(0, case.floppy.clone(), None);
            let result = int1bh_floppy_call(
                &mut bus,
                (modifiers | function, device),
                (0, head, record, size_code),
                case.bytes,
            );
            let transferred = if function == 0x05 {
                let floppy = bus.floppy.drive(0).expect("the disk is inserted");
                [0, 1]
                    .iter()
                    .flat_map(|&track| {
                        (0..floppy.sector_count(track))
                            .filter_map(move |slot| floppy.sector_at_index(track, slot))
                    })
                    .filter(|sector| sector.data[0] == 0)
                    .count()
            } else {
                (0..0x8000)
                    .step_by(128 << size_code)
                    .take_while(|&offset| bus.read_byte(0x0002_0000 + offset) != 0)
                    .count()
            };
            assert_eq!(
                (result, transferred),
                (case.result, case.transferred),
                "{machine_model:?}, function {function:#04X}, {}",
                case.name
            );
        }
    }

    #[test]
    fn int1bh_fdd_transfer_ends_at_the_last_sector_of_the_format_table() {
        let high = || test_floppy_from_tracks(test_track(0, 1..=8, 3), test_track(1, 1..=8, 3));
        let double = || {
            let tracks = (test_track(0, 1..=10, 2), test_track(1, 1..=9, 2));
            test_floppy_of_media(D88MediaType::Disk2DD, tracks.0, tracks.1)
        };
        let fm = || test_floppy_from_tracks(recorded_in_fm(test_track(0, 1..=8, 2)), Vec::new());
        let drive_320k = |records, size_code| {
            let track = test_track(0, 1..=records, size_code);
            test_floppy_of_media(D88MediaType::Disk2D, track, Vec::new())
        };
        for (machine_model, double_device, takes_320k) in [
            (MachineModel::PC9801F, 0x70, true),
            (MachineModel::PC9801VM, 0x70, false),
            (MachineModel::PC9801RA, 0x10, false),
        ] {
            for (name, floppy, command, first, bytes, result, transferred) in [
                ("up to the EOT", high(), (0x50, 0x90), (0, 7), 2048, 0x00, 2),
                ("past the EOT", high(), (0x50, 0x90), (0, 7), 3072, 0x30, 2),
                ("one byte past", high(), (0x50, 0x90), (0, 8), 1025, 0x30, 1),
                ("start past", high(), (0x50, 0x90), (0, 9), 1024, 0xC0, 0),
                ("MT to head 1", high(), (0xD0, 0x90), (0, 7), 3072, 0x00, 3),
                ("MT head 1", high(), (0xD0, 0x90), (1, 7), 3072, 0x30, 2),
                ("FM past the EOT", fm(), (0x10, 0x90), (0, 8), 1024, 0x30, 1),
                (
                    "640 KB past",
                    double(),
                    (0x50, double_device),
                    (0, 9),
                    1024,
                    0x30,
                    1,
                ),
                (
                    "640 KB R10",
                    double(),
                    (0x50, double_device),
                    (0, 10),
                    512,
                    0x00,
                    1,
                ),
                (
                    "320 KB, 256 bytes",
                    drive_320k(16, 1),
                    (0x10, 0x50),
                    (0, 15),
                    512,
                    0x00,
                    2,
                ),
                (
                    "320 KB, 512 bytes",
                    drive_320k(9, 2),
                    (0x10, 0x50),
                    (0, 8),
                    1024,
                    0x00,
                    2,
                ),
            ] {
                if command.1 == 0x50 && !takes_320k {
                    continue;
                }
                let case = TransferCase {
                    name,
                    floppy,
                    command,
                    first,
                    bytes,
                    result,
                    transferred,
                };
                check_transfer_case(machine_model, &case);
            }
        }
    }

    #[test]
    fn int1bh_fdd_sense_reports_the_drives_with_1440k_access() {
        for (machine_model, sense, work_area) in [
            (MachineModel::PC9801VM, 0x09, 0x00),
            (MachineModel::PC9801VX, 0x09, 0x00),
            (MachineModel::PC9801RS, 0x09, 0x00),
            (MachineModel::PC9801RA, 0x09, 0x00),
            (MachineModel::PC9821AS, 0x0D, 0x03),
            (MachineModel::PC9821AP, 0x0D, 0x03),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            let floppy = test_floppy_from_tracks(test_track(0, 1..=18, 2), Vec::new());
            bus.insert_floppy(0, floppy, None);
            for device in [0x30, 0x90] {
                for (command, expected) in [(0x04, 0x01), (0x84, 0x09), (0xC4, sense)] {
                    assert_eq!(
                        int1bh_floppy_call(&mut bus, (command, device), (0, 0, 0, 0), 0),
                        expected,
                        "{machine_model:?} {command:02X}h {device:02X}h"
                    );
                }
            }
            bus.eject_floppy(0);
            int1bh_floppy_call(&mut bus, (0x04, 0x90), (0, 0, 0, 0), 0);
            for device in [0x90, 0x10, 0x91] {
                let not_ready = 0x60 | sense & 0x0C;
                for (command, expected) in [(0x04, 0x60), (0x84, 0x68), (0xC4, not_ready)] {
                    assert_eq!(
                        int1bh_floppy_call(&mut bus, (command, device), (0, 0, 0, 0), 0),
                        expected,
                        "{machine_model:?} {command:02X}h {device:02X}h without a disk"
                    );
                }
            }
            for command in [0x04, 0x84, 0xC4] {
                assert_eq!(
                    int1bh_floppy_call(&mut bus, (command, 0x92), (0, 0, 0, 0), 0),
                    0x60,
                    "{machine_model:?} {command:02X}h without a drive"
                );
            }
            assert_eq!(
                bus.memory.state.ram[0x05AE], work_area,
                "{machine_model:?} work area"
            );
        }
    }

    /// Formats track 0 of a blank disk with the INT 1Bh call AH, AL. The buffer
    /// holds the IDs of `prepared` sectors and 77h behind them. Returns the
    /// result, the C/H/R/N of each recorded sector and whether all are in MFM.
    fn format_first_track(
        bus: &mut Pc9801Bus<NoTrace>,
        media_type: D88MediaType,
        (ah, al): (u8, u8),
        (prepared, size_code): (u8, u8),
        bytes: u16,
    ) -> (u8, Vec<[u8; 4]>, bool) {
        bus.insert_floppy(
            0,
            test_floppy_of_media(media_type, Vec::new(), Vec::new()),
            None,
        );
        for offset in 0..256 {
            bus.write_byte(0x0002_0000 + offset, 0x77);
        }
        for index in 0..prepared {
            for (offset, byte) in [0, 0, index + 1, size_code].into_iter().enumerate() {
                let address = 0x0002_0000 + u32::from(index) * 4 + offset as u32;
                bus.write_byte(address, byte);
            }
        }
        let result = int1bh_floppy_call(bus, (ah, al), (0, 0, 0xE5, size_code), bytes);
        let floppy = bus.floppy.drive(0).expect("the disk is inserted");
        let sectors: Vec<_> = (0..floppy.sector_count(0))
            .map(|index| floppy.sector_at_index(0, index).expect("the sector exists"))
            .collect();
        let identifiers = sectors
            .iter()
            .map(|sector| {
                [
                    sector.cylinder,
                    sector.head,
                    sector.record,
                    sector.size_code,
                ]
            })
            .collect();
        let mfm = sectors
            .iter()
            .all(|sector| sector.mfm_flag != D88_SINGLE_DENSITY_FLAG);
        (result, identifiers, mfm)
    }

    #[test]
    fn int1bh_fdd_format_takes_the_sector_count_from_the_format_table() {
        let models = [MachineModel::PC9801F, MachineModel::PC9821AP];
        for (media_type, command, device, size_code, sectors) in [
            (D88MediaType::Disk2HD, 0x5D, 0x90, 1, 26),
            (D88MediaType::Disk2HD, 0x5D, 0x90, 2, 15),
            (D88MediaType::Disk2HD, 0x5D, 0x90, 3, 8),
            (D88MediaType::Disk2HD, 0x1D, 0x90, 0, 26),
            (D88MediaType::Disk2HD, 0x1D, 0x90, 1, 15),
            (D88MediaType::Disk2HD, 0x1D, 0x90, 2, 8),
            (D88MediaType::Disk2HD, 0x5D, 0xF0, 1, 26),
            (D88MediaType::Disk2HD, 0x5D, 0xF0, 3, 8),
            (D88MediaType::Disk2HD, 0x5D, 0x30, 2, 18),
            (D88MediaType::Disk2DD, 0x5D, 0x10, 1, 16),
            (D88MediaType::Disk2DD, 0x5D, 0x10, 2, 9),
            (D88MediaType::Disk2DD, 0x5D, 0x70, 1, 16),
            (D88MediaType::Disk2DD, 0x5D, 0x70, 2, 9),
            (D88MediaType::Disk2DD, 0x1D, 0x70, 0, 16),
            (D88MediaType::Disk2D, 0x1D, 0x50, 1, 16),
            (D88MediaType::Disk2D, 0x1D, 0x50, 2, 9),
        ] {
            for machine_model in models {
                let supported = if machine_model == MachineModel::PC9801F {
                    matches!(device, 0x50 | 0x70 | 0x90)
                } else {
                    device != 0x50
                };
                if !supported {
                    continue;
                }
                let expected: Vec<_> = (1..=sectors).map(|r| [0, 0, r, size_code]).collect();
                let mfm = command & 0x40 != 0 || device == 0x50;
                for bytes in [
                    u16::from(sectors) * 4,
                    u16::from(sectors) << (7 + size_code),
                ] {
                    let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
                    bus.initialize_post_boot_state();
                    activate_interface(&mut bus, device);
                    assert_eq!(
                        format_first_track(
                            &mut bus,
                            media_type,
                            (command, device),
                            (sectors, size_code),
                            bytes
                        ),
                        (0x00, expected.clone(), mfm),
                        "{machine_model:?} {command:02X}h {device:02X}h, N={size_code}, BX={bytes}"
                    );
                }
            }
        }
    }

    /// Path of a format to the disk.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FormatPath {
        /// INT 1Bh function 0Dh.
        Bios,
        /// FORMAT TRACK on the ports of the 640 KB FDC.
        FormatTrackCommand,
    }

    /// Formats the track under the head with FORMAT TRACK on the 640 KB
    /// interface after an INT 1Bh seek. The IDs lie at 20000h.
    fn format_with_fdc_command(
        bus: &mut Pc9801Bus<NoTrace>,
        device: u8,
        (cylinder, head): (u8, u8),
        (sectors, size_code): (u8, u8),
    ) {
        int1bh_floppy_call(bus, (0x10, device), (cylinder, head, 0, 0), 0);
        let count = u16::from(sectors) * 4 - 1;
        for (port, value) in [
            (0x19, 0x00),
            (0x0D, 0x00),
            (0x0D, 0x00),
            (0x19, 0x00),
            (0x0F, count as u8),
            (0x0F, (count >> 8) as u8),
            (0x25, 0x02),
            (0x17, 0x4B),
            (0x15, 0x03),
        ] {
            bus.io_write_byte(port, value);
        }
        for byte in [0x4D, head << 2, size_code, sectors, 0x50, 0xE5] {
            bus.io_write_byte(0xCA, byte);
        }
        let mut cycle = bus.current_cycle();
        while bus.io_read_byte(0xC8) & 0xC0 != 0xC0 {
            cycle += 1000;
            bus.set_current_cycle(cycle);
        }
        let result: Vec<u8> = (0..7).map(|_| bus.io_read_byte(0xCA)).collect();
        assert_eq!(result[0] & 0xC0, 0x00, "C{cylinder} H{head}: {result:02X?}");
    }

    /// Formats and writes both sides of `cylinders` and then reads them back
    /// with INT 1Bh.
    fn check_format_write_and_read(
        bus: &mut Pc9801Bus<NoTrace>,
        name: &str,
        format_path: FormatPath,
        device: u8,
        (sectors, size_code): (u8, u8),
        cylinders: impl Iterator<Item = u8> + Clone,
    ) {
        let track_bytes = u16::from(sectors) << (7 + size_code);
        let pattern = |cylinder: u8, head: u8, offset: u32| {
            (offset as u8) ^ (offset >> 8) as u8 ^ (cylinder << 1 | head).wrapping_mul(37)
        };
        let tracks = cylinders.flat_map(|cylinder| [(cylinder, 0), (cylinder, 1)]);
        for (cylinder, head) in tracks.clone() {
            for index in 0..sectors {
                let address = 0x0002_0000 + u32::from(index) * 4;
                let identifier = [cylinder, head, index + 1, size_code];
                write_bus_dword(bus, address, u32::from_le_bytes(identifier));
            }
            match format_path {
                FormatPath::Bios => {
                    let first = (cylinder, head, 0xE5, size_code);
                    let bytes = u16::from(sectors) * 4;
                    let result = int1bh_floppy_call(bus, (0x5D, device), first, bytes);
                    assert_eq!(result, 0x00, "{name}: format C{cylinder} H{head}");
                }
                FormatPath::FormatTrackCommand => {
                    let track = (cylinder, head);
                    format_with_fdc_command(bus, device, track, (sectors, size_code));
                }
            }
            for offset in 0..u32::from(track_bytes) {
                bus.write_byte(0x0002_0000 + offset, pattern(cylinder, head, offset));
            }
            let first = (cylinder, head, 1, size_code);
            let result = int1bh_floppy_call(bus, (0x55, device), first, track_bytes);
            assert_eq!(result, 0x00, "{name}: write C{cylinder} H{head}");
        }
        for (cylinder, head) in tracks {
            for offset in 0..u32::from(track_bytes) {
                bus.write_byte(0x0002_0000 + offset, 0x00);
            }
            let first = (cylinder, head, 1, size_code);
            let result = int1bh_floppy_call(bus, (0x56, device), first, track_bytes);
            assert_eq!(result, 0x00, "{name}: read C{cylinder} H{head}");
            assert!(
                (0..u32::from(track_bytes)).all(|offset| {
                    bus.read_byte(0x0002_0000 + offset) == pattern(cylinder, head, offset)
                }),
                "{name}: data C{cylinder} H{head}"
            );
            let mut cpu = TestCpu::default();
            cpu.set_ax(0x5A00 | u16::from(device));
            cpu.set_cx(u16::from(cylinder));
            cpu.set_dx(u16::from(head) << 8);
            run_int1bh(bus, &mut cpu);
            assert_eq!(
                (cpu.ah(), cpu.cl(), cpu.dh(), cpu.ch()),
                (0x00, cylinder, head, size_code),
                "{name}: read ID C{cylinder} H{head}"
            );
            assert!((1..=sectors).contains(&cpu.dl()), "{name}");
        }
    }

    /// Creates a bus with a blank disk in drive 0 and the interface of a
    /// device type.
    fn bus_with_blank_disk(
        machine_model: MachineModel,
        media_type: D88MediaType,
        device: u8,
    ) -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
        bus.initialize_post_boot_state();
        activate_interface(&mut bus, device);
        let floppy = test_floppy_of_media(media_type, Vec::new(), Vec::new());
        bus.insert_floppy(0, floppy, None);
        bus
    }

    /// Formats, writes and reads both sides of `cylinders` on a blank disk with
    /// INT 1Bh. `mode_40` selects the mode for 40 cylinders.
    fn check_disk_from_format_to_read(
        machine_model: MachineModel,
        (media_type, device): (D88MediaType, u8),
        format: (u8, u8),
        mode_40: bool,
        cylinders: impl Iterator<Item = u8> + Clone,
    ) {
        let name = format!("{machine_model:?} {media_type:?} {device:02X}h, 40: {mode_40}");
        let mut bus = bus_with_blank_disk(machine_model, media_type, device);
        if mode_40 {
            let result = int1bh_floppy_call(&mut bus, (0x8E, device & 0xF0), (0, 0, 0, 0), 0);
            assert_eq!(result, 0x00, "{name}");
        }
        check_format_write_and_read(&mut bus, &name, FormatPath::Bios, device, format, cylinders);
    }

    /// Formats 80 cylinders of a disk with 40 cylinders. The disk grows to 80
    /// cylinders and keeps every track.
    fn check_format_of_80_cylinders(media_type: D88MediaType) {
        const DEVICE: u8 = 0x70;
        const FORMAT: (u8, u8) = (9, 2);
        for (machine_model, format_path) in [
            (MachineModel::PC9801F, FormatPath::Bios),
            (MachineModel::PC9801VM, FormatPath::FormatTrackCommand),
            (MachineModel::PC9801RA, FormatPath::Bios),
            (MachineModel::PC9801RA, FormatPath::FormatTrackCommand),
            (MachineModel::PC9821AP, FormatPath::Bios),
        ] {
            let name = format!("{machine_model:?} {format_path:?} {media_type:?}");
            let mut bus = bus_with_blank_disk(machine_model, media_type, DEVICE);
            check_format_write_and_read(&mut bus, &name, format_path, DEVICE, FORMAT, 0..80);
            let converted = bus.floppy.drive(0).unwrap().media_type;
            assert!(
                matches!(converted, D88MediaType::Disk1DD | D88MediaType::Disk2DD),
                "{name}"
            );

            if machine_model != MachineModel::PC9801F {
                let name = format!("{name}, then 40 cylinders");
                int1bh_floppy_call(&mut bus, (0x8E, DEVICE), (0, 0, 0, 0), 0);
                let cylinders = 0..40;
                check_format_write_and_read(
                    &mut bus,
                    &name,
                    format_path,
                    DEVICE,
                    FORMAT,
                    cylinders,
                );
            }
        }
    }

    #[test]
    fn fdd_format_of_80_cylinders_keeps_every_track_of_a_1d_disk() {
        check_format_of_80_cylinders(D88MediaType::Disk1D);
    }

    #[test]
    fn fdd_format_of_80_cylinders_keeps_every_track_of_a_2d_disk() {
        check_format_of_80_cylinders(D88MediaType::Disk2D);
    }

    #[test]
    fn fdd_transfers_on_odd_cylinders_keep_a_40_cylinder_disk() {
        const DEVICE: u8 = 0x70;
        for machine_model in [MachineModel::PC9801F, MachineModel::PC9801RA] {
            let mut bus = bus_with_blank_disk(machine_model, D88MediaType::Disk2D, DEVICE);
            let even = [0, 2, 20].into_iter();
            let path = FormatPath::Bios;
            check_format_write_and_read(&mut bus, "even", path, DEVICE, (9, 2), even);
            let before = bus.floppy.drive(0).unwrap().to_bytes();
            for (cylinder, record) in [(0, 1), (1, 1), (3, 1), (21, 1), (21, 10)] {
                for command in [0x56, 0x5A, 0x51] {
                    let sector = (cylinder, 0, record, 2);
                    int1bh_floppy_call(&mut bus, (command, DEVICE), sector, 512);
                }
            }
            int1bh_floppy_call(&mut bus, (0x55, DEVICE), (21, 0, 1, 2), 512);
            let after = bus.floppy.drive(0).unwrap();
            assert_eq!(after.media_type, D88MediaType::Disk2D);
            assert_eq!(after.to_bytes(), before, "{machine_model:?}");
        }
    }

    #[test]
    fn int1bh_fdd_reads_find_the_tracks_of_the_formats_and_writes() {
        use D88MediaType::{Disk2D, Disk2DD, Disk2HD};
        const HIGH: (u8, u8) = (8, 3);
        const DOUBLE: (u8, u8) = (9, 2);
        const HIGH_1440K: (u8, u8) = (18, 2);
        const CYLINDERS_OF_40: [u8; 5] = [0, 1, 2, 20, 39];
        const CYLINDERS_OF_80: [u8; 6] = [0, 1, 2, 20, 41, 76];

        let model = MachineModel::PC9801F;
        for (disk, format, cylinders) in [
            ((Disk2HD, 0x90), HIGH, &CYLINDERS_OF_80[..]),
            ((Disk2DD, 0x70), DOUBLE, &CYLINDERS_OF_80[..]),
            ((Disk2D, 0x70), DOUBLE, &CYLINDERS_OF_80[..]),
            ((Disk2D, 0x50), DOUBLE, &CYLINDERS_OF_40[..]),
        ] {
            check_disk_from_format_to_read(model, disk, format, false, cylinders.iter().copied());
        }
        for model in DUAL_MODE_MODELS {
            let mut cases = Vec::new();
            for device in [0x90, 0xF0] {
                cases.push(((Disk2HD, device), HIGH, false, &CYLINDERS_OF_80[..]));
                cases.push(((Disk2HD, device), HIGH, true, &CYLINDERS_OF_80[..]));
            }
            for device in [0x10, 0x70] {
                cases.push(((Disk2DD, device), DOUBLE, false, &CYLINDERS_OF_80[..]));
                cases.push(((Disk2DD, device), DOUBLE, true, &CYLINDERS_OF_40[..]));
                cases.push(((Disk2D, device), DOUBLE, false, &CYLINDERS_OF_80[..]));
                cases.push(((Disk2D, device), DOUBLE, true, &CYLINDERS_OF_40[..]));
            }
            if model.has_1440k_floppy_drives() {
                for device in [0x30, 0xB0] {
                    cases.push(((Disk2HD, device), HIGH_1440K, false, &CYLINDERS_OF_80[..]));
                }
            }
            for (disk, format, mode_40, cylinders) in cases {
                let cylinders = cylinders.iter().copied();
                check_disk_from_format_to_read(model, disk, format, mode_40, cylinders);
            }
        }
        // A format of the whole disk keeps the tracks of the first cylinders.
        for disk in [(Disk2D, 0x70), (Disk2DD, 0x70)] {
            check_disk_from_format_to_read(MachineModel::PC9801RA, disk, DOUBLE, true, 0..40);
        }
    }

    /// The first 40 of the 80 cylinders of the disk hold sectors. The
    /// 40-cylinder mode steps to every second cylinder of the drive. Of the
    /// requested sectors, only the one of cylinder 0 is then under the head.
    #[test]
    fn int1bh_fdd_finds_the_sectors_of_a_half_used_2dd_disk_by_the_mode_of_the_drive() {
        const NO_DATA: u8 = 0xC0;
        const MISSING_ADDRESS_MARK: u8 = 0xE0;
        let tracks = (0..80u8)
            .map(|track| {
                let mut sector = test_sector(track & 1, 1, 0x00, 0xEE);
                sector.cylinder = track / 2;
                Some(vec![sector])
            })
            .collect();
        let disk = D88Disk::from_tracks(String::new(), false, D88MediaType::Disk2DD, tracks);
        let image = FloppyImage::from_d88(disk);
        for mode_40 in [false, true] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RA, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            activate_interface(&mut bus, 0x70);
            bus.insert_floppy(0, image.clone(), None);
            if mode_40 {
                int1bh_floppy_call(&mut bus, (0x8E, 0x70), (0, 0, 0, 0), 0);
            }
            for cylinder in 0..40 {
                let expected = match cylinder {
                    0 => 0x00,
                    _ if !mode_40 => 0x00,
                    1..20 => NO_DATA,
                    _ => MISSING_ADDRESS_MARK,
                };
                let name = format!("C{cylinder}, 40-cylinder mode: {mode_40}");
                let sector = (cylinder, 1, 1, 3);
                bus.write_byte(0x0002_0000, cylinder);
                let written = int1bh_floppy_call(&mut bus, (0x75, 0x70), sector, 1024);
                assert_eq!(written, expected, "write of {name}");
                bus.write_byte(0x0002_0000, 0xFF);
                let read = int1bh_floppy_call(&mut bus, (0x76, 0x70), sector, 1024);
                assert_eq!(read, expected, "read of {name}");
                let byte = if expected == 0x00 { cylinder } else { 0xFF };
                assert_eq!(bus.read_byte(0x0002_0000), byte, "{name}");
            }
        }
    }

    #[test]
    fn int1bh_fdd_format_takes_the_sector_count_from_the_table_of_the_pointer() {
        for (machine_model, device, media_type, pointer, sectors) in [
            (
                MachineModel::PC9821AP,
                0x10,
                D88MediaType::Disk2DD,
                0x05CC,
                8,
            ),
            (
                MachineModel::PC9821AP,
                0x90,
                D88MediaType::Disk2HD,
                0x05F8,
                8,
            ),
            (
                MachineModel::PC9801F,
                0x70,
                D88MediaType::Disk2DD,
                0x05CC,
                8,
            ),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            write_bus_dword(&mut bus, pointer, 0x3000_0000);
            write_bus_word(&mut bus, 0x0003_0000, 0x0010);
            bus.write_byte(0x0003_0010 + 2 * 8 + 2, 8);
            let (result, identifiers, _) =
                format_first_track(&mut bus, media_type, (0x5D, device), (9, 2), 36);
            assert_eq!(
                (result, identifiers.len()),
                (0x00, sectors),
                "{machine_model:?} {device:02X}h"
            );
        }
    }

    #[test]
    fn int1bh_fdd_format_records_zeros_for_the_id_bytes_after_the_terminal_count() {
        const FILL: [u8; 4] = [0x77; 4];
        for (bytes, last) in [
            (30, vec![[0, 0, 0, 0], [0, 0, 0, 0]]),
            (32, vec![[0, 0, 8, 2], [0, 0, 0, 0]]),
            (36, vec![[0, 0, 8, 2], FILL]),
            (0, vec![[0, 0, 8, 2], FILL]),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            let (status, identifiers, _) =
                format_first_track(&mut bus, D88MediaType::Disk2DD, (0x5D, 0x10), (8, 2), bytes);
            assert_eq!(status, 0x00, "BX={bytes}");
            assert_eq!(identifiers.len(), 9, "BX={bytes}");
            assert_eq!(identifiers[7..], last, "BX={bytes}");
        }
    }

    #[test]
    fn int1bh_fdd_sense_of_the_pc9801f_reports_no_dual_mode_drive() {
        for command in [0x04, 0x84, 0xC4] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            let floppy = test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new());
            bus.insert_floppy(0, floppy, None);
            int1bh_floppy_call(&mut bus, (0x04, 0x90), (0, 0, 0, 0), 0);
            let present = int1bh_floppy_call(&mut bus, (command, 0x90), (0, 0, 0, 0), 0);
            bus.eject_floppy(0);
            int1bh_floppy_call(&mut bus, (0x04, 0x90), (0, 0, 0, 0), 0);
            let empty = int1bh_floppy_call(&mut bus, (command, 0x90), (0, 0, 0, 0), 0);
            assert_eq!((present, empty), (0x01, 0x60), "{command:02X}h");
        }
    }

    /// Runs a floppy command with every sector size code. Checks the result of a
    /// size code that fits no sector.
    fn check_every_size_code(command: u8, invalid_size_code_result: u8) {
        for machine_model in [MachineModel::PC9801F, MachineModel::PC9821AP] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.initialize_post_boot_state();
            let floppy = test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new());
            bus.insert_floppy(0, floppy, None);
            for size_code in 0..=0xFF {
                let sector = (0, 0, 1, size_code);
                let result = int1bh_floppy_call(&mut bus, (command, 0x90), sector, 1024);
                if size_code == 57 {
                    assert_eq!(
                        result, invalid_size_code_result,
                        "{machine_model:?} {command:02X}h"
                    );
                }
            }
        }
    }

    #[test]
    fn int1bh_fdd_verify_accepts_every_size_code() {
        check_every_size_code(0x51, 0xC0);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_accepts_every_size_code() {
        check_every_size_code(0x52, 0x00);
    }

    #[test]
    fn int1bh_fdd_write_accepts_every_size_code() {
        check_every_size_code(0x55, 0xC0);
    }

    #[test]
    fn int1bh_fdd_read_accepts_every_size_code() {
        check_every_size_code(0x56, 0xC0);
    }

    #[test]
    fn int1bh_fdd_format_accepts_every_size_code() {
        check_every_size_code(0x5D, 0x00);
    }

    #[test]
    fn int1bh_fdd_calls_reject_a_buffer_across_a_64_kb_boundary() {
        const FORMAT: u8 = 0x5D;
        for command in [0x51, 0x52, 0x55, 0x56, FORMAT] {
            let length = if command == FORMAT { 36 } else { 512 };
            // A BX of zero transfers 64 KB. The other calls end at the last
            // sector of the track.
            let result_64k = if command == FORMAT { 0x00 } else { 0x30 };
            for (segment, offset, bytes, result) in [
                (0x2100, 0xFFF0, length, 0x00),
                (0x1FFF, 0x0000, length, 0x20),
                (0x1000, 0u16.wrapping_sub(length), length, 0x00),
                (0x1000, 1u16.wrapping_sub(length), length, 0x20),
                (0x1F00, 0x1000 - length, length, 0x00),
                (0x1F00, 0x1001 - length, length, 0x20),
                (0x2000, 0x0000, 0, result_64k),
                (0x2001, 0x0000, 0, 0x20),
                (0x1FFF, 0x0010, 0, result_64k),
            ] {
                let mut bus =
                    Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::Low, 48_000);
                bus.initialize_post_boot_state();
                let track = test_track(0, 1..=9, 2);
                let floppy = test_floppy_of_media(D88MediaType::Disk2DD, track, Vec::new());
                bus.insert_floppy(0, floppy, None);
                let mut cpu = TestCpu::default();
                cpu.set_ax(u16::from(command) << 8 | 0x10);
                cpu.set_bx(bytes);
                cpu.set_cx(0x0200);
                cpu.set_dx(0x0001);
                cpu.set_bp(offset);
                cpu.set_es(segment);
                cpu.set_segment_base_for_test(SegmentRegister::ES, u32::from(segment) << 4);
                run_int1bh(&mut bus, &mut cpu);
                assert_eq!(
                    cpu.ah(),
                    result,
                    "{command:02X}h {segment:04X}:{offset:04X}, BX={bytes}"
                );
            }
        }
    }

    #[test]
    fn int1bh_fdd_transfer_of_a_1440k_disk_ends_at_sector_18() {
        for machine_model in [MachineModel::PC9801RA, MachineModel::PC9821AS] {
            for device in [0x30, 0xB0] {
                for (name, modifiers, record, sectors, result, transferred) in [
                    ("R9 to R10", 0x50, 9, 2, 0x00, 2),
                    ("R15 to R16", 0x50, 15, 2, 0x00, 2),
                    ("R17 to R18", 0x50, 17, 2, 0x00, 2),
                    ("R18 and one sector", 0x50, 18, 2, 0x30, 1),
                    ("MT R9 to R11", 0xD0, 9, 3, 0x00, 3),
                    ("MT R15 to R17", 0xD0, 15, 3, 0x00, 3),
                    ("MT R18 to head 1 R1", 0xD0, 18, 2, 0x00, 2),
                ] {
                    // Head 1 holds only R1. A head change before the last two
                    // sectors of a transfer ends it with an error.
                    let floppy =
                        test_floppy_from_tracks(test_track(0, 1..=18, 2), test_track(1, 1..=1, 2));
                    let case = TransferCase {
                        name,
                        floppy,
                        command: (modifiers, device),
                        first: (0, record),
                        bytes: sectors * 512,
                        result,
                        transferred,
                    };
                    check_transfer_case(machine_model, &case);
                }
            }
        }
    }

    #[test]
    fn int1bh_transfers_each_layout_of_a_three_mode_drive_with_its_device_type() {
        for machine_model in [MachineModel::PC9821AS, MachineModel::PC9821AP] {
            for (name, media_type, sectors, size_code, devices) in [
                ("2DD 8x512", D88MediaType::Disk2DD, 8, 2, &[0x10][..]),
                ("2DD 9x512", D88MediaType::Disk2DD, 9, 2, &[0x10][..]),
                ("2DD 16x256", D88MediaType::Disk2DD, 16, 1, &[0x10][..]),
                ("2HD 8x1024", D88MediaType::Disk2HD, 8, 3, &[0x90]),
                ("2HD 15x512", D88MediaType::Disk2HD, 15, 2, &[0x90]),
                ("2HD 26x256", D88MediaType::Disk2HD, 26, 1, &[0x90]),
                ("2HD 18x512", D88MediaType::Disk2HD, 18, 2, &[0x30, 0xB0]),
            ] {
                for device in [0x10, 0x30, 0x90, 0xB0] {
                    let readable = devices.contains(&device);
                    let case = TransferCase {
                        name,
                        floppy: test_floppy_of_media(
                            media_type,
                            test_track(0, 1..=sectors, size_code),
                            test_track(1, 1..=sectors, size_code),
                        ),
                        command: (0x50, device),
                        first: (0, sectors),
                        bytes: 128 << size_code,
                        result: if readable { 0x00 } else { 0xE0 },
                        transferred: usize::from(readable),
                    };
                    check_transfer_case(machine_model, &case);
                }
            }
        }
    }

    #[test]
    fn int1bh_fdd_transfer_needs_the_density_and_mode_of_the_track() {
        let high = || test_floppy_from_tracks(test_track(0, 1..=8, 3), test_track(1, 1..=8, 3));
        let fm = || test_floppy_from_tracks(recorded_in_fm(test_track(0, 1..=8, 2)), Vec::new());
        let double =
            || test_floppy_of_media(D88MediaType::Disk2DD, test_track(0, 1..=9, 2), Vec::new());
        for (name, floppy, command, result, transferred) in [
            ("1 MB call, 2HD", high(), (0x50, 0x90), 0x00, 1),
            ("640 KB call, 2HD", high(), (0x50, 0x10), 0xE0, 0),
            ("640 KB call, 2DD", double(), (0x50, 0x10), 0x00, 1),
            ("1 MB call, 2DD", double(), (0x50, 0x90), 0xE0, 0),
            ("F0h call, 2HD", high(), (0x50, 0xF0), 0x00, 1),
            ("F0h call, 2DD", double(), (0x50, 0xF0), 0xE0, 0),
            ("FM call, MFM track", high(), (0x10, 0x90), 0xE0, 0),
            ("MT FM call, MFM track", high(), (0x90, 0x90), 0xE0, 0),
            ("MFM call, FM track", fm(), (0x50, 0x90), 0xE0, 0),
            ("FM call, FM track", fm(), (0x10, 0x90), 0x00, 1),
        ] {
            let case = TransferCase {
                name,
                floppy,
                command,
                first: (0, 1),
                bytes: 128,
                result,
                transferred,
            };
            check_transfer_case(MachineModel::PC9801RA, &case);
        }
    }

    #[test]
    fn int1bh_fdd_read_id_needs_the_density_and_mode_of_the_track() {
        let cases = [
            (D88MediaType::Disk2HD, false, (0x4A, 0x90), 0x00),
            (D88MediaType::Disk2HD, false, (0x4A, 0x10), 0xE0),
            (D88MediaType::Disk2HD, false, (0x4A, 0xF0), 0x00),
            (D88MediaType::Disk2HD, false, (0x0A, 0x90), 0xE0),
            (D88MediaType::Disk2HD, true, (0x0A, 0x90), 0x00),
            (D88MediaType::Disk2HD, true, (0x4A, 0x90), 0xE0),
            (D88MediaType::Disk2DD, false, (0x4A, 0x10), 0x00),
            (D88MediaType::Disk2DD, false, (0x4A, 0xF0), 0xE0),
            (D88MediaType::Disk2DD, false, (0x4A, 0x90), 0xE0),
        ];
        for (media_type, single_density, command, result) in cases {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
            let track = test_track(0, 1..=3, 1);
            let track = if single_density {
                recorded_in_fm(track)
            } else {
                track
            };
            activate_interface(&mut bus, command.1);
            bus.insert_floppy(0, test_floppy_of_media(media_type, track, Vec::new()), None);

            assert_eq!(
                int1bh_floppy_call(&mut bus, command, (0, 0, 0, 0), 0),
                result,
                "{media_type:?}, FM {single_density}, call {command:02X?}"
            );
        }
    }

    /// Runs the INT 1Bh read ID `ax` on cylinder 0, head 0 and returns AH and
    /// the record number in DL.
    fn int1bh_read_id_record(bus: &mut Pc9801Bus<NoTrace>, ax: u16) -> (u8, u8) {
        let mut cpu = TestCpu::default();
        cpu.set_ax(ax);
        run_int1bh(bus, &mut cpu);
        (cpu.ah(), cpu.dl())
    }

    #[test]
    fn int1bh_fdd_read_id_skips_a_sector_without_id_mark() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
        let track = without_id_mark(test_track(0, 1..=3, 1), 2);
        bus.insert_floppy(0, test_floppy_from_tracks(track, Vec::new()), None);

        let results = [(); 3].map(|()| int1bh_read_id_record(&mut bus, 0x4A90));
        assert_eq!(results, [(0x00, 1), (0x00, 3), (0x00, 1)]);
    }

    #[test]
    fn int1bh_fdd_read_id_retries_after_an_id_crc_error() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
        bus.insert_floppy(0, test_defect_floppy(D88_STATUS_ID_CRC_ERROR), None);

        let results = [(); 3].map(|()| int1bh_read_id_record(&mut bus, 0x4A90));
        assert_eq!(results, [(0x00, 1), (0x00, 3), (0x00, 1)]);
        assert_eq!(int1bh_read_id_record(&mut bus, 0x6A90), (0xA0, 2));
        assert_eq!(int1bh_read_id_record(&mut bus, 0x6A90), (0x00, 3));
    }

    #[test]
    fn int1bh_fdd_read_id_reports_the_crc_error_after_eight_attempts() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
        let mut track = test_track(0, 1..=3, 1);
        for sector in &mut track {
            sector.status = D88_STATUS_ID_CRC_ERROR;
        }
        bus.insert_floppy(0, test_floppy_from_tracks(track, Vec::new()), None);

        let results = [(); 5].map(|()| int1bh_read_id_record(&mut bus, 0x4A90));
        assert_eq!(
            results,
            [(0xA0, 2), (0xA0, 1), (0xA0, 3), (0xA0, 2), (0xA0, 1)]
        );
    }

    #[test]
    fn int1bh_fdd_read_id_keeps_the_seek_of_a_failed_call() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VX, CpuMode::High, 48000);
        let image = FloppyImage::from_hdm_bytes(&vec![0u8; 77 * 2 * 8 * 1024]).unwrap();
        bus.insert_floppy(0, image, None);

        let mut cpu = TestCpu::default();
        cpu.set_ax(0x1A90);
        cpu.set_cx(0x0002);
        run_int1bh(&mut bus, &mut cpu);
        assert_eq!(cpu.ah(), 0xE0);

        let mut cpu = TestCpu::default();
        cpu.set_ax(0x4A90);
        run_int1bh(&mut bus, &mut cpu);
        assert_eq!(cpu.ah(), 0x00);
        assert_eq!(cpu.cl(), 2);
    }

    #[test]
    fn int1bh_fdd_transfer_takes_the_sectors_in_the_mode_of_the_call() {
        // An FM sector R9 in front of the MFM sectors R1 to R8.
        let mixed = || {
            let mut track = recorded_in_fm(test_track(0, 9..=9, 3));
            track.extend(test_track(0, 1..=8, 3));
            test_floppy_from_tracks(track, Vec::new())
        };
        let short = || test_floppy_from_tracks(test_track(0, 1..=26, 0), Vec::new());
        let short_fm =
            || test_floppy_from_tracks(recorded_in_fm(test_track(0, 1..=26, 0)), Vec::new());
        for (name, floppy, modifiers, record, result, transferred) in [
            ("MFM call, MFM sector", mixed(), 0x50, 1, 0x00, 1),
            ("MFM call, FM sector", mixed(), 0x50, 9, 0xC0, 0),
            ("FM call, FM sector", mixed(), 0x10, 9, 0x00, 1),
            ("FM call, MFM sector", mixed(), 0x10, 1, 0xC0, 0),
            ("FM call, N0 marked MFM", short(), 0x10, 1, 0x00, 1),
            ("MFM call, N0 marked MFM", short(), 0x50, 1, 0x00, 1),
            ("FM call, N0 marked FM", short_fm(), 0x10, 1, 0x00, 1),
            ("MFM call, N0 marked FM", short_fm(), 0x50, 1, 0xE0, 0),
        ] {
            let case = TransferCase {
                name,
                floppy,
                command: (modifiers, 0x90),
                first: (0, record),
                bytes: 128,
                result,
                transferred,
            };
            check_transfer_case(MachineModel::PC9801RA, &case);
        }
    }

    #[test]
    fn int1bh_fdd_read_takes_the_copy_in_the_mode_of_the_call() {
        let mut fm = recorded_in_fm(test_track(0, 1..=1, 3));
        fm[0].data.fill(0xEE);
        fm.extend(test_track(0, 1..=1, 3));
        let floppy = test_floppy_from_tracks(fm, Vec::new());
        // 06h reads the sector, 02h reads the first sector of the track.
        for (ah, expected) in [(0x56, 1), (0x16, 0xEE), (0x52, 1), (0x12, 0xEE)] {
            let mut bus = test_bus();
            bus.insert_floppy(0, floppy.clone(), None);
            let result = int1bh_floppy_call(&mut bus, (ah, 0x90), (0, 0, 1, 3), 1024);
            assert_eq!(
                (result, bus.read_byte(0x0002_0000)),
                (0x00, expected),
                "AH={ah:#04X}"
            );
        }
    }

    #[test]
    fn int1bh_fdd_transfer_takes_the_eot_from_the_table_of_the_pointer() {
        // 3000:0000 locates the table of unit 0 at 3000:0010. Its EOT for
        // 1024 bytes differs from the BIOS table.
        let high = || test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new());
        let double =
            || test_floppy_of_media(D88MediaType::Disk2DD, test_track(0, 1..=5, 3), Vec::new());
        for (machine_model, floppy, device, pointer, record, result) in [
            (MachineModel::PC9801RA, high(), 0x90, 0x05F8, 4, 0x00),
            (MachineModel::PC9801RA, high(), 0x90, 0x05F8, 5, 0x30),
            (MachineModel::PC9801F, high(), 0x90, 0x05F8, 4, 0x00),
            (MachineModel::PC9801F, high(), 0x90, 0x05F8, 5, 0x30),
            (MachineModel::PC9801F, double(), 0x50, 0x05CC, 2, 0x00),
            (MachineModel::PC9801F, double(), 0x50, 0x05CC, 3, 0x30),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48000);
            bus.initialize_post_boot_state();
            bus.insert_floppy(0, floppy, None);
            write_bus_dword(&mut bus, pointer, 0x3000_0000);
            write_bus_word(&mut bus, 0x0003_0000, 0x0010);
            let end_of_track = if device == 0x50 { 3 } else { 5 };
            bus.write_byte(0x0003_0010 + 3 * 8, end_of_track);

            let sector = (0, 0, record, 3);
            assert_eq!(
                int1bh_floppy_call(&mut bus, (0x56, device), sector, 2048),
                result,
                "{machine_model:?}, {device:#04X}, R{record}"
            );
        }
    }

    /// Runs the bootstrap until an IPL or the HLE DOS starts and returns the
    /// registers at its entry.
    fn run_bootstrap(bus: &mut Pc9801Bus<NoTrace>) -> TestCpu {
        let mut cpu = TestCpu::default();
        bus.hle_bootstrap(&mut cpu);
        while cpu.flags() & super::FLAGS_CARRY != 0 {
            run_int1bh(bus, &mut cpu);
            bus.hle_boot_step(&mut cpu);
        }
        cpu
    }

    /// Boots a machine with the floppies in drive 0 and drive 1 and the hard
    /// disk.
    fn test_boot(
        machine_model: MachineModel,
        floppies: impl IntoIterator<Item = FloppyImage>,
        hard_disk: Option<HddImage>,
    ) -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48000);
        bus.initialize_post_boot_state();
        for (drive, floppy) in floppies.into_iter().enumerate() {
            bus.insert_floppy(drive, floppy, None);
        }
        if let Some(hard_disk) = hard_disk {
            bus.insert_hdd(0, hard_disk, None);
        }
        run_bootstrap(&mut bus);
        bus
    }

    #[test]
    fn hle_bootstrap_registers_the_keys_held_since_power_on() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48_000);
        bus.initialize_post_boot_state();
        bus.push_keyboard_scancode(0x70);
        bus.push_keyboard_scancode(0x61);
        run_bootstrap(&mut bus);

        assert_eq!(bus.memory.state.ram[0x0536], 0x02, "COPY key status");
        assert_eq!(bus.memory.state.ram[0x0538], 0x01, "SHIFT key status");
        assert_eq!(bus.memory.state.ram[0x053A], 0x01, "shift state");
        assert!(!bus.scheduler.is_scheduled(Event98::KeyboardReceive));
        assert!(!bus.keyboard.has_rx_ready());
    }

    #[test]
    fn hle_bootstrap_of_a_1440k_disk_stores_its_device_type() {
        let disk = |sectors| {
            test_floppy_from_tracks(test_track(0, 1..=sectors, 2), test_track(1, 1..=sectors, 2))
        };
        for (machine_model, sectors, device) in [
            (MachineModel::PC9801F, 18, 0x90),
            (MachineModel::PC9801RA, 15, 0x90),
            (MachineModel::PC9801RA, 18, 0x30),
            (MachineModel::PC9821AS, 18, 0x30),
        ] {
            let bus = test_boot(machine_model, [disk(sectors)], None);
            assert_eq!(bus.memory.state.ram[0x0584], device, "{machine_model:?}");
        }

        let mut bus = test_boot(MachineModel::PC9821AS, [disk(18)], None);
        let device = bus.memory.state.ram[0x0584];
        let result = int1bh_floppy_call(&mut bus, (0x76, device), (0, 0, 1, 2), 18 * 512);
        assert_eq!(result, 0x00);
        assert_eq!(bus.read_byte(0x0002_0000 + 17 * 512), 18);
    }

    #[test]
    fn hle_bootstrap_selects_the_interface_of_the_boot_disk() {
        let high = |sectors, size_code| {
            test_floppy_from_tracks(test_track(0, 1..=sectors, size_code), Vec::new())
        };
        let double =
            || test_floppy_of_media(D88MediaType::Disk2DD, test_track(0, 1..=8, 2), Vec::new());
        let empty_double =
            || test_floppy_of_media(D88MediaType::Disk2DD, zeroed_track(9), Vec::new());
        for (name, floppies, device, media, access_mode, flag, equipment, mask) in [
            (
                "2HD",
                vec![high(8, 3)],
                0x90,
                0xFB,
                0xFE,
                0x02,
                0x0003,
                0xF7,
            ),
            (
                "1.44 MB",
                vec![high(18, 2)],
                0x30,
                0xFB,
                0xFF,
                0x02,
                0x0003,
                0xF7,
            ),
            ("2DD", vec![double()], 0x70, 0xF8, 0xEE, 0x00, 0x3000, 0xFB),
            (
                "2HD in drive 2",
                vec![empty_double(), high(8, 3)],
                0x91,
                0xFB,
                0xFE,
                0x02,
                0x0003,
                0xF7,
            ),
            (
                "2DD in drive 2",
                vec![high(0, 2), double()],
                0x71,
                0xF8,
                0xEE,
                0x00,
                0x3000,
                0xFB,
            ),
        ] {
            for machine_model in DUAL_MODE_MODELS {
                let mut bus = test_boot(machine_model, floppies.clone(), None);
                let name = format!("{machine_model:?} {name}");
                assert_eq!(bus.memory.state.ram[0x0584], device, "{name}");
                assert_eq!(bus.io_read_byte(0xBE), media, "{name}");
                if machine_model.has_1440k_floppy_drives() {
                    assert_eq!(bus.io_read_byte(0x04BE), access_mode, "{name}");
                }
                assert_eq!(bus.memory.state.ram[0x0500] & 0x02, flag, "{name}");
                assert_eq!(bus.ram_read_u16(0x055C), equipment, "{name}");
                assert_eq!(bus.memory.state.ram[0x0494], 0x00, "{name}");
                assert_eq!(bus.pic.state.chips[1].imr, mask, "{name}");
            }
        }
    }

    /// DA/UA table of the IO.SYS work area at 0060:006Ch.
    const DEVICE_TABLE: usize = 0x066C;

    /// Builds a hard disk with a boot sector for the controller of a model.
    fn boot_hard_disk(machine_model: MachineModel) -> HddImage {
        let (heads, sectors_per_track, sector_size) = if machine_model.has_ide() {
            (4, 17, 512)
        } else {
            (4, 33, 256)
        };
        let geometry = HddGeometry {
            cylinders: 153,
            heads,
            sectors_per_track,
            sector_size,
        };
        let data = vec![0xF4; geometry.total_bytes() as usize];
        HddImage::from_raw(geometry, HddFormat::Hdi, data)
    }

    #[test]
    fn restart_after_a_2dd_boot_selects_the_1mb_interface() {
        for machine_model in DUAL_MODE_MODELS {
            for (boot_device, ejects, hard_disk) in [
                (BootDevice::Auto, true, false),
                (BootDevice::Auto, true, true),
                (BootDevice::Dos, false, false),
                (BootDevice::Hdd1, false, true),
            ] {
                let double = test_floppy_of_media(
                    D88MediaType::Disk2DD,
                    test_track(0, 1..=8, 2),
                    Vec::new(),
                );
                let mut bus = test_boot(machine_model, [double], None);
                let name = format!("{machine_model:?} {boot_device:?}, hard disk {hard_disk}");
                assert_eq!(bus.io_read_byte(0xBE), 0xF8, "{name}");
                if ejects {
                    bus.eject_floppy(0);
                }
                if hard_disk {
                    bus.insert_hdd(0, boot_hard_disk(machine_model), None);
                }
                bus.set_boot_device(boot_device);
                run_bootstrap(&mut bus);

                assert_eq!(bus.dos.is_some(), !hard_disk, "{name}");
                assert_eq!(bus.io_read_byte(0xBE), 0xFB, "{name}");
                if machine_model.has_1440k_floppy_drives() {
                    assert_eq!(bus.io_read_byte(0x04BE), 0xFE, "{name}");
                }
                assert_eq!(bus.ram_read_u16(0x055C) & 0xF00F, 0x0003, "{name}");
                let mask = bus.pic.state.chips[1].imr;
                assert_eq!(mask & 0x0C, SLAVE_PIC_MASK_FDC_640K, "{name}");
                if !hard_disk {
                    assert_eq!(
                        bus.memory.state.ram[DEVICE_TABLE..DEVICE_TABLE + 3],
                        [0x90, 0x91, 0x00],
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn hle_dos_gives_both_floppy_drives_a_letter_with_every_disk_at_power_on() {
        let high = test_floppy_from_tracks(
            test_track(0, 1..=8, 3)
                .into_iter()
                .map(|mut sector| {
                    sector.data.fill(0);
                    sector
                })
                .collect(),
            Vec::new(),
        );
        let double = test_floppy_of_media(D88MediaType::Disk2DD, zeroed_track(9), Vec::new());
        for (name, first, second, separate_drives) in [
            ("empty", None, None, [0x90, 0x91]),
            ("2HD in drive 1", Some(&high), None, [0x90, 0x91]),
            ("2DD in drive 1", Some(&double), None, [0x70, 0x91]),
            ("2DD in drive 2", None, Some(&double), [0x90, 0x71]),
            (
                "2HD in drive 1 and 2DD in drive 2",
                Some(&high),
                Some(&double),
                [0x90, 0x71],
            ),
            (
                "2DD in drive 1 and 2HD in drive 2",
                Some(&double),
                Some(&high),
                [0x70, 0x91],
            ),
        ] {
            for (machine_model, devices) in [
                (MachineModel::PC9801F, separate_drives),
                (MachineModel::PC9801VM, [0x90, 0x91]),
                (MachineModel::PC9801RA, [0x90, 0x91]),
                (MachineModel::PC9821AP, [0x90, 0x91]),
            ] {
                let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48000);
                bus.initialize_post_boot_state();
                for (drive, floppy) in [first, second].into_iter().enumerate() {
                    if let Some(floppy) = floppy {
                        bus.insert_floppy(drive, floppy.clone(), None);
                    }
                }
                run_bootstrap(&mut bus);
                assert_eq!(
                    bus.memory.state.ram[DEVICE_TABLE..DEVICE_TABLE + 3],
                    [devices[0], devices[1], 0x00],
                    "{machine_model:?}: {name}"
                );
            }
        }
    }

    #[test]
    fn rejected_floppy_disk_leaves_the_1mb_interface() {
        for machine_model in DUAL_MODE_MODELS {
            for floppy in [
                test_floppy_of_media(D88MediaType::Disk2DD, zeroed_track(8), Vec::new()),
                test_floppy_of_media(D88MediaType::Disk2HD, zeroed_track(18), Vec::new()),
                test_floppy_of_media(D88MediaType::Disk2DD, Vec::new(), Vec::new()),
            ] {
                // The HLE DOS boots without another device.
                for hard_disk in [Some(boot_hard_disk(machine_model)), None] {
                    let boots_dos = hard_disk.is_none();
                    let mut bus = test_boot(machine_model, [floppy.clone()], hard_disk);
                    assert_eq!(bus.dos.is_some(), boots_dos);
                    let boot_device = if boots_dos { 0x90 } else { 0x80 };
                    assert_eq!(bus.memory.state.ram[0x0584], boot_device);
                    assert_eq!(bus.io_read_byte(0xBE), 0xFB);
                    if machine_model.has_1440k_floppy_drives() {
                        assert_eq!(bus.io_read_byte(0x04BE), 0xFE);
                    }
                    assert_eq!(bus.memory.state.ram[0x0500] & 0x02, 0x02);
                    assert_eq!(bus.ram_read_u16(0x055C) & 0xF00F, 0x0003);
                    let mask = bus.pic.state.chips[1].imr;
                    assert_eq!(mask & 0x08, 0x00, "the 1 MB interrupt is unmasked");
                    assert_eq!(mask & 0x04, 0x04, "the 640 KB interrupt is masked");
                }
            }
        }
    }

    #[test]
    fn int1bh_fdd_call_for_the_other_interface_changes_nothing() {
        for machine_model in DUAL_MODE_MODELS {
            for (is_1mb, accepted, media, devices) in [
                (true, 0x30, 0xFB, [0x70, 0xF0, 0x50].as_slice()),
                (false, 0x70, 0xF8, &[0x10, 0x30, 0x90, 0xB0, 0x50]),
                (false, 0xF0, 0xFA, &[0x10, 0x30, 0x90, 0xB0, 0x50]),
            ] {
                let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
                bus.pic.state.chips[1].imr = 0x00;
                let floppy = test_floppy_from_tracks(test_track(0, 1..=18, 2), Vec::new());
                bus.insert_floppy(0, floppy, None);
                bus.select_floppy_interface_mode(is_1mb);
                let accepted_result =
                    int1bh_floppy_call(&mut bus, (0x04, accepted), (0, 0, 0, 0), 0);
                assert!(accepted_result < 0x20, "{accepted:02X}h");
                assert_eq!(bus.io_read_byte(0xBE), media);
                let access_modes = |bus: &Pc9801Bus<NoTrace>| {
                    bus.three_mode_port.as_ref().map(|port| port.state.clone())
                };
                let port_state = access_modes(&bus);
                let floppy_state = bus.floppy.capture_state().expect("the state is complete");
                let work_area = bus.memory.state.ram[0x0400..0x0600].to_vec();
                for &device in devices {
                    for command in 0x00..=0xFF {
                        let name = format!("{machine_model:?} {command:02X}h {device:02X}h");
                        let result =
                            int1bh_floppy_call(&mut bus, (command, device), (0, 0, 1, 2), 512);
                        assert_eq!(result, 0x40, "{name}");
                        let flags = bus.read_byte(super::iret_stack_base(&TestCpu::default()) + 4);
                        assert_eq!(flags & 0x01, 0x01, "{name}, carry");
                        assert_eq!(bus.io_read_byte(0xBE), media, "{name}");
                        assert_eq!(access_modes(&bus), port_state, "{name}");
                        assert_eq!(
                            bus.floppy.capture_state().expect("the state is complete"),
                            floppy_state,
                            "{name}"
                        );
                        assert_eq!(
                            bus.memory.state.ram[0x0400..0x0600],
                            work_area,
                            "{name}, work area"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn int1bh_fdd_calls_need_the_active_interface_and_its_interrupt() {
        const DEVICES: [u8; 7] = [0x10, 0x30, 0x50, 0x70, 0x90, 0xB0, 0xF0];
        const DEVICES_OF_1MB: &[u8] = &[0x10, 0x30, 0x90, 0xB0];
        const DEVICES_OF_640K: &[u8] = &[0x70, 0xF0];
        for machine_model in DUAL_MODE_MODELS {
            let devices_with_masked_interrupt = match machine_model {
                MachineModel::PC9801F | MachineModel::PC9801VM | MachineModel::PC9801VX => {
                    DEVICES_OF_1MB
                }
                MachineModel::PC9801RS
                | MachineModel::PC9801RA
                | MachineModel::PC9821AS
                | MachineModel::PC9821AP => &[],
            };
            for (is_1mb, mask, accepted) in [
                (true, 0x00, DEVICES_OF_1MB),
                (true, SLAVE_PIC_MASK_FDC_640K, DEVICES_OF_1MB),
                (true, SLAVE_PIC_MASK_FDC_1MB, devices_with_masked_interrupt),
                (false, 0x00, DEVICES_OF_640K),
                (false, SLAVE_PIC_MASK_FDC_1MB, DEVICES_OF_640K),
                (false, SLAVE_PIC_MASK_FDC_640K, &[]),
            ] {
                let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
                bus.pic.state.chips[1].imr = mask;
                bus.select_floppy_interface_mode(is_1mb);
                for device in DEVICES {
                    let result = int1bh_floppy_call(&mut bus, (0x03, device), (0, 0, 0, 0), 0);
                    let expected = if accepted.contains(&device) {
                        0x00
                    } else {
                        0x40
                    };
                    assert_eq!(
                        result, expected,
                        "{machine_model:?} 1 MB {is_1mb}, mask {mask:02X}h, {device:02X}h"
                    );
                }
            }
        }
    }

    #[test]
    fn int1bh_fdd_call_selects_the_access_mode_of_its_device_type() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::Low, 48_000);
        bus.insert_floppy(
            0,
            test_floppy_from_tracks(test_track(0, 1..=18, 2), Vec::new()),
            None,
        );
        for (device, media, access_mode, result) in [
            (0x10, 0xF9, 0xFE, 0xE0),
            (0x30, 0xFB, 0xFF, 0x00),
            (0x90, 0xFB, 0xFE, 0xE0),
            (0xB0, 0xFB, 0xFF, 0x00),
        ] {
            let read = int1bh_floppy_call(&mut bus, (0x56, device), (0, 0, 1, 2), 512);
            assert_eq!(read, result, "{device:02X}h");
            assert_eq!(bus.io_read_byte(0xBE), media, "{device:02X}h");
            assert_eq!(bus.io_read_byte(0x04BE), access_mode, "{device:02X}h");
        }
    }

    #[test]
    fn int1bh_fdd_sense_reports_the_capabilities_for_the_active_interface() {
        for machine_model in [MachineModel::PC9821AS, MachineModel::PC9821AP] {
            for (is_1mb, device, results) in [
                (true, 0x90, [0x01, 0x09, 0x0D]),
                (true, 0xF0, [0x40, 0x40, 0x40]),
                (false, 0x90, [0x40, 0x40, 0x40]),
                (false, 0xF0, [0x01, 0x09, 0x09]),
                (false, 0x70, [0x07, 0x0F, 0x0F]),
            ] {
                let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
                bus.pic.state.chips[1].imr = 0x00;
                bus.select_floppy_interface_mode(is_1mb);
                let floppy = test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new());
                bus.insert_floppy(0, floppy, None);
                for (command, expected) in [0x04, 0x84, 0xC4].into_iter().zip(results) {
                    assert_eq!(
                        int1bh_floppy_call(&mut bus, (command, device), (0, 0, 0, 0), 0),
                        expected,
                        "{machine_model:?} 1 MB {is_1mb} {command:02X}h {device:02X}h"
                    );
                }
            }
        }
    }

    #[test]
    fn int1bh_fdd_mode_functions_store_the_modes_of_the_units() {
        for (machine_model, command, device, addresses) in [
            (MachineModel::PC9801RS, 0x0E, 0x12, [0xF2, 0xFF]),
            (MachineModel::PC9801RS, 0x8E, 0x12, [0x2F, 0xFF]),
            (MachineModel::PC9801RS, 0x0E, 0x92, [0xF2, 0xFF]),
            (MachineModel::PC9801RS, 0x8E, 0xF1, [0xFF, 0x1F]),
            (MachineModel::PC9801RS, 0x0E, 0x32, [0xFF, 0xFF]),
            (MachineModel::PC9821AP, 0x0E, 0x32, [0xF2, 0xFF]),
            (MachineModel::PC9821AP, 0x8E, 0xB2, [0x2F, 0xFF]),
            (MachineModel::PC9821AP, 0x0E, 0x71, [0xFF, 0xF1]),
            (MachineModel::PC9821AP, 0x8E, 0xF1, [0xFF, 0x1F]),
            (MachineModel::PC9801F, 0x0E, 0x71, [0xFF, 0xF1]),
            (MachineModel::PC9801F, 0x8E, 0x91, [0x1F, 0xFF]),
            (MachineModel::PC9801F, 0x8E, 0x51, [0xFF, 0x1F]),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.pic.state.chips[1].imr = 0x00;
            bus.memory.state.ram[0x0493] = 0xFF;
            bus.memory.state.ram[0x05CA] = 0xFF;
            bus.select_floppy_interface_mode(device & 0x40 == 0);
            let result = int1bh_floppy_call(&mut bus, (command, device), (0, 0, 0, 0), 0);
            assert_eq!(result, 0x00);
            assert_eq!(
                [0x0493, 0x05CA].map(|address| bus.memory.state.ram[address]),
                addresses,
                "{machine_model:?} {command:02X}h {device:02X}h"
            );
        }
    }

    #[test]
    fn int1bh_fdd_initialize_functions_set_the_modes_and_the_attention_flag() {
        use MachineModel::{PC9801F, PC9801RS, PC9821AP};
        for (machine_model, is_1mb, command, device, modes, attention, result) in [
            (PC9801RS, true, 0x03, 0x90, [0xFF, 0x00], 0x00, 0x00),
            (PC9801RS, true, 0x03, 0x10, [0xFF, 0x00], 0x00, 0x00),
            (PC9801RS, true, 0x03, 0x30, [0x00, 0x00], 0x00, 0x00),
            (PC9801RS, true, 0x83, 0x90, [0x00, 0x00], 0x00, 0x00),
            (PC9801RS, true, 0x83, 0xF0, [0x00, 0x00], 0x00, 0x40),
            (PC9801RS, false, 0x03, 0x70, [0x00, 0xFF], 0x00, 0x00),
            (PC9801RS, false, 0x83, 0x70, [0x00, 0x00], 0x04, 0x00),
            (PC9801RS, false, 0x83, 0xF0, [0x00, 0x00], 0x04, 0x00),
            (PC9821AP, true, 0x03, 0x90, [0xFF, 0x00], 0x00, 0x00),
            (PC9821AP, true, 0x03, 0xB0, [0xFF, 0x00], 0x00, 0x00),
            (PC9821AP, true, 0x83, 0xF0, [0x00, 0x00], 0x00, 0x40),
            (PC9821AP, false, 0x03, 0xF0, [0x00, 0xFF], 0x00, 0x00),
            (PC9821AP, false, 0x83, 0x70, [0x00, 0x00], 0x04, 0x00),
            (PC9801F, false, 0x03, 0x70, [0x00, 0xFF], 0x00, 0x00),
            (PC9801F, false, 0x83, 0x70, [0x00, 0xFF], 0x00, 0x00),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.pic.state.chips[1].imr = 0x00;
            bus.memory.state.ram[0x0493] = 0x00;
            bus.memory.state.ram[0x05CA] = 0x00;
            if !is_1mb {
                let disk = test_floppy_of_media(
                    D88MediaType::Disk2DD,
                    test_track(0, 1..=9, 2),
                    Vec::new(),
                );
                bus.insert_floppy(0, disk, None);
            }
            bus.select_floppy_interface_mode(is_1mb);
            let name = format!("{machine_model:?} 1 MB {is_1mb} {command:02X}h {device:02X}h");
            let call_result = int1bh_floppy_call(&mut bus, (command, device), (0, 0, 0, 0), 0);
            assert_eq!(call_result, result, "{name}");
            let stored = [0x0493, 0x05CA].map(|address| bus.memory.state.ram[address]);
            assert_eq!(stored, modes, "{name}");
            assert_eq!(bus.memory.state.ram[0x0500] & 0x04, attention, "{name}");

            let initialize = int1bh_floppy_call(&mut bus, (0x03, device), (0, 0, 0, 0), 0);
            assert_eq!(initialize, result, "{name}");
            let kept = bus.memory.state.ram[0x0500] & 0x04;
            assert_eq!(kept, attention, "{name}, 03h keeps the flag");
        }
    }

    #[test]
    fn int1bh_fdd_sense_reports_the_modes_of_a_640k_drive() {
        for (machine_model, modes, device, results) in [
            (MachineModel::PC9801RS, 0xFF, 0x10, [0x05, 0x0D, 0x0D]),
            (MachineModel::PC9821AP, 0xFF, 0x10, [0x05, 0x0D, 0x0D]),
            (MachineModel::PC9801RS, 0xEF, 0x10, [0x01, 0x09, 0x09]),
            (MachineModel::PC9821AP, 0xEF, 0x10, [0x01, 0x09, 0x0D]),
            (MachineModel::PC9801RS, 0xFE, 0x10, [0x04, 0x0C, 0x0C]),
            (MachineModel::PC9801VM, 0xFF, 0x70, [0x07, 0x0F, 0x0F]),
            (MachineModel::PC9801VX, 0xFF, 0x70, [0x07, 0x0F, 0x0F]),
            (MachineModel::PC9801RS, 0xFF, 0x70, [0x07, 0x0F, 0x0F]),
            (MachineModel::PC9801RA, 0xFF, 0x70, [0x07, 0x0F, 0x0F]),
            (MachineModel::PC9801RS, 0xFF, 0xF0, [0x01, 0x09, 0x09]),
            (MachineModel::PC9801RS, 0x00, 0xF0, [0x01, 0x09, 0x09]),
            (MachineModel::PC9801F, 0xFF, 0x70, [0x07, 0x07, 0x07]),
            (MachineModel::PC9801F, 0xFF, 0x50, [0x03, 0x03, 0x03]),
            (MachineModel::PC9801RS, 0x00, 0x90, [0x01, 0x09, 0x09]),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            bus.pic.state.chips[1].imr = 0x00;
            bus.memory.state.ram[0x0493] = modes;
            bus.memory.state.ram[0x05CA] = modes;
            activate_interface(&mut bus, device);
            let floppy =
                test_floppy_of_media(D88MediaType::Disk2DD, test_track(0, 1..=8, 2), Vec::new());
            bus.insert_floppy(0, floppy, None);
            for (command, expected) in [0x04, 0x84, 0xC4].into_iter().zip(results) {
                assert_eq!(
                    int1bh_floppy_call(&mut bus, (command, device), (0, 0, 0, 0), 0),
                    expected,
                    "{machine_model:?} {command:02X}h {device:02X}h {modes:02X}h"
                );
            }
        }

        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RS, CpuMode::Low, 48_000);
        bus.pic.state.chips[1].imr = 0x00;
        bus.memory.state.ram[0x0500] |= 0x04;
        activate_interface(&mut bus, 0x70);
        bus.insert_floppy(
            0,
            test_floppy_of_media(D88MediaType::Disk2DD, test_track(0, 1..=8, 2), Vec::new()),
            None,
        );
        let sense = int1bh_floppy_call(&mut bus, (0x04, 0x70), (0, 0, 0, 0), 0);
        assert_eq!(sense, 0x05, "the attention interrupts are enabled");

        let floppy = test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new());
        bus.insert_floppy(0, floppy, None);
        let sense = int1bh_floppy_call(&mut bus, (0x84, 0xF0), (0, 0, 0, 0), 0);
        assert_eq!(sense, 0x09, "a 2HD disk keeps the 640 KB interface");
    }

    #[test]
    fn int1bh_fdd_multi_track_transfer_changes_the_head_only_after_the_last_sector() {
        let good = |head| test_track(head, 1..=8, 3);
        for (name, head_0, head_1, record, sectors, result, transferred) in [
            ("no R1", test_track(0, 2..=8, 3), good(1), 1, 1, 0xC0, 0),
            ("no R8", test_track(0, 1..=7, 3), good(1), 7, 3, 0xC0, 1),
            ("head 0 unformatted", Vec::new(), good(1), 1, 1, 0xE0, 0),
            (
                "head 0 in FM",
                recorded_in_fm(good(0)),
                good(1),
                1,
                1,
                0xE0,
                0,
            ),
            ("head 1 unformatted", good(0), Vec::new(), 8, 2, 0xE0, 1),
        ] {
            let case = TransferCase {
                name,
                floppy: test_floppy_from_tracks(head_0, head_1),
                command: (0xD0, 0x90),
                first: (0, record),
                bytes: sectors * 1024,
                result,
                transferred,
            };
            check_transfer_case(MachineModel::PC9801RA, &case);
        }
    }

    #[test]
    fn int1bh_fdd_transfer_stops_before_a_sector_without_an_id_address_mark() {
        let track = || without_id_mark(test_track(0, 1..=8, 3), 3);
        let unreadable = || without_id_mark(test_track(0, 1..=1, 3), 1);
        for (name, head_0, modifiers, record, sectors, result, transferred) in [
            ("first sector", track(), 0x50, 3, 1, 0xE0, 0),
            ("second sector", track(), 0x50, 2, 3, 0xE0, 1),
            ("MT second sector", track(), 0xD0, 2, 3, 0xE0, 1),
            ("later sectors", track(), 0x50, 4, 2, 0x00, 2),
            ("no readable ID", unreadable(), 0x50, 1, 1, 0xE0, 0),
        ] {
            let case = TransferCase {
                name,
                floppy: test_floppy_from_tracks(head_0, test_track(1, 1..=8, 3)),
                command: (modifiers, 0x90),
                first: (0, record),
                bytes: sectors * 1024,
                result,
                transferred,
            };
            check_transfer_case(MachineModel::PC9801RA, &case);
        }
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_needs_a_readable_id() {
        let good = |head| test_track(head, 1..=2, 3);
        let one_missing = || without_id_mark(good(0), 1);
        let all_missing = || without_id_mark(one_missing(), 2);
        for (name, head_0, command, result) in [
            ("good track", good(0), (0x52, 0x90), 0x00),
            ("unformatted track", Vec::new(), (0x52, 0x90), 0xE0),
            ("MT, unformatted track", Vec::new(), (0xD2, 0x90), 0xE0),
            ("all ID marks missing", all_missing(), (0x52, 0x90), 0xE0),
            ("one ID mark missing", one_missing(), (0x52, 0x90), 0x00),
            ("FM call, MFM track", good(0), (0x12, 0x90), 0xE0),
            (
                "MFM call, FM track",
                recorded_in_fm(good(0)),
                (0x52, 0x90),
                0xE0,
            ),
            (
                "FM call, FM track",
                recorded_in_fm(good(0)),
                (0x12, 0x90),
                0x00,
            ),
            ("640 KB call, 2HD", good(0), (0x52, 0x10), 0xE0),
        ] {
            let mut bus = test_bus();
            bus.insert_floppy(0, test_floppy_from_tracks(head_0, good(1)), None);
            assert_eq!(
                int1bh_floppy_call(&mut bus, command, (0, 0, 1, 3), 1024),
                result,
                "{name}"
            );
            let transferred = bus.read_byte(0x0002_0000) != 0;
            assert_eq!(transferred, result == 0x00, "{name}");
        }
    }

    #[test]
    fn int1bh_fdd_640k_calls_need_the_interrupt_after_a_2dd_boot() {
        let high = || test_floppy_from_tracks(test_track(0, 1..=8, 3), Vec::new());
        let double =
            || test_floppy_of_media(D88MediaType::Disk2DD, test_track(0, 1..=9, 2), Vec::new());
        for (machine_model, floppy, mask, rejected) in [
            (MachineModel::PC9801F, high(), 0xF1, false),
            (MachineModel::PC9801F, double(), 0xF1, false),
            (MachineModel::PC9801VM, high(), 0xF7, true),
            (MachineModel::PC9801VM, double(), 0xFB, false),
            (MachineModel::PC9801RA, high(), 0xF7, true),
            (MachineModel::PC9801RA, double(), 0xFB, false),
        ] {
            let mut bus = test_boot(machine_model, [floppy], None);
            assert_eq!(bus.pic.state.chips[1].imr, mask, "{machine_model:?}");
            for function in 0x00..=0x0E {
                let sector = (0, 0, 1, 2);
                let result = int1bh_floppy_call(&mut bus, (0x50 | function, 0x70), sector, 4);
                assert_eq!(
                    result == 0x40,
                    rejected,
                    "{machine_model:?}, mask {mask:#04X}, function {function:#04X}"
                );
            }
        }
    }

    /// Runs the INT 1Bh diagnostic read with MF and seek on cylinder 0,
    /// head 0 into 2000:0000 and returns the result in AH.
    fn int1bh_read_diagnostic(
        bus: &mut Pc9801Bus<NoTrace>,
        size_code: u8,
        record: u8,
        transfer_bytes: u16,
    ) -> u8 {
        int1bh_floppy_call(bus, (0x52, 0x90), (0, 0, record, size_code), transfer_bytes)
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_starts_at_the_first_sector_of_the_track() {
        let mut bus = test_bus();
        let floppy = test_floppy_from_tracks(
            vec![
                test_sector(0, 3, 0x00, 3),
                test_sector(0, 2, 0x00, 2),
                test_sector(0, 1, 0x00, 1),
            ],
            Vec::new(),
        );
        bus.insert_floppy(0, floppy, None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 2, 2048), 0x00);
        assert_eq!(bus.read_byte(0x0002_0000), 3);
        assert_eq!(bus.read_byte(0x0002_0400), 2);
        assert_eq!(bus.read_byte(0x0002_0800), 0);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_of_a_rotated_track_reads_each_sector_once() {
        for model in [MachineModel::PC9801RA, MachineModel::PC9821AS] {
            let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::Low, 48000);
            let floppy = test_floppy_from_tracks(test_track(0, [2, 3, 1], 3), Vec::new());
            bus.insert_floppy(0, floppy, None);

            assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 3072), 0x00);
            for record in 1..=3 {
                let address = 0x0002_0000 + (u32::from(record) - 1) * 1024;
                assert_eq!(bus.read_byte(address), record, "{model:?}");
                assert_eq!(bus.read_byte(address + 1023), record, "{model:?}");
            }
        }
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_continues_a_short_field_with_its_crc_and_gap() {
        let mut bus = test_bus();
        let floppy = test_floppy_from_tracks(
            vec![
                test_sector_with_size(0, 1, 1, 0x00, 0x11),
                test_sector_with_size(0, 2, 1, 0x00, 0x22),
            ],
            Vec::new(),
        );
        bus.insert_floppy(0, floppy, None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 2048), 0x00);
        let expected = device::upd765a_fdc::sequencer::data_field_read_bytes(
            &[0x11; 256],
            false,
            device::floppy_drive::TrackEncoding::Mfm,
            1024,
        );
        let first_field: Vec<u8> = (0..1024)
            .map(|index| bus.read_byte(0x0002_0000 + index))
            .collect();
        assert_eq!(first_field, expected.as_ref());
        assert!(first_field[258..].iter().all(|&byte| byte == 0x4E));
        assert_eq!(
            bus.read_byte(0x0002_0400),
            0x11,
            "the ID of sector 2 passes during the first field"
        );
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_transfers_a_sector_with_a_data_crc_error() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xB0), None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 3 * 1024), 0x00);
        assert_eq!(unit_0_status(&bus), [0x00, 0x20, 0x20]);
        assert_eq!(bus.read_byte(0x0002_0400), 2);
        assert_eq!(bus.read_byte(0x0002_0800), 3);
    }

    /// Returns ST0, ST1 and ST2 of the last command of unit 0 on the 1 MB
    /// interface.
    fn unit_0_status(bus: &Pc9801Bus<NoTrace>) -> [u8; 3] {
        [0x0564, 0x0565, 0x0566].map(|address| bus.memory.state.ram[address])
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_reports_a_deleted_data_mark() {
        let mut bus = test_bus();
        let floppy = test_floppy_from_tracks(
            vec![test_sector(0, 1, 0x00, 1), test_deleted_sector(2)],
            Vec::new(),
        );
        bus.insert_floppy(0, floppy, None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 2048), 0x10);
        assert_eq!(bus.read_byte(0x0002_0400), 2);
    }

    /// Builds a sector of 1024 bytes with a deleted data address mark.
    fn test_deleted_sector(record: u8) -> D88Sector {
        let mut sector = test_sector(0, record, 0x10, record);
        sector.deleted = device::floppy::d88::D88_DELETED_MARK;
        sector
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_stops_at_a_sector_without_a_data_address_mark() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xF0), None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 3 * 1024), 0xF0);
        assert_eq!(bus.read_byte(0x0002_0000), 1);
        assert_eq!(bus.read_byte(0x0002_0400), 0);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_transfers_a_sector_with_an_id_crc_error() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xA0), None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 3 * 1024), 0x00);
        assert_eq!(unit_0_status(&bus), [0x00, 0x20, 0x00]);
        assert_eq!(bus.read_byte(0x0002_0400), 2);
        assert_eq!(bus.read_byte(0x0002_0800), 3);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_skips_a_sector_without_an_id_address_mark() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0xE0), None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 2048), 0x00);
        assert_eq!(bus.read_byte(0x0002_0000), 1);
        assert_eq!(bus.read_byte(0x0002_0400), 3);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_reports_a_deleted_mark_after_crc_errors() {
        let mut bus = test_bus();
        let floppy = test_floppy_from_tracks(
            vec![
                test_sector(0, 1, 0xA0, 1),
                test_sector(0, 2, 0xB0, 2),
                test_deleted_sector(3),
            ],
            Vec::new(),
        );
        bus.insert_floppy(0, floppy, None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 3 * 1024), 0x10);
        assert_eq!(unit_0_status(&bus), [0x00, 0x20, 0x60]);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_reports_a_deleted_mark_before_an_id_crc_error() {
        let mut bus = test_bus();
        let floppy = test_floppy_from_tracks(
            vec![test_deleted_sector(1), test_sector(0, 2, 0xA0, 2)],
            Vec::new(),
        );
        bus.insert_floppy(0, floppy, None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 2048), 0x10);
        assert_eq!(unit_0_status(&bus), [0x00, 0x20, 0x40]);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_ends_after_the_sector_count_of_the_format_table() {
        for status in [0x00, 0xB0] {
            let mut track = test_track(0, 1..=8, 3);
            track[1].status = status;
            let mut bus = test_bus();
            bus.insert_floppy(0, test_floppy_from_tracks(track, Vec::new()), None);

            assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 9 * 1024), 0x30);
            assert_eq!(bus.read_byte(0x0002_1C00), 8);
            assert_eq!(bus.read_byte(0x0002_2000), 0);
        }
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_of_a_short_track_continues_after_the_index() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0x00), None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 4 * 1024), 0x00);
        assert_eq!(bus.read_byte(0x0002_0800), 3);
        assert_eq!(bus.read_byte(0x0002_0C00), 1);
    }

    #[test]
    fn int1bh_fdd_diagnostic_read_ends_inside_a_sector_after_bx_bytes() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_defect_floppy(0x00), None);

        assert_eq!(int1bh_read_diagnostic(&mut bus, 3, 1, 1024 + 100), 0x00);
        assert_eq!(bus.read_byte(0x0002_0400 + 99), 2);
        assert_eq!(bus.read_byte(0x0002_0400 + 100), 0);
    }

    /// Builds an NFD R1 floppy whose track 0 holds the weak 256-byte sector
    /// C0 H0 R1 N1, recorded with three copies of its data filled with A0h,
    /// A1h and A2h.
    fn test_weak_nfd_floppy() -> FloppyImage {
        test_nfd_floppy(&[])
    }

    /// Builds the floppy of [`test_weak_nfd_floppy`] with special reads on
    /// track 0. Each has the FDC command index, C/H/R/N, the disk BIOS result
    /// and the fill byte of its 256 bytes of data.
    fn test_nfd_floppy(special_reads: &[(u8, [u8; 4], u8, u8)]) -> FloppyImage {
        const COMMON_HEADER_SIZE: usize = 0x120;
        const TRACK_TABLE_SIZE: usize = 164 * 4;
        const TRACK_HEADER_SIZE: usize = 16;
        const SECTOR_ENTRY_SIZE: usize = 16;
        let track_offset = COMMON_HEADER_SIZE + TRACK_TABLE_SIZE;
        let entry_count = 1 + special_reads.len();
        let head_size = track_offset + TRACK_HEADER_SIZE + entry_count * SECTOR_ENTRY_SIZE;
        let mut bytes = vec![0u8; head_size];
        bytes[..15].copy_from_slice(b"T98FDDIMAGE.R1\0");
        bytes[0x110..0x114].copy_from_slice(&(head_size as u32).to_le_bytes());
        bytes[COMMON_HEADER_SIZE..COMMON_HEADER_SIZE + 4]
            .copy_from_slice(&(track_offset as u32).to_le_bytes());
        bytes[track_offset] = 1;
        bytes[track_offset + 2] = special_reads.len() as u8;
        let entry = track_offset + TRACK_HEADER_SIZE;
        bytes[entry..entry + 5].copy_from_slice(&[0, 0, 1, 1, 1]);
        bytes[entry + 10] = 2;
        bytes[entry + 11] = 0x90;
        for copy in 0..3u8 {
            bytes.extend_from_slice(&[0xA0 + copy; 256]);
        }
        for (index, (command, identifier, status, fill)) in special_reads.iter().enumerate() {
            let entry = entry + (1 + index) * SECTOR_ENTRY_SIZE;
            bytes[entry] = *command;
            bytes[entry + 1..entry + 5].copy_from_slice(identifier);
            bytes[entry + 5] = *status;
            bytes[entry + 10..entry + 14].copy_from_slice(&256u32.to_le_bytes());
            bytes.extend_from_slice(&[*fill; 256]);
        }
        FloppyImage::from_nfd_bytes(&bytes).unwrap()
    }

    /// Runs the INT 1Bh read `ah` of 256 bytes from C0 H0 R1 N1 into
    /// 2000:0000 and returns the first byte read.
    fn int1bh_read_weak_sector(bus: &mut Pc9801Bus<NoTrace>, ah: u8) -> u8 {
        let mut cpu = TestCpu::default();
        cpu.set_ax(u16::from(ah) << 8 | 0x90);
        cpu.set_bx(256);
        cpu.set_cx(0x0100);
        cpu.set_dx(0x0001);
        cpu.set_bp(0);
        cpu.set_es(0x2000);
        cpu.set_segment_base_for_test(SegmentRegister::ES, 0x0002_0000);
        run_int1bh(bus, &mut cpu);
        bus.read_byte(0x0002_0000)
    }

    #[test]
    fn int1bh_fdd_reads_of_a_weak_sector_return_its_recorded_copies_in_turn() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_weak_nfd_floppy(), None);

        let first_bytes: Vec<u8> = [READ_DATA, 0x52, READ_DATA, 0x52]
            .into_iter()
            .map(|ah| int1bh_read_weak_sector(&mut bus, ah))
            .collect();

        assert_eq!(first_bytes, [0xA0, 0xA1, 0xA2, 0xA0]);
    }

    #[test]
    fn int1bh_fdd_special_reads_of_unlisted_ids_return_their_recorded_data_and_result() {
        let mut bus = test_bus();
        let image = test_nfd_floppy(&[
            (0x06, [0, 0, 0xF5, 3], 0xB0, 0xC5),
            (0x02, [0, 0, 0xF6, 3], 0x00, 0xC6),
        ]);
        bus.insert_floppy(0, image, None);
        let mut read = |ah: u8, record: u8| {
            let mut cpu = TestCpu::default();
            cpu.set_ax(u16::from(ah) << 8 | 0x90);
            cpu.set_bx(256);
            cpu.set_cx(0x0300);
            cpu.set_dx(u16::from(record));
            cpu.set_es(0x2000);
            cpu.set_segment_base_for_test(SegmentRegister::ES, 0x0002_0000);
            run_int1bh(&mut bus, &mut cpu);
            (cpu.ah(), bus.read_byte(0x0002_00FF))
        };

        assert_eq!(read(READ_DATA, 0xF5), (0xB0, 0xC5));
        assert_eq!(read(0x52, 0xF6), (0x00, 0xC6));
        assert_eq!(read(READ_DATA, 0xF6).0, 0xC0);
    }

    #[test]
    fn int1bh_fdd_weak_sector_reads_replay_from_a_restored_bus_state() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_weak_nfd_floppy(), None);
        assert_eq!(int1bh_read_weak_sector(&mut bus, READ_DATA), 0xA0);
        let snapshot = bus.capture_runtime_state().unwrap();

        let run = |bus: &mut Pc9801Bus<NoTrace>| -> (Vec<u8>, Vec<u8>) {
            let first_bytes = [READ_DATA, 0x52]
                .into_iter()
                .map(|ah| int1bh_read_weak_sector(bus, ah))
                .collect();
            let payload = save_state::encode_runtime_state(&bus.capture_runtime_state().unwrap());
            (first_bytes, payload)
        };
        let expected = run(&mut bus);
        bus.restore_runtime_state(snapshot).unwrap();
        let replayed = run(&mut bus);

        assert_eq!(expected.0, [0xA1, 0xA2]);
        assert_eq!(replayed, expected);
    }

    #[test]
    fn int1bh_fdd_read_takes_the_pending_statuses_so_a_disk_swap_reports() {
        let mut bus = test_bus();
        bus.insert_floppy(0, test_hdm_floppy(0xA5), None);
        bus.set_current_cycle(1000);
        assert_eq!(bus.floppy.fdc_1mb().state.drive_st0, [0; 4]);
        bus.write_fdc_data(0, 0x07);
        bus.write_fdc_data(0, 0x00);
        let seek_end = bus.next_event_cycle().expect("the seek ends");
        bus.set_current_cycle(seek_end + 1_000_000);
        assert_eq!(bus.floppy.fdc_1mb().state.drive_st0[0], 0x20);

        let mut cpu = TestCpu::default();
        cpu.set_ax(0x4690);
        cpu.set_bx(1024);
        cpu.set_cx(0x0300);
        cpu.set_dx(0x0001);
        cpu.set_bp(0);
        cpu.set_es(0x2000);
        cpu.set_segment_base_for_test(SegmentRegister::ES, 0x0002_0000);
        run_int1bh(&mut bus, &mut cpu);

        assert_eq!(cpu.ah(), 0x00);
        assert_eq!(bus.floppy.fdc_1mb().state.drive_st0, [0; 4]);
        assert_eq!(bus.memory.state.ram[0x0564], 0x20);
        assert_eq!(bus.memory.state.ram[0x055E], 0x00);

        bus.eject_floppy(0);
        assert_eq!(bus.floppy.fdc_1mb().state.drive_st0[0], 0xC8);
    }

    fn test_ide_bus(first_sector_byte: u8) -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::new(MachineModel::PC9821AS, CpuMode::Low, 48000);
        let geometry = HddGeometry {
            cylinders: 20,
            heads: 4,
            sectors_per_track: 17,
            sector_size: 512,
        };
        let mut data = vec![0u8; geometry.total_bytes() as usize];
        data[0] = first_sector_byte;
        bus.insert_hdd(0, HddImage::from_raw(geometry, HddFormat::Hdi, data), None);
        bus
    }

    #[test]
    fn int1bh_ide_read_uses_paged_protected_mode_buffer() {
        let mut bus = test_ide_bus(0xA5);
        setup_hle_page_tables(&mut bus);

        let mut cpu = TestCpu::default();
        cpu.set_ax(0x0680);
        cpu.set_bx(0x0200);
        cpu.set_cx(0x0000);
        cpu.set_dx(0x0000);
        cpu.set_bp(0);
        cpu.set_es(0x2222);
        cpu.set_segment_base_for_test(SegmentRegister::ES, 0x0002_0000);

        run_int1bh(&mut bus, &mut cpu);

        assert_eq!(cpu.ah(), 0x00);
        assert_eq!(bus.read_byte(0x0003_0000), 0xA5);
        assert_eq!(bus.read_byte(0x0002_0000), 0x00);
        assert_eq!(bus.read_byte(0x0002_2220), 0x00);
    }

    #[test]
    fn int1bh_ide_write_uses_paged_protected_mode_buffer() {
        let mut bus = test_ide_bus(0x00);
        setup_hle_page_tables(&mut bus);
        bus.write_byte(0x0003_0000, 0x5A);
        bus.write_byte(0x0002_0000, 0x11);
        bus.write_byte(0x0002_2220, 0x22);

        let mut cpu = TestCpu::default();
        cpu.set_ax(0x0580);
        cpu.set_bx(0x0200);
        cpu.set_cx(0x0000);
        cpu.set_dx(0x0001);
        cpu.set_bp(0);
        cpu.set_es(0x2222);
        cpu.set_segment_base_for_test(SegmentRegister::ES, 0x0002_0000);

        run_int1bh(&mut bus, &mut cpu);

        assert_eq!(cpu.ah(), 0x00);
        let sector = bus.ide.read_sector_raw(0, 1).unwrap();
        assert_eq!(sector[0], 0x5A);
    }

    #[test]
    fn set_iret_cf_uses_paged_stack_frame() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_sp(0);
        cpu.set_segment_base_for_test(SegmentRegister::SS, 0x0002_0000);

        write_bus_word(&mut bus, 0x0002_0004, 0x5555);
        write_bus_word(&mut bus, 0x0003_0004, 0x0200);

        bus.set_iret_cf(&cpu, true);

        assert_eq!(read_bus_word(&mut bus, 0x0003_0004), 0x0201);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0004), 0x5555);

        bus.set_iret_cf(&cpu, false);

        assert_eq!(read_bus_word(&mut bus, 0x0003_0004), 0x0200);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0004), 0x5555);
    }

    #[test]
    fn int18h_key_read_rewinds_paged_iret_frame() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_sp(0x0100);
        cpu.set_segment_base_for_test(SegmentRegister::SS, 0x0002_0000);

        write_bus_word(&mut bus, 0x0002_0100, 0xAAAA);
        write_bus_word(&mut bus, 0x0002_0104, 0xBBBB);
        write_bus_word(&mut bus, 0x0003_0100, 0x1234);
        write_bus_word(&mut bus, 0x0003_0104, 0x0000);

        bus.int18h_key_read(&mut cpu);

        assert_eq!(read_bus_word(&mut bus, 0x0003_0100), 0x1232);
        assert_eq!(read_bus_word(&mut bus, 0x0003_0104), 0x0200);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0100), 0xAAAA);
        assert_eq!(read_bus_word(&mut bus, 0x0002_0104), 0xBBBB);
    }

    #[test]
    fn hle_int08h_chains_callback_on_paged_stack() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_sp(0x0100);
        cpu.set_segment_base_for_test(SegmentRegister::SS, 0x0002_0000);

        bus.bios_interval_timer_active = true;
        bus.ram_write_u16(0x058A, 1);
        bus.ram_write_u16(0x001C, 0x2222);
        bus.ram_write_u16(0x001E, 0x3333);

        write_bus_word(&mut bus, 0x0002_00FA, 0xAAAA);
        write_bus_word(&mut bus, 0x0002_00FC, 0xBBBB);
        write_bus_word(&mut bus, 0x0002_00FE, 0xCCCC);
        write_bus_word(&mut bus, 0x0003_0104, 0x0202);

        bus.hle_int08h(&mut cpu);

        assert_eq!(cpu.sp(), 0x00FA);
        assert_eq!(read_bus_word(&mut bus, 0x0003_00FA), 0x2222);
        assert_eq!(read_bus_word(&mut bus, 0x0003_00FC), 0x3333);
        assert_eq!(read_bus_word(&mut bus, 0x0003_00FE), 0x0002);
        assert_eq!(read_bus_word(&mut bus, 0x0002_00FA), 0xAAAA);
        assert_eq!(read_bus_word(&mut bus, 0x0002_00FC), 0xBBBB);
        assert_eq!(read_bus_word(&mut bus, 0x0002_00FE), 0xCCCC);
    }

    #[test]
    fn timer_handlers_request_ir0_mask_change_through_flags() {
        /// FLAGS carry and zero bits that encode the IR0 mask change.
        const CARRY_AND_ZERO: u16 = 0x0041;
        let mut bus = test_bus();
        bus.pic.state.chips[0].imr = 0xA5;
        let mut cpu = TestCpu::default();
        cpu.set_sp(0x7000);
        write_bus_word(&mut bus, 0x7004, 0x0202);

        let mut run = |bus: &mut Pc9801Bus<NoTrace>, ah: u8, vector: u8| {
            cpu.set_flags(0x0202 | CARRY_AND_ZERO);
            cpu.set_ax(u16::from(ah) << 8);
            cpu.set_bx(0x0600);
            cpu.set_cx(5);
            if vector == 0x08 {
                bus.hle_int08h(&mut cpu);
            } else {
                bus.hle_int1ch(&mut cpu);
            }
            cpu.flags()
        };

        assert_eq!(run(&mut bus, 0x00, 0x08) & CARRY_AND_ZERO, 0x0000);
        assert_eq!(run(&mut bus, 0x00, 0x1C) & CARRY_AND_ZERO, 0x0000);
        assert_eq!(run(&mut bus, 0x02, 0x1C) & CARRY_AND_ZERO, 0x0001);
        assert_eq!(run(&mut bus, 0x03, 0x1C) & CARRY_AND_ZERO, 0x0001);
        assert_eq!(run(&mut bus, 0x00, 0x08) & CARRY_AND_ZERO, 0x0001);
        bus.ram_write_u16(0x058A, 1);
        let flags = run(&mut bus, 0x00, 0x08);
        assert_eq!(flags & CARRY_AND_ZERO, 0x0041);
        assert_eq!(flags & !CARRY_AND_ZERO, 0x0202);
        assert_eq!(bus.pic.state.chips[0].imr, 0xA5);
    }

    #[test]
    fn hle_int09h_returns_key_interrupt_vector_in_al() {
        let mut bus = test_bus();
        let mut cpu = TestCpu::default();
        cpu.set_sp(0x7000);
        write_bus_word(&mut bus, 0x7000, 0x1111);
        write_bus_word(&mut bus, 0x7002, 0x2222);
        write_bus_word(&mut bus, 0x7004, 0x0202);

        for (raw_code, expected_ax) in [
            (0x60u8, 0x1206),
            (0x61, 0x1205),
            (0xE0, 0x1200),
            (0xE1, 0x1200),
            (0x1C, 0x1200),
        ] {
            cpu.set_ax(0x1200 | u16::from(raw_code));

            bus.hle_int09h(&mut cpu);

            assert_eq!(cpu.ax(), expected_ax, "raw code {raw_code:02X}");
            assert_eq!(cpu.sp(), 0x7000);
            assert_eq!(read_bus_word(&mut bus, 0x7000), 0x1111);
            assert_eq!(read_bus_word(&mut bus, 0x7002), 0x2222);
            assert_eq!(read_bus_word(&mut bus, 0x7004), 0x0202);
        }
    }

    #[test]
    fn int18h_font_pattern_read_writes_paged_output_buffer() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_ax(0x1400);
        cpu.set_bx(0x2000);
        cpu.set_cx(0x0000);
        cpu.set_dx(0x8000);
        bus.memory.font_write(0x80000, 0xA5);

        for i in 0..18u32 {
            bus.write_byte(0x0002_0000 + i, 0x55);
            bus.write_byte(0x0003_0000 + i, 0x77);
        }

        bus.hle_int18h(&mut cpu);

        assert_eq!(read_bus_word(&mut bus, 0x0003_0000), 0x0102);
        assert_eq!(bus.read_byte(0x0003_0002), 0xA5);
        assert_eq!(bus.read_byte(0x0002_0000), 0x55);
        assert_eq!(bus.read_byte(0x0002_0001), 0x55);
        assert_eq!(bus.read_byte(0x0002_0002), 0x55);
    }

    #[test]
    fn int18h_multi_display_area_reads_paged_entry_table() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();
        cpu.set_ax(0x0F00);
        cpu.set_bx(0x2000);
        cpu.set_cx(0x0000);
        cpu.set_dx(0x0001);

        // Stale data at the linear address so we know the read came from the
        // physical mapping.
        write_bus_word(&mut bus, 0x0002_0000, 0xAAAA);
        write_bus_word(&mut bus, 0x0002_0002, 0xBBBB);

        // Real table at the physical address.
        write_bus_word(&mut bus, 0x0003_0000, 0x0080);
        write_bus_word(&mut bus, 0x0003_0002, 0x0001);

        bus.hle_int18h(&mut cpu);
        bus.apply_bios_port_writes();

        assert_eq!(bus.gdc_master.state.scroll[0].start_address, 0x0040);
        assert_ne!(bus.gdc_master.state.scroll[0].line_count, 0);
    }

    #[test]
    fn int19h_rx_count_reads_paged_buf_base() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();

        // BDA pointer at 0x0556/0x0558 points at linear 0x0002_0000.
        bus.ram_write_u16(0x0556, 0x0000);
        bus.ram_write_u16(0x0558, 0x2000);

        // Mark the buffer as initialized at the physical address (R_FLAG bit 7).
        bus.write_byte(0x0003_0002, 0x80);

        // Stale R_CNT at linear, real R_CNT at physical.
        write_bus_word(&mut bus, 0x0002_000E, 0xAAAA);
        write_bus_word(&mut bus, 0x0003_000E, 0x1234);

        // Mark linear as supervisor flag too so the bug-only path would see 0.
        bus.write_byte(0x0002_0002, 0x00);

        cpu.set_ax(0x0200);
        bus.hle_int19h(&mut cpu);

        assert_eq!(cpu.cx(), 0x1234);
        assert_eq!(cpu.ah(), 0x00);
    }

    #[test]
    fn int0ch_serial_irq_writes_paged_buf_base() {
        let mut bus = test_bus();
        setup_hle_page_tables(&mut bus);
        let mut cpu = TestCpu::default();

        // BDA pointer at 0x0556/0x0558 points at linear 0x0002_0000.
        bus.ram_write_u16(0x0556, 0x0000);
        bus.ram_write_u16(0x0558, 0x2000);

        // Buffer ring config at the physical address. R_HEADP=R_PUTP=0x0014,
        // R_TAILP=0x0024, R_GETP=0x0014, R_CNT=0, R_FLAG=0 (BFULL clear).
        write_bus_word(&mut bus, 0x0003_000A, 0x0014); // R_HEADP
        write_bus_word(&mut bus, 0x0003_000C, 0x0024); // R_TAILP
        write_bus_word(&mut bus, 0x0003_000E, 0x0000); // R_CNT
        write_bus_word(&mut bus, 0x0003_0010, 0x0014); // R_PUTP
        write_bus_word(&mut bus, 0x0003_0012, 0x0014); // R_GETP
        bus.write_byte(0x0003_0002, 0x00); // R_FLAG (no overflow)

        // Stale conflicting data at linear: if the handler reads/writes
        // through the linear path the test will see different values.
        write_bus_word(&mut bus, 0x0002_000E, 0xAAAA);
        bus.write_byte(0x0002_0002, 0xFF);

        bus.hle_int0ch(&mut cpu);

        // R_INT (offset 0x00) should be set with bit 7.
        let r_int = bus.read_byte(0x0003_0000);
        assert_ne!(r_int & 0x80, 0);
        // R_CNT incremented to 1 at the physical address.
        assert_eq!(read_bus_word(&mut bus, 0x0003_000E), 0x0001);
        // Linear address must be untouched.
        assert_eq!(read_bus_word(&mut bus, 0x0002_000E), 0xAAAA);
        assert_eq!(bus.read_byte(0x0002_0002), 0xFF);
    }
}
