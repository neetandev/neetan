; fdd_640k.asm - 640KB FDD HLE ROM stub for Neetan
;
; Assembles to a 4096-byte expansion ROM image mapped at physical 0xD6000.
; This is a PC-9801-09-style BIOS extension shim for early F-class machines:
; the ROM participates in the host BIOS expansion scan, offers a boot entry,
; and registers itself in the DISK_XROM table for the floppy device types.
; The INT 1Bh handler of the host BIOS then routes their calls to entry 8,
; which hands them to Rust through trap port 0x07ED.
;
; Build: nasm -f bin -o fdd_640k.rom fdd_640k.asm

[bits 16]
[cpu 8086]
[org 0x0000]

TRAP_PORT               equ 0x07ED
MASTER_PIC_CMD          equ 0x00
SLAVE_PIC_CMD           equ 0x08

; Load segment and size of the IPL on an FM and on an MFM track.
IPL_SEGMENT_FM          equ 0x1FE0
IPL_SIZE_FM             equ 0x0200
IPL_SEGMENT_MFM         equ 0x1FC0
IPL_SIZE_MFM            equ 0x0400

; INT 1Bh commands. Bit 6 of AH selects MFM, bit 5 turns the retries off.
FDD_RECALIBRATE         equ 0x27
FDD_READ_ID_FM          equ 0x2A
FDD_READ_ID_MFM         equ 0x6A
FDD_READ_FM             equ 0x06
FDD_READ_MFM            equ 0x46

; Far pointer to the loaded IPL.
IPL_ENTRY               equ 0x04AC

FDD_1M_DEVICE_BASE      equ 0x90
FDD_640K_DEVICE_BASE    equ 0x70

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
    jmp short init_rom
    nop

; Entry 5 (offset 0x0F): Vector and work-area setup.
    jmp short setup_vectors
    nop

; Entry 6 (offset 0x12): Unused.
    retf
    nop
    nop

; Entry 7 (offset 0x15): Boot from 640KB FDD.
    db 0xE9
    dw boot_fdd - ($ + 2)

; Entry 8 (offset 0x18): INT 1Bh disk BIOS handler.
    jmp short int1b_dispatch_handler
    nop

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

int1b_dispatch_handler:
    mov dx, TRAP_PORT
    out dx, al
    pop ax
    pop bx
    pop cx
    pop dx
    pop bp
    pop es
    pop di
    pop si
    pop ds
    iret

init_rom:
    mov byte [bx], 0xD9
    retf

setup_vectors:
    mov ax, cs
    mov [DISK_XROM_DEVICE_5X], ah
    mov [DISK_XROM_DEVICE_7X], ah
    mov [DISK_XROM_DEVICE_9X], ah
    mov word [0x0048], irq_handler
    mov [0x004A], ax
    or byte [0x0480], 0x08
    or byte [0x055C], 0x03
    or byte [0x055D], 0x30
    mov byte [0x0494], 0xC0
    mov byte [0x05CA], 0xFF
    mov word [0x05CC], format_table
    mov [0x05CE], ax
    retf

boot_fdd:
    mov bl, al
    and bl, 0x03
    jz .try_boot
    push bx
    xor bl, bl
    call boot_fdd_unit
    pop bx
    jnc .booted
.try_boot:
    call boot_fdd_unit
.booted:
    retf

boot_fdd_unit:
    push bx
    mov bh, FDD_1M_DEVICE_BASE
    call boot_fdd_unit_with_base
    pop bx
    jnc .booted
    mov bh, FDD_640K_DEVICE_BASE
    call boot_fdd_unit_with_base
    ret
.booted:
    clc
    ret

; Boots from the unit in BL with the device type in BH. READ ID finds the
; recording mode and the size code (CH) of track 0.
boot_fdd_unit_with_base:
    or bl, bh
    mov al, bl
    mov ah, FDD_RECALIBRATE
    int 0x1B
    mov dh, 0x00
    mov ah, FDD_READ_ID_FM
    int 0x1B
    jc .read_id_mfm
    mov bx, IPL_SIZE_FM
    mov si, IPL_SEGMENT_FM
    mov ah, FDD_READ_FM
    jmp short .load_ipl
.read_id_mfm:
    mov dh, 0x00
    mov ah, FDD_READ_ID_MFM
    int 0x1B
    jc .not_present
    mov bx, IPL_SIZE_MFM
    mov si, IPL_SEGMENT_MFM
    mov ah, FDD_READ_MFM
.load_ipl:
    mov cl, 0x00
    mov dx, 0x0001
    mov es, si
    xor bp, bp
    int 0x1B
    jc .not_present
    mov [0x0584], al
    mov [IPL_ENTRY], bp
    mov [IPL_ENTRY + 2], es
    call far [IPL_ENTRY]
    clc
    ret
.not_present:
    stc
    ret

irq_handler:
    push ax
    mov al, 0x20
    out SLAVE_PIC_CMD, al
    out MASTER_PIC_CMD, al
    pop ax
    iret

format_table:
    db 0, 0, 1, 1
    db 0, 0, 2, 1
    db 0, 0, 3, 1
    db 0, 0, 4, 1
    db 0, 0, 5, 1
    db 0, 0, 6, 1
    db 0, 0, 7, 1
    db 0, 0, 8, 1
    db 0, 0, 9, 1
    db 0, 0, 10, 1
    db 0, 0, 11, 1
    db 0, 0, 12, 1
    db 0, 0, 13, 1
    db 0, 0, 14, 1
    db 0, 0, 15, 1
    db 0, 0, 16, 1

    times 4096 - ($ - $$) db 0xFF
