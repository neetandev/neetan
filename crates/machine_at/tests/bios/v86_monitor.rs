//! V86 monitor harness with paging. It enters V86 mode with an I/O permission
//! bitmap that traps a set of ports. The #GP handler performs and logs each
//! trapped port write. It holds a write to the address register of DMA channel 2.
//! The write to the page register completes the linear address. The handler
//! translates it through the page table and programs the physical address. The
//! IRQ 6 handler reflects the interrupt to the V86 INT 0Eh handler.

use common::{Bus, Cpu as _, NoTrace};
use machine_at::AtMachine;

use super::{inject_and_run, read_ram_u8, read_ram_u16, write_bytes};

/// CPU cycle budget of one monitor run.
const MONITOR_BUDGET: u64 = 200_000_000;

/// Linear address of the GDT.
const GDT_BASE: u32 = 0x0800;
/// Linear address of the 32-bit TSS.
const TSS_BASE: u32 = 0x0900;
/// TSS limit: the 68h byte TSS and an I/O permission bitmap for ports 0000h-09FFh.
const TSS_LIMIT: u32 = 0x01A8;
/// Offset of the I/O permission bitmap inside the TSS.
const TSS_IOPB_OFFSET: u32 = 0x0068;
/// Linear address of the IDT.
const IDT_BASE: u32 = 0x0E00;
/// Number of IDT gates. The last one is IRQ 6.
const IDT_GATES: u32 = 15;
/// IDT vector of the general protection exception.
const GENERAL_PROTECTION_VECTOR: u32 = 0x0D;
/// IDT vector of IRQ 6 with the master PIC base 08h.
const IRQ6_VECTOR: u32 = 0x0E;
/// Linear address of the GDTR image for LGDT.
const GDTR_IMAGE: u32 = 0x0FF0;
/// Linear address of the IDTR image for LIDT.
const IDTR_IMAGE: u32 = 0x0FF8;
/// Linear address of the handler that halts the machine.
const MONITOR_HANDLERS: u32 = 0x1100;
/// Linear address of the general protection handler.
const MONITOR_GP_HANDLER: u32 = 0x1104;
/// Linear address of the IRQ 6 reflection handler.
const MONITOR_IRQ6_HANDLER: u32 = 0x1200;
/// Linear address of the V86 code, segment 0300h.
const V86_CODE: u32 = 0x3000;
/// Number of logged port writes as a word.
const WRITE_LOG_COUNT: u32 = 0x0610;
/// Port write log: port word and value byte in 4 byte entries.
const WRITE_LOG: u32 = 0x6000;
/// Marker the V86 code writes after the call returned.
const V86_RETURNED: u32 = 0x0650;
/// End of the monitor data block that each run clears.
const MONITOR_DATA_END: u32 = 0x0700;
/// Physical address of the page directory.
const PAGE_DIRECTORY: u32 = 0x8000;
/// Physical address of the page table of the first 4 MB.
const PAGE_TABLE: u32 = 0x9000;
/// Entries of a page table.
const PAGE_TABLE_ENTRIES: u32 = 1024;
/// Page attributes: present, writable and open to the V86 code.
const PAGE_ATTRIBUTES: u32 = 0x007;

/// Real mode entry: opens IRQ 6 only, enters protected mode with paging and
/// IRETDs into V86 mode at 0300:0000 with IOPL=3, IF=0, SS:SP=0000:5000 and the
/// data segments at 0000h.
#[rustfmt::skip]
const MONITOR_ENTRY_CODE: &[u8] = &[
    0xFA,                                           // CLI
    0xB0, 0xBF,                                     // MOV AL, 0xBF
    0xE6, 0x21,                                     // OUT 0x21, AL
    0xB0, 0xFF,                                     // MOV AL, 0xFF
    0xE6, 0xA1,                                     // OUT 0xA1, AL
    0x0F, 0x01, 0x16, 0xF0, 0x0F,                   // LGDT [0x0FF0]
    0x0F, 0x01, 0x1E, 0xF8, 0x0F,                   // LIDT [0x0FF8]
    0x66, 0xB8, 0x00, 0x80, 0x00, 0x00,             // MOV EAX, 0x00008000
    0x0F, 0x22, 0xD8,                               // MOV CR3, EAX
    0x0F, 0x20, 0xC0,                               // MOV EAX, CR0
    0x66, 0x0D, 0x01, 0x00, 0x00, 0x80,             // OR EAX, 0x80000001
    0x0F, 0x22, 0xC0,                               // MOV CR0, EAX
    0x66, 0xEA, 0x30, 0x10, 0x00, 0x00, 0x08, 0x00, // JMP DWORD 0x08:0x1030
    0x66, 0xB8, 0x10, 0x00,                         // protected: MOV AX, 0x10
    0x8E, 0xD8,                                     // MOV DS, AX
    0x8E, 0xC0,                                     // MOV ES, AX
    0x8E, 0xD0,                                     // MOV SS, AX
    0xBC, 0x00, 0x70, 0x00, 0x00,                   // MOV ESP, 0x7000
    0x66, 0xB8, 0x18, 0x00,                         // MOV AX, 0x18
    0x0F, 0x00, 0xD8,                               // LTR AX
    0x6A, 0x00,                                     // PUSH DWORD 0
    0x6A, 0x00,                                     // PUSH DWORD 0
    0x6A, 0x00,                                     // PUSH DWORD 0
    0x6A, 0x00,                                     // PUSH DWORD 0
    0x6A, 0x00,                                     // PUSH DWORD 0
    0x68, 0x00, 0x50, 0x00, 0x00,                   // PUSH DWORD 0x5000
    0x68, 0x02, 0x30, 0x02, 0x00,                   // PUSH DWORD 0x00023002
    0x68, 0x00, 0x03, 0x00, 0x00,                   // PUSH DWORD 0x0300
    0x6A, 0x00,                                     // PUSH DWORD 0
    0xCF,                                           // IRETD
];

/// Monitor handlers. Every exception halts. The #GP handler takes `OUT imm8,AL`
/// and `OUT DX,AL`. Any other #GP, the HLT at the end of the V86 code included,
/// halts.
#[rustfmt::skip]
const MONITOR_HANDLER_CODE: &[u8] = &[
    0xFA,                                           // stop: CLI
    0xF4,                                           // HLT
    0xEB, 0xFC,                                     // JMP stop
    0x50,                                           // gp: PUSH EAX
    0x53,                                           // PUSH EBX
    0x51,                                           // PUSH ECX
    0x52,                                           // PUSH EDX
    0x66, 0xB8, 0x10, 0x00,                         // MOV AX, 0x10
    0x8E, 0xD8,                                     // MOV DS, AX
    0x0F, 0xB7, 0x5C, 0x24, 0x18,                   // MOVZX EBX, WORD [ESP+0x18]
    0xC1, 0xE3, 0x04,                               // SHL EBX, 4
    0x03, 0x5C, 0x24, 0x14,                         // ADD EBX, [ESP+0x14]
    0xB1, 0x01,                                     // MOV CL, 1
    0x0F, 0xB7, 0x14, 0x24,                         // MOVZX EDX, WORD [ESP]
    0x80, 0x3B, 0xEE,                               // CMP BYTE [EBX], 0xEE
    0x74, 0x0B,                                     // JE output
    0xB1, 0x02,                                     // MOV CL, 2
    0x0F, 0xB6, 0x53, 0x01,                         // MOVZX EDX, BYTE [EBX+1]
    0x80, 0x3B, 0xE6,                               // CMP BYTE [EBX], 0xE6
    0x75, 0xD0,                                     // JNE stop
    0x8B, 0x44, 0x24, 0x0C,                         // output: MOV EAX, [ESP+0x0C]
    0x66, 0x83, 0xFA, 0x04,                         // CMP DX, 0x04
    0x74, 0x0A,                                     // JE hold
    0x66, 0x81, 0xFA, 0x81, 0x00,                   // CMP DX, 0x81
    0x74, 0x16,                                     // JE translate
    0xEE,                                           // OUT DX, AL
    0xEB, 0x45,                                     // JMP log
    0x8A, 0x25, 0x21, 0x06, 0x00, 0x00,             // hold: MOV AH, [0x0621]
    0x88, 0x25, 0x20, 0x06, 0x00, 0x00,             // MOV [0x0620], AH
    0xA2, 0x21, 0x06, 0x00, 0x00,                   // MOV [0x0621], AL
    0xEB, 0x32,                                     // JMP log
    0x50,                                           // translate: PUSH EAX
    0xA2, 0x22, 0x06, 0x00, 0x00,                   // MOV [0x0622], AL
    0x8B, 0x1D, 0x20, 0x06, 0x00, 0x00,             // MOV EBX, [0x0620]
    0x89, 0xD8,                                     // MOV EAX, EBX
    0xC1, 0xE8, 0x0C,                               // SHR EAX, 12
    0x8B, 0x04, 0x85, 0x00, 0x90, 0x00, 0x00,       // MOV EAX, [EAX*4+0x9000]
    0x25, 0x00, 0xF0, 0xFF, 0xFF,                   // AND EAX, 0xFFFFF000
    0x81, 0xE3, 0xFF, 0x0F, 0x00, 0x00,             // AND EBX, 0x00000FFF
    0x09, 0xD8,                                     // OR EAX, EBX
    0xE6, 0x04,                                     // OUT 0x04, AL
    0xC1, 0xE8, 0x08,                               // SHR EAX, 8
    0xE6, 0x04,                                     // OUT 0x04, AL
    0xC1, 0xE8, 0x08,                               // SHR EAX, 8
    0xE6, 0x81,                                     // OUT 0x81, AL
    0x58,                                           // POP EAX
    0x0F, 0xB7, 0x1D, 0x10, 0x06, 0x00, 0x00,       // log: MOVZX EBX, WORD [0x0610]
    0x66, 0x89, 0x14, 0x9D, 0x00, 0x60, 0x00, 0x00, // MOV [EBX*4+0x6000], DX
    0x88, 0x04, 0x9D, 0x02, 0x60, 0x00, 0x00,       // MOV [EBX*4+0x6002], AL
    0x66, 0xFF, 0x05, 0x10, 0x06, 0x00, 0x00,       // INC WORD [0x0610]
    0x0F, 0xB6, 0xC9,                               // MOVZX ECX, CL
    0x01, 0x4C, 0x24, 0x14,                         // ADD [ESP+0x14], ECX
    0x5A,                                           // POP EDX
    0x59,                                           // POP ECX
    0x5B,                                           // POP EBX
    0x58,                                           // POP EAX
    0x83, 0xC4, 0x04,                               // ADD ESP, 4
    0xCF,                                           // IRETD
];

/// IRQ 6 handler. It pushes FLAGS, CS and IP on the V86 stack, clears IF and TF
/// and IRETDs into the handler of IVT vector 0Eh.
#[rustfmt::skip]
const MONITOR_IRQ6_HANDLER_CODE: &[u8] = &[
    0x50,                                           // PUSH EAX
    0x53,                                           // PUSH EBX
    0x52,                                           // PUSH EDX
    0x66, 0xB8, 0x10, 0x00,                         // MOV AX, 0x10
    0x8E, 0xD8,                                     // MOV DS, AX
    0x0F, 0xB7, 0x5C, 0x24, 0x1C,                   // MOVZX EBX, WORD [ESP+0x1C]
    0xC1, 0xE3, 0x04,                               // SHL EBX, 4
    0x0F, 0xB7, 0x54, 0x24, 0x18,                   // MOVZX EDX, WORD [ESP+0x18]
    0x83, 0xEA, 0x06,                               // SUB EDX, 6
    0x89, 0x54, 0x24, 0x18,                         // MOV [ESP+0x18], EDX
    0x01, 0xD3,                                     // ADD EBX, EDX
    0x66, 0x8B, 0x44, 0x24, 0x0C,                   // MOV AX, [ESP+0x0C]
    0x66, 0x89, 0x03,                               // MOV [EBX], AX
    0x66, 0x8B, 0x44, 0x24, 0x10,                   // MOV AX, [ESP+0x10]
    0x66, 0x89, 0x43, 0x02,                         // MOV [EBX+2], AX
    0x66, 0x8B, 0x44, 0x24, 0x14,                   // MOV AX, [ESP+0x14]
    0x66, 0x89, 0x43, 0x04,                         // MOV [EBX+4], AX
    0x0F, 0xB7, 0x05, 0x38, 0x00, 0x00, 0x00,       // MOVZX EAX, WORD [0x0038]
    0x89, 0x44, 0x24, 0x0C,                         // MOV [ESP+0x0C], EAX
    0x0F, 0xB7, 0x05, 0x3A, 0x00, 0x00, 0x00,       // MOVZX EAX, WORD [0x003A]
    0x89, 0x44, 0x24, 0x10,                         // MOV [ESP+0x10], EAX
    0x81, 0x64, 0x24, 0x14, 0xFF, 0xFC, 0xFF, 0xFF, // AND DWORD [ESP+0x14], 0xFFFFFCFF
    0x5A,                                           // POP EDX
    0x5B,                                           // POP EBX
    0x58,                                           // POP EAX
    0xCF,                                           // IRETD
];

/// Machine code for the end of the V86 code: writes the return marker and halts.
#[rustfmt::skip]
const V86_END_CODE: &[u8] = &[
    0xC6, 0x06, 0x50, 0x06, 0x77,                   // MOV BYTE [0x0650], 0x77
    0xF4,                                           // HLT
];

/// Writes the GDT, the TSS with an I/O permission bitmap that traps
/// `trapped_ports`, the IDT and the descriptor table register images.
fn write_monitor_tables(machine: &mut AtMachine<NoTrace>, trapped_ports: &[u16]) {
    let gdt: [u64; 4] = [
        0,
        0x00CF_9A00_0000_FFFF,
        0x00CF_9200_0000_FFFF,
        0x0000_8900_0000_0000 | (u64::from(TSS_BASE) << 16) | u64::from(TSS_LIMIT),
    ];
    for (index, entry) in gdt.iter().enumerate() {
        write_bytes(machine, GDT_BASE + index as u32 * 8, &entry.to_le_bytes());
    }

    let mut tss = [0u8; TSS_LIMIT as usize + 1];
    tss[0x04..0x08].copy_from_slice(&0x7000u32.to_le_bytes());
    tss[0x08..0x0A].copy_from_slice(&0x0010u16.to_le_bytes());
    tss[0x66..0x68].copy_from_slice(&(TSS_IOPB_OFFSET as u16).to_le_bytes());
    for &port in trapped_ports {
        tss[TSS_IOPB_OFFSET as usize + usize::from(port / 8)] |= 1 << (port % 8);
    }
    tss[TSS_LIMIT as usize] = 0xFF;
    write_bytes(machine, TSS_BASE, &tss);

    for vector in 0..IDT_GATES {
        let handler = match vector {
            GENERAL_PROTECTION_VECTOR => MONITOR_GP_HANDLER,
            IRQ6_VECTOR => MONITOR_IRQ6_HANDLER,
            _ => MONITOR_HANDLERS,
        };
        let mut gate = [0u8; 8];
        gate[0..2].copy_from_slice(&(handler as u16).to_le_bytes());
        gate[2..4].copy_from_slice(&0x0008u16.to_le_bytes());
        gate[5] = 0x8E;
        write_bytes(machine, IDT_BASE + vector * 8, &gate);
    }

    let gdt_limit = gdt.len() as u16 * 8 - 1;
    write_bytes(machine, GDTR_IMAGE, &gdt_limit.to_le_bytes());
    write_bytes(machine, GDTR_IMAGE + 2, &GDT_BASE.to_le_bytes());
    let idt_limit = IDT_GATES as u16 * 8 - 1;
    write_bytes(machine, IDTR_IMAGE, &idt_limit.to_le_bytes());
    write_bytes(machine, IDTR_IMAGE + 2, &IDT_BASE.to_le_bytes());
}

/// Maps the first 4 MB to the same physical addresses, except the pages of
/// `mapped_pages`: linear address and physical address.
fn write_page_tables(machine: &mut AtMachine<NoTrace>, mapped_pages: &[(u32, u32)]) {
    let directory_entry = PAGE_TABLE | PAGE_ATTRIBUTES;
    write_bytes(machine, PAGE_DIRECTORY, &directory_entry.to_le_bytes());
    for index in 0..PAGE_TABLE_ENTRIES {
        let linear = index << 12;
        let physical = mapped_pages
            .iter()
            .find(|&&(mapped, _)| mapped == linear)
            .map_or(linear, |&(_, physical)| physical);
        let entry = physical | PAGE_ATTRIBUTES;
        write_bytes(machine, PAGE_TABLE + index * 4, &entry.to_le_bytes());
    }
}

/// Runs `v86_code` under the monitor and returns the port and the value of each
/// trapped write. `mapped_pages` holds the linear and the physical address of
/// the pages that differ.
pub(super) fn run_under_v86_monitor(
    machine: &mut AtMachine<NoTrace>,
    v86_code: &[u8],
    trapped_ports: &[u16],
    mapped_pages: &[(u32, u32)],
) -> Vec<(u16, u8)> {
    for address in WRITE_LOG_COUNT..MONITOR_DATA_END {
        machine.bus.write_byte(address, 0);
    }
    write_monitor_tables(machine, trapped_ports);
    write_page_tables(machine, mapped_pages);
    write_bytes(machine, MONITOR_HANDLERS, MONITOR_HANDLER_CODE);
    write_bytes(machine, MONITOR_IRQ6_HANDLER, MONITOR_IRQ6_HANDLER_CODE);
    write_bytes(machine, V86_CODE, &[v86_code, V86_END_CODE].concat());
    inject_and_run(machine, MONITOR_ENTRY_CODE, &[], MONITOR_BUDGET);

    assert!(machine.cpu.halted(), "the monitor did not halt");
    assert_eq!(
        read_ram_u8(machine, V86_RETURNED),
        0x77,
        "the V86 call did not return"
    );
    (0..u32::from(read_ram_u16(machine, WRITE_LOG_COUNT)))
        .map(|index| {
            let entry = WRITE_LOG + index * 4;
            (
                read_ram_u16(machine, entry),
                read_ram_u8(machine, entry + 2),
            )
        })
        .collect()
}
