; fdd_640k.asm - 640KB FDD HLE ROM stub for Neetan
;
; Assembles to a 4096-byte expansion ROM image mapped at physical 0xD6000.
; This is a PC-9801-09-style BIOS extension for early F-class machines: the ROM
; participates in the expansion scan of the system BIOS, offers a boot entry,
; and registers itself in the DISK_XROM table for the floppy device types.
; The INT 1Bh handler of the system BIOS then routes their calls to entry 8.
; Each call runs in steps on the FDC. Rust decides the steps through trap port
; 0x07ED, and the interpreter of the include file runs them as guest code.
;
; Build: nasm -f bin -o fdd_640k.rom fdd_640k.asm

[bits 16]
[cpu 8086]
[org 0x0000]

TRAP_PORT               equ 0x07ED

; Trap values. crates/device/src/fdd640k_hle.rs holds the same values.
FLOPPY_STEP_TRAP        equ 0x01    ; Next step of a running floppy call
INT_12H_TRAP            equ 0x12    ; Interrupt of the 640 KB FDC
INT_13H_TRAP            equ 0x13    ; Interrupt of the 1 MB FDC

FLOPPY_TABLE_BASE       equ 0x0000

; Interrupt vectors of the FDCs and their bits in the slave PIC IMR.
INT_12H_VECTOR          equ 0x0048
INT_13H_VECTOR          equ 0x004C
SLAVE_PIC_IMR           equ 0x0A
SLAVE_PIC_OPEN_FDCS     equ 0xF3

; FDC ports and commands.
FDC_1M_STATUS           equ 0x90
FDC_1M_CONTROL          equ 0x94
FDC_640K_STATUS         equ 0xC8
FDC_640K_CONTROL        equ 0xCC
FDC_CONTROL_DMA_MOTOR   equ 0x18
FDC_CONTROL_MOTOR       equ 0x08
FDC_SPECIFY             equ 0x03

; SPECIFY timing of the drives: SRT and HUT, then HLT.
TIMING_1M               equ 0xBA32
TIMING_640K             equ 0xE618

; Work area.
F2HD_MODE               equ 0x0493
DISK_EQUIPMENT          equ 0x055C
FLOPPY_FLAGS            equ 0x055E
F2DD_MODE               equ 0x05CA
MOTOR_COUNTER_RELOAD    equ 0x05CB
F2DD_POINTER            equ 0x05CC
MOTOR_COUNTER_640K      equ 0x05D7
F2HD_POINTER            equ 0x05F8
MOTOR_COUNTER_START     equ 0x96
ALL_MODES               equ 0xFF
BUILT_IN_UNITS          equ 0x3003

; Bit 7 of the control ports resets the FDC.
FDC_CONTROL_RESET       equ 0x80

; Segment and size of the IPL on an FM and on an MFM track.
IPL_SEGMENT_FM          equ 0x1FE0
IPL_SIZE_FM             equ 0x0200
IPL_SEGMENT_MFM         equ 0x1FC0
IPL_SIZE_MFM            equ 0x0400
IPL_RECORD              equ 0x0001

; INT 1Bh commands. Bit 6 of AH selects MFM, bit 5 turns the retries off.
FDD_SENSE               equ 0x04
FDD_RECALIBRATE         equ 0x27
FDD_READ_ID_FM          equ 0x2A
FDD_READ_ID_MFM         equ 0x6A
FDD_READ_FM             equ 0x06
FDD_READ_MFM            equ 0x46

; Device type and unit of the disk that booted.
BOOT_DEVICE             equ 0x0584

; Far pointer that the ROM BIOS uses for its calls of expansion ROMs.
XROM_POINTER            equ 0x04AC

; First boot number of the ROM BIOS without a boot device in the memory switch.
FIRST_BOOT_NUMBER       equ 0x01

; Boot device numbers of the floppy drives in the memory switch.
BOOT_NUMBER_640K        equ 0x02
BOOT_NUMBER_1M          equ 0x04

FDD_1M_DEVICE_BASE      equ 0x90
FDD_640K_DEVICE_BASE    equ 0x70
FDD_UNITS               equ 4

; DISK_XROM entries: the segment high byte of the extended disk BIOS for one
; device type (DA/UA high nibble).
DISK_XROM_DEVICE_5X     equ 0x04B5
DISK_XROM_DEVICE_7X     equ 0x04B7
DISK_XROM_DEVICE_9X     equ 0x04B9

; --- Expansion ROM entry point vector table (offsets 0x00-0x2F) ---

; Entry 0 (offset 0x00): Unused.
    retf
    nop
    nop

; Entry 1 (offset 0x03): Unused.
    retf
    nop
    nop

; Entry 2 (offset 0x06): Unused.
    retf
    nop
    nop

; Expansion ROM signature (offset 0x09).
    db 0x55, 0xAA
    db 0x02

; Entry 4 (offset 0x0C): ROM init callback.
    db 0xE9
    dw init_rom - ($ + 2)

; Entry 5 (offset 0x0F): Vector and work-area setup.
    db 0xE9
    dw setup_vectors - ($ + 2)

; Entry 6 (offset 0x12): Unused.
    retf
    nop
    nop

; Entry 7 (offset 0x15): Boot from 640KB FDD.
    db 0xE9
    dw boot_fdd - ($ + 2)

; Entry 8 (offset 0x18): INT 1Bh disk BIOS handler.
    db 0xE9
    dw floppy_call_run - ($ + 2)

; Entries 9-15 (offsets 0x1B-0x2F): Unused.
    retf
    nop
    nop
    retf
    nop
    nop
    retf
    nop
    nop
    retf
    nop
    nop
    retf
    nop
    nop
    retf
    nop
    nop
    retf
    nop
    nop

; --- Format tables ---
;
; Four near pointers, one for each unit, locate a table. An entry holds the last
; sector and the gap 3 of a transfer, then the sector count and the gap 3 of a
; format. Each size code has an MFM and an FM entry.

format_tables_640k:                 ; Offset 0x30
    times 4 dw .table
.table:
    db 0x00, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x1B
    db 0x10, 0x0E, 0x10, 0x33, 0x09, 0x0E, 0x09, 0x2A
    db 0x09, 0x2A, 0x09, 0x50, 0x05, 0x1B, 0x05, 0x3A
    db 0x05, 0x35, 0x05, 0x74, 0x00, 0x00, 0x00, 0x00

format_tables_1m:                   ; Offset 0x58
    times 4 dw .table
.table:
    db 0x00, 0x00, 0x00, 0x00, 0x1A, 0x07, 0x1A, 0x1B
    db 0x1A, 0x0E, 0x1A, 0x36, 0x0F, 0x0E, 0x0F, 0x2A
    db 0x0F, 0x1B, 0x0F, 0x54, 0x08, 0x1B, 0x08, 0x3A
    db 0x08, 0x35, 0x08, 0x74, 0x00, 0x00, 0x00, 0x00

; Offsets of the FDC interrupt handlers for the initialization of the HLE.
interrupt_handlers:                 ; Offset 0x80
    dw int_12h_handler
    dw int_13h_handler

; --- INT 1Bh floppy calls ---

%include "../bios/floppy_script.inc"

; --- FDC interrupt handlers ---

; Traps with the value %1. The HLE handler restores AX and DX.
%macro hle_trap 1
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, %1
    out  dx, al
%endmacro

int_12h_handler:
    hle_trap INT_12H_TRAP
    jmp  slave_eoi_iret

int_13h_handler:
    hle_trap INT_13H_TRAP
    jmp  slave_eoi_iret

%include "../bios/slave_eoi.inc"

; --- Initialization ---

init_rom:
    mov byte [bx], 0xD9
    retf

; Registers the ROM and installs the interrupt handlers and the work area of
; both FDCs. The disks already spin at full speed.
setup_vectors:
    mov ax, cs
    mov [DISK_XROM_DEVICE_5X], ah
    mov [DISK_XROM_DEVICE_7X], ah
    mov [DISK_XROM_DEVICE_9X], ah
    cli
    mov word [INT_12H_VECTOR], int_12h_handler
    mov [INT_12H_VECTOR + 2], ax
    mov word [INT_13H_VECTOR], int_13h_handler
    mov [INT_13H_VECTOR + 2], ax
    sti
    mov word [F2DD_POINTER], format_tables_640k
    mov [F2DD_POINTER + 2], ax
    mov word [F2HD_POINTER], format_tables_1m
    mov [F2HD_POINTER + 2], ax
    mov word [FLOPPY_FLAGS], 0x0000
    or word [DISK_EQUIPMENT], BUILT_IN_UNITS
    mov byte [F2HD_MODE], ALL_MODES
    mov al, MOTOR_COUNTER_START
    mov [MOTOR_COUNTER_640K], al
    mov [MOTOR_COUNTER_RELOAD], al
    mov byte [F2DD_MODE], ALL_MODES

    mov al, FDC_CONTROL_RESET | FDC_CONTROL_DMA_MOTOR
    out FDC_1M_CONTROL, al
    out FDC_640K_CONTROL, al
    mov al, FDC_CONTROL_DMA_MOTOR
    out FDC_1M_CONTROL, al
    mov al, FDC_CONTROL_MOTOR
    out FDC_640K_CONTROL, al
    mov dx, FDC_1M_STATUS
    mov bx, TIMING_1M
    call specify_timing
    mov dx, FDC_640K_STATUS
    mov bx, TIMING_640K
    call specify_timing

    cli
    in al, SLAVE_PIC_IMR
    and al, SLAVE_PIC_OPEN_FDCS
    out SLAVE_PIC_IMR, al
    sti
    retf

; Sets the timing BX of the FDC whose MSR port is in DX.
specify_timing:
    mov ah, FDC_SPECIFY
    call write_fdc_byte
    mov ah, bh
    call write_fdc_byte
    mov ah, bl

; Writes AH to the FDC whose MSR port is in DX when the FDC takes a byte.
write_fdc_byte:
    xor cx, cx
.poll:
    in al, dx
    and al, FDC_STATUS_TRANSFER
    cmp al, FDC_STATUS_TAKES_BYTE
    loopne .poll
    jne .done
    mov al, ah
    inc dx
    inc dx
    out dx, al
    dec dx
    dec dx
.done:
    ret

; --- Boot ---

; Boots from the first unit with an IPL. The ROM BIOS counts the boot number in
; AL from 1 to 15 with AH = 0. A boot device in the memory switch gives one call
; with its number in AL and AH. The first number and a selected floppy drive try
; every unit once, first as a 1 MB and then as a 640 KB drive. The carry flag
; reports that no disk booted.
boot_fdd:
    cmp al, FIRST_BOOT_NUMBER
    je .scan
    cmp al, ah
    jne .skip
    cmp al, BOOT_NUMBER_640K
    je .scan
    cmp al, BOOT_NUMBER_1M
    je .scan
.skip:
    stc
    retf
.scan:
    push word [XROM_POINTER]
    push word [XROM_POINTER + 2]
    mov al, FDD_1M_DEVICE_BASE
.next_device:
    push ax
    call boot_device
    pop ax
    jnc .end
    xor al, FDD_1M_DEVICE_BASE ^ FDD_640K_DEVICE_BASE
    jns .next_device                ; Bit 7 is clear for a 640 KB device
    inc ax
    cmp al, FDD_1M_DEVICE_BASE + FDD_UNITS
    jne .next_device
    stc
.end:
    pop word [XROM_POINTER + 2]
    pop word [XROM_POINTER]
    retf

; Boots from the device type and unit in AL. The sense finds an empty drive.
; READ ID finds the recording mode and the size code (CH) of track 0.
boot_device:
    mov ah, FDD_SENSE
    int 0x1B
    jc .end
    mov ah, FDD_RECALIBRATE
    int 0x1B
    jc .end
    mov si, ipl_formats
.next_format:
    mov bx, [cs:si]                 ; BL = READ ID, BH = read
    xor dx, dx
    mov ah, bl
    int 0x1B
    mov ah, bh
    jnc .load
    add si, ipl_formats.second - ipl_formats
    cmp si, ipl_formats.end
    jne .next_format
    stc
    ret
.load:
    mov es, [cs:si + 2]
    mov bx, [cs:si + 4]
    mov dx, IPL_RECORD
    xor cl, cl
    xor bp, bp
    int 0x1B
    jc .end
    mov [BOOT_DEVICE], al
    push cs                         ; Return address of the IPL
    call .enter_ipl
    clc
.end:
    ret
.enter_ipl:
    push es
    push bp
    retf

; Commands, segment and size of the IPL for each recording mode.
ipl_formats:
    db FDD_READ_ID_FM, FDD_READ_FM
    dw IPL_SEGMENT_FM, IPL_SIZE_FM
.second:
    db FDD_READ_ID_MFM, FDD_READ_MFM
    dw IPL_SEGMENT_MFM, IPL_SIZE_MFM
.end:

    times 4096 - ($ - $$) db 0xFF
