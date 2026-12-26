; floppy_script.inc - Interpreter of the disk BIOS floppy calls that run in steps
;
; The disk BIOS handler writes the frame of the call to the disk BIOS stack and
; returns into floppy_call. The interpreter traps for each step. The handler
; writes a script of up to eight words into the frame. The interpreter executes
; the script and traps again. All port accesses and waits of the call are guest
; instructions. A V86 monitor observes them, and the interrupts of the guest run
; during a wait. The frame holds the complete state of the call:
;
;   SS:BP-16  script words, SP points to the next one
;   SS:BP+0   state of the call
;   SS:BP+24  AX, BX, CX, DX, SI, DI, DS, ES, BP, FLAGS, SP and SS of the caller
;
; The interpreter reads FLAGS with PUSHF. A V86 monitor that emulates PUSHF and
; POPF then sees its own interrupt flag in the word that the caller gets back.
;
; A script word holds a value in AL and an operation in AH. A script of eight
; words ends with an implied step operation. Operations from
; FLOPPY_PORT_OPERATION on write AL to an entry of floppy_port_table. The order
; of both tables is part of the HLE interface. The interpreter writes only the
; low halves of the 32-bit registers. The caller gets its upper halves back.

; The Rust side holds the same values in
; crates/machine_towns/src/bus/bios/floppy_script.rs.
FLOPPY_FRAME            equ 0x05CE  ; Offset of the call state in the stack segment
FLOPPY_CALLER_STACK     equ 0x05FA  ; Offset of the SP and SS of the caller
FLOPPY_SCRIPT_BYTES     equ 16      ; Script area: eight words
FLOPPY_STATE_BYTES      equ 24      ; Call state below the saved registers
FLOPPY_STATE_INPUT      equ 1       ; State byte: last value of a polled register
FLOPPY_STATE_TIMED_OUT  equ 2       ; State byte: a wait passed its limit
FLOPPY_STATE_ADDRESS    equ 16      ; State dword: address of the next DMA transfer
FLOPPY_STATE_FLAGS      equ 42      ; Saved FLAGS of the caller
FLOPPY_PORT_OPERATION   equ 0x10    ; First operation that writes a port

POLL_PERIOD             equ 100     ; Time between two polls in us
POLLS_PER_LIMIT_UNIT    equ 100     ; Polls in 10 ms
WAIT_UNITS_PER_MS       equ 100     ; Wait loop units in 1 ms

FDC_STATUS_PORT         equ 0x0200  ; MB8877 status register
FDC_DRIVE_STATUS_PORT   equ 0x0208  ; Drive status register
FDC_STATUS_BUSY         equ 0x01    ; MB8877 status: command in progress
FDC_DRIVE_READY         equ 0x02    ; Drive status: ready

DMA_CHANNEL_PORT        equ 0xA1    ; Channel and register bank select
DMA_COUNT_LOW_PORT      equ 0xA2    ; Transfer count
DMA_COUNT_HIGH_PORT     equ 0xA3
DMA_ADDRESS_0_PORT      equ 0xA4    ; Transfer address
DMA_ADDRESS_1_PORT      equ 0xA5
DMA_ADDRESS_2_PORT      equ 0xA6
DMA_ADDRESS_3_PORT      equ 0xA7
DMA_MODE_PORT           equ 0xAA    ; Channel mode
DMA_MASK_PORT           equ 0xAF    ; Channel masks
DMA_CHANNEL_0_MASK      equ 0x01    ; Mask bit of channel 0

floppy_call:
    pushf
    pop  ax
    lss  sp, [cs:.frame_pointer]
    mov  bp, sp
    mov  [bp + FLOPPY_STATE_FLAGS], ax
.step:
    lea  sp, [bp - FLOPPY_SCRIPT_BYTES]
    hle_trap VEC_FLOPPY_STEP
.next:
    cmp  sp, bp
    je   .step
    pop  ax                         ; AL = value, AH = operation
    movzx bx, ah
    add  bx, bx
    cmp  ah, FLOPPY_PORT_OPERATION
    jae  .write_port
    jmp  [cs:bx + floppy_operation_table]

.write_port:
    mov  dx, [cs:bx + floppy_port_table - 2 * FLOPPY_PORT_OPERATION]
    out  dx, al
    jmp  .next

.finish:
    lea  sp, [bp + FLOPPY_STATE_BYTES]
    pop  ax
    pop  bx
    pop  cx
    pop  dx
    pop  si
    pop  di
    pop  ds
    pop  es
    pop  bp
    popf
    lss  sp, [ss:FLOPPY_CALLER_STACK]
    retf

; Waits AL milliseconds.
.delay:
    mov  ah, WAIT_UNITS_PER_MS
    mul  ah
    mov  cx, ax
    push cs
    call wait_loop
    jmp  .next

; Waits at most AL x 10 ms for the end of the command.
.await_idle:
    mov  dx, FDC_STATUS_PORT
    mov  cx, FDC_STATUS_BUSY        ; CL = bit, CH = awaited value
    jmp  .await

; Waits at most AL x 10 ms for a ready drive.
.await_ready:
    mov  dx, FDC_DRIVE_STATUS_PORT
    mov  cx, (FDC_DRIVE_READY << 8) | FDC_DRIVE_READY

; Polls port DX until the bit CL has the value CH. Keeps the last value of the
; port in the state. The time comes from the free running 1 us counter.
.await:
    mov  ah, POLLS_PER_LIMIT_UNIT
    mul  ah
    mov  bx, ax                     ; polls left
    in   ax, FREE_RUN_TIMER_PORT
    mov  si, ax                     ; time of the previous poll
.pause:
    in   ax, FREE_RUN_TIMER_PORT
    sub  ax, si
    cmp  ax, POLL_PERIOD
    jb   .pause
    add  si, POLL_PERIOD
    in   al, dx
    mov  [bp + FLOPPY_STATE_INPUT], al
    and  al, cl
    cmp  al, ch
    je   .next
    dec  bx
    jnz  .pause
    mov  byte [bp + FLOPPY_STATE_TIMED_OUT], 1
    jmp  .step

; Programs DMA channel 0 with mode AL, the address of the state and the largest
; count, and unmasks it. The floppy controller ends each transfer. The register
; accesses belong together, and no interrupt handler runs between them.
.program_dma:
    mov  ah, al
    pushf
    cli
    xor  al, al
    out  DMA_CHANNEL_PORT, al
    dec  al
    out  DMA_COUNT_LOW_PORT, al
    out  DMA_COUNT_HIGH_PORT, al
    mov  al, [bp + FLOPPY_STATE_ADDRESS]
    out  DMA_ADDRESS_0_PORT, al
    mov  al, [bp + FLOPPY_STATE_ADDRESS + 1]
    out  DMA_ADDRESS_1_PORT, al
    mov  al, [bp + FLOPPY_STATE_ADDRESS + 2]
    out  DMA_ADDRESS_2_PORT, al
    mov  al, [bp + FLOPPY_STATE_ADDRESS + 3]
    out  DMA_ADDRESS_3_PORT, al
    mov  al, ah
    out  DMA_MODE_PORT, al
    in   al, DMA_MASK_PORT
    and  al, ~DMA_CHANNEL_0_MASK & 0xFF
    out  DMA_MASK_PORT, al
    popf
    jmp  .next

; Masks DMA channel 0.
.mask_dma:
    pushf
    cli
    in   al, DMA_MASK_PORT
    or   al, DMA_CHANNEL_0_MASK
    out  DMA_MASK_PORT, al
    popf
    jmp  .next

.frame_pointer:
    dw FLOPPY_FRAME
    dw BOOT_SS

floppy_operation_table:
    dw floppy_call.step             ; 0
    dw floppy_call.finish           ; 1
    dw floppy_call.delay            ; 2
    dw floppy_call.await_idle       ; 3
    dw floppy_call.await_ready      ; 4
    dw floppy_call.program_dma      ; 5
    dw floppy_call.mask_dma         ; 6

floppy_port_table:
    dw 0x0200                       ; 10h: MB8877 command
    dw 0x0202                       ; 11h: MB8877 track register
    dw 0x0204                       ; 12h: MB8877 sector register
    dw 0x0206                       ; 13h: MB8877 data register
    dw 0x0208                       ; 14h: drive control
    dw 0x020C                       ; 15h: drive select
