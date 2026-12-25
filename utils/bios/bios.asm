; bios.asm - PC-98 BIOS HLE ROM stub for Neetan
;
; Assembles to the 96 KiB ROM image mapped at physical E8000h-FFFFFh. It holds
; the HLE stubs of the BIOS interrupt handlers. Each stub saves AX and DX on the
; stack (the trap sequence clobbers them) and writes a single vector number byte
; to the emulator trap port 07F0h. The emulator yields on the OUT, restores AX
; and DX from the stack, reads and writes the CPU registers directly through the
; Cpu trait and resumes the CPU. A plain stub then IRETs. Other stubs jump to a
; tail that finishes the handler with guest I/O instructions and IRETs. The BIOS
; logic is Rust code in crates/machine_98/src/bus/bios.rs.
;
; Build: make (assembles bios.rom and builds fonts/font.rom from fonts/*.bit)

[bits 16]
[cpu 186]
[org 0x0000]

; --- Constants ---

TRAP_PORT       equ 0x07F0      ; BIOS HLE trap port
BIOS_SEG        equ 0xE800      ; ROM segment base (0xE800:0000 = physical 0xE8000)
BIOS_CODE_SEG   equ 0xFD80      ; BIOS code segment (0xFD80:0000 = physical 0xFD800)
BIOS_BASE_OFF   equ 0x15800     ; Offset within ROM where BIOS code starts (physical 0xFD800)

; Pseudo-vector IDs for non-interrupt HLE entry points (>= 0xF0).
VEC_ITF_ENTRY   equ 0xF0        ; ITF phase: hardware init, then bank switch to BIOS
VEC_BIOS_INIT   equ 0xF1        ; BIOS init: memory clear, vector setup, BDA, boot
VEC_BOOTSTRAP   equ 0xF2        ; Bootstrap: load and execute boot sector
VEC_N88_BASIC   equ 0xF3        ; N88-BASIC ROM entry was invoked
VEC_FLOPPY_STEP equ 0xF4        ; Next step of a running INT 1Bh floppy call

; Boot entry constants.
IPL_SEG         equ 0x1FC0      ; Segment the bootstrap loads the IPL to
IPL_STACK_SEG   equ 0x0030      ; Stack segment of the IPL call
IPL_STACK_TOP   equ 0x00EA      ; Stack pointer before the far call to the IPL
TEXT_VRAM_SEG   equ 0xA000      ; Text VRAM character plane
TEXT_COLUMNS    equ 80          ; Text cells in one row
SYSTEM_DISK_ROW equ 12          ; Text row of the system disk message
SYSTEM_DISK_COLUMN equ 22       ; Text column of the system disk message

; Floppy call constants. The Rust side holds the same values in
; crates/machine_98/src/bus/bios/floppy_script.rs.
FLOPPY_SCRIPT_BYTES     equ 16      ; Script area: eight words
FLOPPY_STATE_BYTES      equ 4       ; Call state below the saved registers
FLOPPY_STATE_INPUT      equ 2       ; State byte: result or input register byte
FLOPPY_STATE_INTERFACE  equ 3       ; State byte: MSR port, bit 0 = timeout
FLOPPY_PORT_OPERATION   equ 0x10    ; First operation that writes a port
FLOPPY_INTERRUPT_FLAGS  equ 0x055E  ; Work area word with the FDC interrupt flags
FDC_INPUT_REGISTER      equ 0x04    ; Port bit from the MSR to the input register
FDC_STATUS_BUSY         equ 0x10    ; MSR: command in progress
FDC_STATUS_TRANSFER     equ 0xC0    ; MSR: RQM and DIO
FDC_STATUS_TAKES_BYTE   equ 0x80    ; MSR: RQM set, DIO clear
SLAVE_PIC_MASK_PORT     equ 0x0A    ; Slave PIC IMR

; --- HLE interrupt stub macros ---
;
; Each stub saves AX/DX (clobbered by the trap OUT) and writes the vector number
; to the trap port. hle_stub then IRETs. hle_stub_tail jumps to a tail. The Rust HLE handler restores the original AX/DX
; from the stack before processing, then reads/writes CPU registers directly.

%macro hle_stub 1               ; %1 = vector number
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, %1
    out  dx, al
    iret
%endmacro

; Variant of the absolute disk interrupts. MS-DOS ends INT 25h and INT 26h with
; a far return: the flags of the caller stay on the stack, the CPU flags hold
; the result and interrupts are enabled. The trap runs in an IRET frame of its
; own, and its IRET loads the result flags.
%macro hle_stub_far_return 1    ; %1 = vector number
    sti
    pushf
    push cs
    call %%trap
    retf
%%trap:
    hle_stub %1
%endmacro

; Variant that jumps to a tail (%2) after the HLE trap. The tail finishes the
; handler with guest I/O instructions and IRETs. The HLE handler has restored
; AX/DX. SS:SP holds the frame that the tail expects, and the IRET frame follows it.
%macro hle_stub_tail 2          ; %1 = vector number, %2 = tail label
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, %1
    out  dx, al
    jmp  %2
%endmacro

%macro hle_entry_halt 1         ; %1 = pseudo-vector number
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, %1
    out  dx, al
    cli
%%halt:
    hlt
    jmp  %%halt
%endmacro

; Chainable variant: normal HLE stub padded to 25 bytes, followed by a
; chained entry point at +25 (0x19). MS-DOS hooks BIOS INT 1Ah by saving
; the original IVT vector and computing a chain target at old_vector+25.
; The hooking code does STI / PUSH DS / PUSH DX / JMP FAR handler+25,
; skipping the handler prolog. The real NEC BIOS (VX and RA) fulfils this
; contract by padding the INT 1Ah handler (VECT1A) to offset 0x19 with
; NOPs so the chained entry lands on the printer dispatch code.
;
; The chained entry pops the caller's DX and DS (restoring the values
; MS-DOS pushed), then saves AX/DX and does the HLE trap + IRET.
%macro hle_stub_chainable 1     ; %1 = vector number
%%start:
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, %1
    out  dx, al
    iret
    times 25 - ($ - %%start) db 0x90
%%chained:
    pop  dx
    pop  ds
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, %1
    out  dx, al
    iret
%endmacro

; Fills the image up to an offset with pseudo-random bits from a 32-bit linear
; congruential generator. Each bit is one draw and 43 percent of the bits are one.
; All unused bytes of the image hold this noise. Many games read the ROM as a
; noise source.
%assign noise_state 0xEF8DE0C1
%macro noise_fill 1             ; %1 = end offset
    %rep %1 - ($ - $$)
        %assign %%value 0
        %rep 8
            %assign noise_state (noise_state * 1664525 + 1013904223) & 0xFFFFFFFF
            %assign %%value (%%value << 1) | ((noise_state >> 24) < 110)
        %endrep
        db %%value
    %endrep
%endmacro

; ===========================================================================
; Section 0: HLE ROM entry traps
; ===========================================================================
; The N88-BASIC ROM sits at E8000-EFFFF. HLE BIOS cannot emulate BASIC so any
; transfer into this region must surface a clear warning.
basic_cold_entry:
    times 0x10 nop

basic_entry:
    hle_entry_halt VEC_N88_BASIC

; ===========================================================================
; Section 1: model-specific ROM data area
; ===========================================================================
; The Rust HLE BIOS setup installs the NEC copyright marker at offset 0x0DD8 or
; 0x0DE2. The offset differs between BIOS generations.

    noise_fill 0x0D38E

; DOS 3.3 probes these bytes at offset 0xD38E.
dos330_probe:
    mov  al, [es:di]
    test al, 0x10
    jnz  .high_resolution
    mov  byte [0x09D6], 0x1B
    mov  byte [0x09D7], 0x4B
    mov  byte [0x09D8], 0x48
    jmp  .done
.high_resolution:
    mov  byte [0x09D6], 0x1A
    mov  byte [0x09D7], 0x70
    mov  byte [0x09D8], 0x71
.done:
    noise_fill 0x10E80

; Function flags at F8E8:0000h-003Fh. FFh marks a model without flags.
function_flags:
    times 0x40 db 0xFF

    noise_fill BIOS_BASE_OFF

; ===========================================================================
; Section 2: BIOS code region at offset 0x15800 (physical 0xFD800)
; ===========================================================================
; All interrupt handler stubs live here. IVT entries use segment 0xFD80
; with offsets relative to that segment base.

; --- Metadata header at fixed offset 0x15800 ---
; The Rust side reads these at BIOS_CODE_OFFSET + 0/2/4/6/8/10/12 to find entry
; points, the port table and the default vector handler.

metadata:
    dw vector_table     - BIOS_BASE_OFF     ; +0: vector table offset
    dw itf_entry        - BIOS_BASE_OFF     ; +2: ITF entry point offset
    dw bios_init_entry  - BIOS_BASE_OFF     ; +4: BIOS init entry offset
    dw bootstrap_entry  - BIOS_BASE_OFF     ; +6: bootstrap entry offset
    dw ipl_call         - BIOS_BASE_OFF     ; +8: IPL call entry offset
    dw port_table       - BIOS_BASE_OFF     ; +10: port table offset
    dw iret_stub        - BIOS_BASE_OFF     ; +12: default vector handler offset

; --- Shared IRET stub ---
; Every vector without a handler points here. The NEC BIOS points INT 20h-FFh
; to its IRET at E800:11C0 in the same way.

iret_stub:
    iret

; --- Interrupt EOI tails ---
; The INT 0Ch, 12h and 13h stubs and the unclaimed interrupt handlers end
; their interrupt here with guest OUT instructions, so a protected-mode
; or V86 monitor that virtualizes the PIC observes the EOI. PC-98 handlers
; use the non-specific EOI (undoc98 io_pic.txt, I/O 0000h and 0008h). A
; slave interrupt sends the EOI to the slave, reads the slave ISR and sends
; the master EOI only when no slave interrupt is left in service, following
; the sequence documented for I/O 0008h with JMP $+2 as the I/O wait.

; Ends a master interrupt and returns.
master_eoi_iret:
    push ax
    mov  al, 0x20                   ; Non-specific EOI
    out  0x00, al
    pop  ax
    iret

; Ends a slave interrupt and returns.
slave_eoi_iret:
    push ax
    mov  al, 0x20                   ; Non-specific EOI to the slave
    out  0x08, al
    jmp  short $+2                  ; I/O wait
    mov  al, 0x0B                   ; OCW3: read the ISR
    out  0x08, al
    jmp  short $+2                  ; I/O wait
    in   al, 0x08
    cmp  al, 0x00                   ; Slave interrupt still in service?
    jne  .done
    mov  al, 0x20                   ; Non-specific EOI to the master
    out  0x00, al
.done:
    pop  ax
    iret

; --- Unclaimed hardware interrupt handlers ---
; Each vector of an IR line without a BIOS service (INT 0Bh, 0Dh, 0Eh, 10h,
; 11h and 14h-17h) enters with AH set to the bit of its IR line. The handler
; ends the interrupt only when that line is the highest priority interrupt
; in service, which is the lowest set ISR bit under the fixed priority of the
; PC-98. A software INT or a spurious request finds another line or no line
; in service and returns without an EOI. INT 0Fh is master IR7, the slave
; cascade, so it never carries a hardware interrupt of its own and points to
; the IRET stub.

%macro unused_irq_entry 2       ; %1 = handler label, %2 = IR line bit
    push ax
    push cx
    mov  ah, %2
    jmp  %1
%endmacro

unused_int_0bh:     unused_irq_entry unused_master_irq, 0x08 ; Master IR3
unused_int_0dh:     unused_irq_entry unused_master_irq, 0x20 ; Master IR5
unused_int_0eh:     unused_irq_entry unused_master_irq, 0x40 ; Master IR6
unused_int_10h:     unused_irq_entry unused_slave_irq, 0x01  ; Slave IR0 (IR8)
unused_int_11h:     unused_irq_entry unused_slave_irq, 0x02  ; Slave IR1 (IR9)
unused_int_14h:     unused_irq_entry unused_slave_irq, 0x10  ; Slave IR4 (IR12)
unused_int_15h:     unused_irq_entry unused_slave_irq, 0x20  ; Slave IR5 (IR13)
unused_int_16h:     unused_irq_entry unused_slave_irq, 0x40  ; Slave IR6 (IR14)
unused_int_17h:     unused_irq_entry unused_slave_irq, 0x80  ; Slave IR7 (IR15)

; Master line: AH = IR bit. Saved AX and CX are on the stack.
unused_master_irq:
    mov  al, 0x0B                   ; OCW3: read the master ISR
    out  0x00, al
    jmp  short $+2                  ; I/O wait
    in   al, 0x00
    mov  cl, al                     ; CL = lowest set ISR bit
    neg  cl
    and  cl, al
    cmp  cl, ah                     ; This line in service with top priority?
    jne  unused_irq_return
    mov  al, 0x20                   ; Non-specific EOI
    out  0x00, al
    jmp  unused_irq_return

; Slave line: AH = IR bit. Saved AX and CX are on the stack.
unused_slave_irq:
    mov  al, 0x0B                   ; OCW3: read the master ISR
    out  0x00, al
    jmp  short $+2                  ; I/O wait
    in   al, 0x00
    mov  cl, al                     ; CL = lowest set ISR bit
    neg  cl
    and  cl, al
    cmp  cl, 0x80                   ; Slave cascade in service with top priority?
    jne  unused_irq_return
    mov  al, 0x0B                   ; OCW3: read the slave ISR
    out  0x08, al
    jmp  short $+2                  ; I/O wait
    in   al, 0x08
    mov  cl, al                     ; CL = lowest set ISR bit
    neg  cl
    and  cl, al
    cmp  cl, ah                     ; This line in service with top priority?
    jne  unused_irq_return
    pop  cx
    pop  ax
    jmp  slave_eoi_iret

unused_irq_return:
    pop  cx
    pop  ax
    iret

; --- Interrupt mask tails ---
; The INT 08h, 19h and 1Ch stubs jump to a mask tail after the HLE trap. The
; HLE handler selects the change of the mask bit of the IR line of its service
; in the master PIC IMR (undoc98 io_pic.txt, I/O 0002h) with the flags. CF
; clear keeps the IMR. CF set with ZF clear unmasks the line. CF set with ZF
; set masks the line. The read-modify-write runs with interrupts disabled and
; keeps the other mask bits. A protected-mode or V86 monitor that traps the PIC
; ports observes both accesses. IRET restores the flags of the caller.
%macro imr_mask_tail 1          ; %1 = IR line bit
    jnc  %%done
    push ax
    cli
    in   al, 0x02                   ; Master IMR
    jz   %%mask
    and  al, ~%1 & 0xFF             ; Unmask the line
    jmp  short %%write
%%mask:
    or   al, %1                     ; Mask the line
%%write:
    out  0x02, al
    pop  ax
%%done:
    iret
%endmacro

timer_mask_iret:    imr_mask_tail 0x01  ; IR0, interval timer
rs232c_mask_iret:   imr_mask_tail 0x10  ; IR4, RS-232C receive

; --- Port write tail ---
; An HLE handler programs the display and keyboard hardware with port writes
; that the stub executes as guest OUT instructions after the HLE trap. A
; protected-mode or V86 monitor that traps these ports observes every write, as
; it observes the writes of a real BIOS. The HLE handler leaves this frame on
; the stack above the IRET frame:
;
;   SS:SP+0   number of port writes
;   SS:SP+2   one word per port write: AL = value, AH = port table index
;   then      the BX, CX, DX and AX the handler returns
;
; The order of the port table entries is part of the HLE interface.
port_write_iret:
    pop  cx                         ; Number of port writes
    jcxz .done
.next:
    pop  ax                         ; AL = value, AH = port table index
    mov  bl, ah
    xor  bh, bh
    shl  bx, 1
    mov  dx, [cs:bx + port_table - BIOS_BASE_OFF]
    out  dx, al
    loop .next
.done:
    pop  bx
    pop  cx
    pop  dx
    pop  ax
    iret

port_table:
    dw 0x0037                       ; 0: system PPI control
    dw 0x0060                       ; 1: text GDC parameter
    dw 0x0062                       ; 2: text GDC command
    dw 0x0068                       ; 3: mode F/F 1
    dw 0x006A                       ; 4: mode F/F 2
    dw 0x0070                       ; 5: CRTC PL
    dw 0x0072                       ; 6: CRTC BL
    dw 0x0074                       ; 7: CRTC CL
    dw 0x0076                       ; 8: CRTC SSL
    dw 0x00A0                       ; 9: graphics GDC parameter
    dw 0x00A2                       ; 10: graphics GDC command
    dw 0x00A4                       ; 11: graphics display page
    dw 0x00A8                       ; 12: palette register A8h
    dw 0x00AA                       ; 13: palette register AAh
    dw 0x00AC                       ; 14: palette register ACh
    dw 0x00AE                       ; 15: palette register AEh
    dw 0x09A8                       ; 16: horizontal scan frequency
    dw 0x0043                       ; 17: keyboard 8251 command

; --- Floppy call tail ---
; The INT 1Bh trap returns with CF clear when the call is complete. CF set
; starts a floppy call that runs in steps. The stub saves the registers of the
; caller and traps with VEC_FLOPPY_STEP for each step. The HLE handler writes a
; script of up to eight words into the frame. The stub executes the script and
; traps again. All port accesses and waits of the call are guest instructions.
; A protected-mode or V86 monitor observes them, and the interrupts of the
; guest run during a wait. The frame holds the complete state of the call:
;
;   SS:BP-16  script words, SP points to the next one
;   SS:BP+0   state: step, attempts, input byte, FDC interface and timeout
;   SS:BP+4   AX, BX, CX, DX, BP, ES, DI, SI, DS, then the IRET frame
;
; A script word holds a value in AL and an operation in AH. A script of eight
; words ends with an implied step operation. Operations from
; FLOPPY_PORT_OPERATION on write AL to an entry of floppy_port_table. The order
; of both tables is part of the HLE interface. The code runs on every CPU of the
; PC-98 and uses only 8086 instructions.
[cpu 8086]
floppy_call_iret:
    jc   .start
    iret
.start:
    push ds
    push si
    push di
    push es
    push bp
    push dx
    push cx
    push bx
    push ax
    xor  ax, ax
    push ax                         ; State: input byte and interface
    push ax                         ; State: step and attempts
    mov  ds, ax
    mov  bp, sp

.step:
    lea  sp, [bp - FLOPPY_SCRIPT_BYTES]
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, VEC_FLOPPY_STEP
    out  dx, al
.next:
    cmp  sp, bp
    je   .step
    pop  ax                         ; AL = value, AH = operation
    mov  bl, ah
    xor  bh, bh
    shl  bx, 1
    cmp  ah, FLOPPY_PORT_OPERATION
    jae  .write_port
    jmp  [cs:bx + floppy_operation_table - BIOS_BASE_OFF]

.write_port:
    mov  dx, [cs:bx + floppy_port_table - 2 * FLOPPY_PORT_OPERATION - BIOS_BASE_OFF]
    out  dx, al
    jmp  .next

.finish:
    lea  sp, [bp + FLOPPY_STATE_BYTES]
    pop  ax
    pop  bx
    pop  cx
    pop  dx
    pop  bp
    pop  es
    pop  di
    pop  si
    pop  ds
    iret

; Waits AL times 0400h loops.
.delay:
    mov  cx, 0x0400
    loop $
    dec  al
    jnz  .delay
    jmp  .next

; Writes a command byte after the FDC completed its previous command.
.write_command:
    mov  ah, al
    mov  dl, [bp + FLOPPY_STATE_INTERFACE]
    xor  dh, dh
    xor  cx, cx
.poll_busy:
    in   al, dx
    test al, FDC_STATUS_BUSY
    loopne .poll_busy
    jne  .timeout
    mov  al, ah

; Writes a byte when the FDC requests one.
.write_parameter:
    mov  ah, al
    mov  dl, [bp + FLOPPY_STATE_INTERFACE]
    xor  dh, dh
    xor  cx, cx
.poll_write_request:
    in   al, dx
    and  al, FDC_STATUS_TRANSFER
    cmp  al, FDC_STATUS_TAKES_BYTE
    loopne .poll_write_request
    jne  .timeout
    mov  al, ah
    inc  dx                         ; Data register
    inc  dx
    out  dx, al
    jmp  .next

; Reads a result byte into the input byte of the state.
.read_result:
    mov  dl, [bp + FLOPPY_STATE_INTERFACE]
    xor  dh, dh
    xor  cx, cx
.poll_read_request:
    in   al, dx
    and  al, FDC_STATUS_TRANSFER
    cmp  al, FDC_STATUS_TRANSFER
    loopne .poll_read_request
    jne  .timeout
    inc  dx                         ; Data register
    inc  dx
    in   al, dx
    mov  [bp + FLOPPY_STATE_INPUT], al
    jmp  .next

; Reads the external input register of the FDC into the input byte of the
; state.
.read_input_register:
    mov  dl, [bp + FLOPPY_STATE_INTERFACE]
    or   dl, FDC_INPUT_REGISTER
    xor  dh, dh
    in   al, dx
    mov  [bp + FLOPPY_STATE_INPUT], al
    jmp  .next

; Sets the slave IMR bits of AL.
.mask_interrupt:
    mov  ah, al
    cli
    in   al, SLAVE_PIC_MASK_PORT
    or   al, ah
    jmp  short .write_interrupt_mask

; Clears the slave IMR bits of AL.
.unmask_interrupt:
    mov  ah, al
    not  ah
    cli
    in   al, SLAVE_PIC_MASK_PORT
    and  al, ah
.write_interrupt_mask:
    out  SLAVE_PIC_MASK_PORT, al
    sti
    jmp  .next

; Waits until the INT 12h or INT 13h handler set all interrupt flags of AL.
; Bits 0-3 name the units of the 1 MB interface and bits 4-7 the units of the
; 640 KB interface. The next script word gives the poll rounds in its low byte.
.wait_interrupt:
    mov  si, FLOPPY_INTERRUPT_FLAGS
    mov  ah, al
    test al, 0x0F
    jnz  .start_wait
    inc  si                         ; Flags of the 640 KB interface
.start_wait:
    pop  dx
    xor  cx, cx
.poll_flags:
    mov  al, [si]
    and  al, ah
    cmp  al, ah
    loopne .poll_flags
    jne  .end_round
    jmp  .next
.end_round:
    dec  dl
    jnz  .poll_flags
.timeout:
    or   byte [bp + FLOPPY_STATE_INTERFACE], 0x01
    jmp  .step

floppy_operation_table:
    dw floppy_call_iret.step             - BIOS_BASE_OFF ; 0
    dw floppy_call_iret.finish           - BIOS_BASE_OFF ; 1
    dw floppy_call_iret.delay            - BIOS_BASE_OFF ; 2
    dw floppy_call_iret.write_command    - BIOS_BASE_OFF ; 3
    dw floppy_call_iret.write_parameter  - BIOS_BASE_OFF ; 4
    dw floppy_call_iret.read_result      - BIOS_BASE_OFF ; 5
    dw floppy_call_iret.mask_interrupt   - BIOS_BASE_OFF ; 6
    dw floppy_call_iret.unmask_interrupt - BIOS_BASE_OFF ; 7
    dw floppy_call_iret.wait_interrupt   - BIOS_BASE_OFF ; 8
    dw floppy_call_iret.read_input_register - BIOS_BASE_OFF ; 9

floppy_port_table:
    dw 0x0094                       ; 10h: control register, 1 MB interface
    dw 0x00CC                       ; 11h: control register, 640 KB interface
    dw 0x00BE                       ; 12h: interface mode of the dual mode drives
    dw 0x04BE                       ; 13h: access mode of the 1.44 MB drives
    dw 0x0019                       ; 14h: DMA byte pointer reset
    dw 0x0017                       ; 15h: DMA mode
    dw 0x0015                       ; 16h: DMA channel mask
    dw 0x0009                       ; 17h: DMA address, channel 2
    dw 0x0023                       ; 18h: DMA bank, channel 2
    dw 0x000B                       ; 19h: DMA count, channel 2
    dw 0x000D                       ; 1Ah: DMA address, channel 3
    dw 0x0025                       ; 1Bh: DMA bank, channel 3
    dw 0x000F                       ; 1Ch: DMA count, channel 3
[cpu 186]

; --- HLE-dispatched interrupt handler stubs ---

; The INT 08h and INT 0Ah stubs write the master PIC non-specific EOI
; (undoc98 io_pic.txt, I/O 0000h) with a guest OUT before HLE dispatch. The
; INT 09h stub writes it with a guest OUT after HLE dispatch. The INT 0Ch, 12h
; and 13h stubs end the interrupt with an EOI tail after HLE dispatch.
; Protected-mode or V86 monitors that trap the PIC ports observe every EOI of
; these handlers on the bus. The INT 08h, 19h and 1Ch stubs change the mask
; of their IR line in the master IMR in a mask tail.
int_08h_handler:
    push ax
    mov al, 0x20
    out 0x00, al
    pop ax
    hle_stub_tail 0x08, timer_mask_iret      ; Timer tick (IRQ 0)

; Keyboard (IRQ 1). The stub keeps the interrupted AX on the stack across the
; HLE trap. It reads the scan code from the keyboard data port (undoc98
; io_kb.txt, I/O 0041h) with a guest IN and hands it to the HLE handler in AL.
; A protected-mode or V86 monitor that virtualizes the keyboard observes the
; read and supplies the scan code of its virtual keyboard. The HLE handler
; returns AL = 06h after a STOP make code, 05h after a COPY make code and 00h
; otherwise. After the EOI the stub restores AX and executes INT 06h or
; INT 05h. A handler of these vectors finds the INT instruction before its
; return address and tells the key interrupt from a CPU exception (undoc98
; int00t17.txt).
int_09h_handler:
    push ax                         ; Interrupted AX
    in   al, 0x41                   ; Scan code
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, 0x09
    out  dx, al                     ; AL = key interrupt vector
    mov  ah, al
    mov  al, 0x20                   ; Non-specific EOI
    out  0x00, al
    cmp  ah, 0x06
    je   .stop_key
    cmp  ah, 0x05
    je   .copy_key
    pop  ax
    iret
.stop_key:
    pop  ax
    int  0x06                       ; STOP key interrupt
    iret
.copy_key:
    pop  ax
    int  0x05                       ; COPY key interrupt
    iret

int_0ah_handler:
    push ax
    mov al, 0x20
    out 0x00, al
    pop ax
    hle_stub 0x0A                            ; VSYNC (IRQ 2)
int_0ch_handler:    hle_stub_tail 0x0C, master_eoi_iret ; Serial receive (IRQ 4)
int_12h_handler:    hle_stub_tail 0x12, slave_eoi_iret ; FDC 640KB (slave IR2)
int_13h_handler:    hle_stub_tail 0x13, slave_eoi_iret ; FDC 1MB (slave IR3)
int_18h_handler:    hle_stub_tail 0x18, port_write_iret ; CRT/KB/Graphics
int_19h_handler:    hle_stub_tail 0x19, rs232c_mask_iret ; RS-232C
int_1ah_handler:    hle_stub_chainable 0x1A  ; Printer/CMT (chainable at +25)
; Disk BIOS. The handler runs with interrupts enabled. The IRET restores the
; interrupt flag of the caller.
int_1bh_handler:
    sti
    hle_stub_tail 0x1B, floppy_call_iret
int_1ch_handler:    hle_stub_tail 0x1C, timer_mask_iret ; Timer/Calendar
int_1fh_handler:    hle_stub 0x1F            ; Extended
int_d2h_handler:    hle_stub 0xD2            ; Sound BIOS

; --- DOS interrupt handler stubs (routed to the HLE DOS when active) ---
;
; NeetanDos also has private trap codes (E7h-EAh, EEh, EFh, FDh, FEh). Its own
; stubs in guest memory write them to the trap port. No vector of this table
; points to them.

int_20h_handler:    hle_stub 0x20            ; DOS: Terminate Program
int_21h_handler:    hle_stub 0x21            ; DOS: Function Dispatch
int_22h_handler:    hle_stub 0x22            ; DOS: Terminate Address
int_23h_handler:    hle_stub 0x23            ; DOS: Ctrl-Break Handler
int_24h_handler:    hle_stub 0x24            ; DOS: Critical Error Handler
int_25h_handler:    hle_stub_far_return 0x25 ; DOS: Absolute Disk Read
int_26h_handler:    hle_stub_far_return 0x26 ; DOS: Absolute Disk Write
int_27h_handler:    hle_stub 0x27            ; DOS: Terminate and Stay Resident
int_28h_handler:    hle_stub 0x28            ; DOS: Idle
int_29h_handler:    hle_stub 0x29            ; DOS: Fast Console Output
int_2ah_handler:    hle_stub 0x2A            ; DOS: Network / Critical Section
int_2fh_handler:    hle_stub 0x2F            ; DOS: Multiplex
int_33h_handler:    hle_stub 0x33            ; Mouse Driver
int_dch_handler:    hle_stub 0xDC            ; NEC DOS Extension (IO.SYS)
int_67h_handler:    hle_stub 0x67            ; EMS: Expanded Memory Manager

; --- Special HLE entry points (pseudo-vectors) ---

itf_entry:
    mov sp, 0x7C00                              ; Safe stack before HLE stub
    hle_stub VEC_ITF_ENTRY                      ; ITF phase
bios_init_entry:    hle_stub VEC_BIOS_INIT      ; BIOS initialization
bootstrap_entry:    hle_stub VEC_BOOTSTRAP      ; Bootstrap loader

; --- Vector initialization table ---
; (vector_number, handler_offset) pairs. The Rust-side initialization reads
; this table to populate the IVT at 0x0000-0x03FF. Offsets are relative to
; segment 0xFD80 (i.e. label - BIOS_BASE_OFF).
; Terminated by 0xFFFF sentinel.

vector_table:
    dw 0x00, iret_stub       - BIOS_BASE_OFF   ; INT 00h - Division error
    dw 0x01, iret_stub       - BIOS_BASE_OFF   ; INT 01h - Single step
    dw 0x02, iret_stub       - BIOS_BASE_OFF   ; INT 02h - NMI
    dw 0x03, iret_stub       - BIOS_BASE_OFF   ; INT 03h - Breakpoint
    dw 0x04, iret_stub       - BIOS_BASE_OFF   ; INT 04h - Overflow
    dw 0x05, iret_stub       - BIOS_BASE_OFF   ; INT 05h - COPY key
    dw 0x06, iret_stub       - BIOS_BASE_OFF   ; INT 06h - STOP key
    dw 0x07, iret_stub       - BIOS_BASE_OFF   ; INT 07h - Timer callback
    dw 0x08, int_08h_handler - BIOS_BASE_OFF   ; INT 08h - Timer tick
    dw 0x09, int_09h_handler - BIOS_BASE_OFF   ; INT 09h - Keyboard
    dw 0x0A, int_0ah_handler - BIOS_BASE_OFF   ; INT 0Ah - VSYNC
    dw 0x0B, unused_int_0bh - BIOS_BASE_OFF    ; INT 0Bh - INT0
    dw 0x0C, int_0ch_handler - BIOS_BASE_OFF   ; INT 0Ch - RS-232C
    dw 0x0D, unused_int_0dh - BIOS_BASE_OFF    ; INT 0Dh - INT1
    dw 0x0E, unused_int_0eh - BIOS_BASE_OFF    ; INT 0Eh - INT2
    dw 0x0F, iret_stub       - BIOS_BASE_OFF   ; INT 0Fh - Spurious
    dw 0x10, unused_int_10h - BIOS_BASE_OFF    ; INT 10h - Printer / slave IR0
    dw 0x11, unused_int_11h - BIOS_BASE_OFF    ; INT 11h - Slave IR1
    dw 0x12, int_12h_handler - BIOS_BASE_OFF   ; INT 12h - FDC 640KB
    dw 0x13, int_13h_handler - BIOS_BASE_OFF   ; INT 13h - FDC 1MB
    dw 0x14, unused_int_14h - BIOS_BASE_OFF    ; INT 14h - INT5
    dw 0x15, unused_int_15h - BIOS_BASE_OFF    ; INT 15h - INT6
    dw 0x16, unused_int_16h - BIOS_BASE_OFF    ; INT 16h - Mouse
    dw 0x17, unused_int_17h - BIOS_BASE_OFF    ; INT 17h - Idle
    dw 0x18, int_18h_handler - BIOS_BASE_OFF   ; INT 18h - CRT/KB/Graphics
    dw 0x19, int_19h_handler - BIOS_BASE_OFF   ; INT 19h - RS-232C
    dw 0x1A, int_1ah_handler - BIOS_BASE_OFF   ; INT 1Ah - Printer/CMT
    dw 0x1B, int_1bh_handler - BIOS_BASE_OFF   ; INT 1Bh - Disk BIOS
    dw 0x1C, int_1ch_handler - BIOS_BASE_OFF   ; INT 1Ch - Timer/Calendar
    dw 0x1D, iret_stub       - BIOS_BASE_OFF   ; INT 1Dh - Unused
    dw 0x1F, int_1fh_handler - BIOS_BASE_OFF   ; INT 1Fh - Extended
    dw 0xD2, int_d2h_handler - BIOS_BASE_OFF   ; INT D2h - Sound BIOS
    dw 0x20, int_20h_handler - BIOS_BASE_OFF   ; INT 20h - DOS: Terminate
    dw 0x21, int_21h_handler - BIOS_BASE_OFF   ; INT 21h - DOS: System call
    dw 0x22, int_22h_handler - BIOS_BASE_OFF   ; INT 22h - DOS: Terminate address
    dw 0x23, int_23h_handler - BIOS_BASE_OFF   ; INT 23h - DOS: Ctrl-Break
    dw 0x24, int_24h_handler - BIOS_BASE_OFF   ; INT 24h - DOS: Critical error
    dw 0x25, int_25h_handler - BIOS_BASE_OFF   ; INT 25h - DOS: Abs disk read
    dw 0x26, int_26h_handler - BIOS_BASE_OFF   ; INT 26h - DOS: Abs disk write
    dw 0x27, int_27h_handler - BIOS_BASE_OFF   ; INT 27h - DOS: TSR
    dw 0x28, int_28h_handler - BIOS_BASE_OFF   ; INT 28h - DOS: Idle
    dw 0x29, int_29h_handler - BIOS_BASE_OFF   ; INT 29h - DOS: Fast console
    dw 0x2A, int_2ah_handler - BIOS_BASE_OFF   ; INT 2Ah - DOS: Network
    dw 0x2F, int_2fh_handler - BIOS_BASE_OFF   ; INT 2Fh - DOS: Multiplex
    dw 0x33, int_33h_handler - BIOS_BASE_OFF   ; INT 33h - Mouse driver
    dw 0x67, int_67h_handler - BIOS_BASE_OFF   ; INT 67h - EMS
    dw 0xDC, int_dch_handler - BIOS_BASE_OFF   ; INT DCh - NEC DOS extension
    dw 0xFFFF                                  ; Sentinel

; --- IPL call ---
; Far-calls the IPL at 1FC0:0000 on the BIOS stack at 0030:00EA. The IPL
; starts with SS:SP at 0030:00E6 and DS at 0000 like on the NEC BIOS. A program
; that restarts the machine with a jump to FFFF:0000 leaves its own DS, and IPLs
; read the BIOS data area without loading DS. The stack lies below
; linear 0400h and stays clear of the memory that loaders fill from 0060:0000
; upwards. An IPL that returns shows the system disk message and halts with
; interrupts disabled. The screen is set to 80x25 text with the simple
; graphics attribute mode, cleared with spaces of attribute E1h (white) and
; the message is written at row 12, column 22. Each kanji fills the left cell
; of its two cells.
ipl_call:
    mov  ax, IPL_STACK_SEG
    mov  ss, ax
    mov  sp, IPL_STACK_TOP
    xor  ax, ax
    mov  ds, ax
    call IPL_SEG:0x0000
    mov  ax, 0x0A04                     ; CRT mode: 80x25, simple graphics
    int  0x18
    mov  ah, 0x0C                       ; Text display on
    int  0x18
    mov  ah, 0x16                       ; Fill the text screen
    mov  dx, 0xE120                     ; DH = attribute, DL = space
    int  0x18
    cli
    push cs
    pop  ds
    mov  ax, TEXT_VRAM_SEG
    mov  es, ax
    mov  si, system_disk_message - BIOS_BASE_OFF
    mov  di, (SYSTEM_DISK_ROW * TEXT_COLUMNS + SYSTEM_DISK_COLUMN) * 2
    mov  cx, (system_disk_message_end - system_disk_message) / 2
    cld
.put_kanji:
    lodsw
    stosw
    add  di, 2                          ; Skip the right cell of the kanji
    loop .put_kanji
.halt:
    hlt
    jmp  .halt

; Writes one JIS X 0208 character as a text VRAM cell: row code, column code.
%macro jis_cell 1               ; %1 = JIS code
    db (%1 >> 8) - 0x20, %1 & 0xFF
%endmacro

; システムディスクをセットしてください
system_disk_message:
    jis_cell 0x2537                     ; シ
    jis_cell 0x2539                     ; ス
    jis_cell 0x2546                     ; テ
    jis_cell 0x2560                     ; ム
    jis_cell 0x2547                     ; デ
    jis_cell 0x2523                     ; ィ
    jis_cell 0x2539                     ; ス
    jis_cell 0x252F                     ; ク
    jis_cell 0x2472                     ; を
    jis_cell 0x253B                     ; セ
    jis_cell 0x2543                     ; ッ
    jis_cell 0x2548                     ; ト
    jis_cell 0x2437                     ; し
    jis_cell 0x2446                     ; て
    jis_cell 0x242F                     ; く
    jis_cell 0x2440                     ; だ
    jis_cell 0x2435                     ; さ
    jis_cell 0x2424                     ; い
system_disk_message_end:


; ===========================================================================
; Section 3: Reset vector at offset 0x17FF0 (physical 0xFFFF0)
; ===========================================================================
; CPU begins execution here at cold reset (FFFF:0000 = physical 0xFFFF0).
; FAR JMP to the ITF entry point stub.

    noise_fill 0x17FF0

reset_vector:
    jmp BIOS_CODE_SEG:itf_entry - BIOS_BASE_OFF
    noise_fill 0x17FFE

; IBM PC model byte at F000:FFFEh. DOS/16M extenders read it to find the machine
; type. E1h makes them wait for an 8042 keyboard controller.
pc_model_byte:
    db 0xFF

; ===========================================================================
; Fill to exactly 96 KB (98304 bytes)
; ===========================================================================

    noise_fill 0x18000
