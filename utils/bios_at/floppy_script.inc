; floppy_script.inc - Interpreter of the INT 13h diskette calls that run in
; steps
;
; The code enters floppy_call_run with an interrupt frame and the interrupt
; number of the call on the stack. It saves the registers of the caller, adds
; the state of the call and traps for each step. The HLE handler writes a script
; of up to eight words into the frame. The interpreter executes the script and
; traps again. All port accesses and waits of the call are guest instructions. A
; protected-mode or V86 monitor observes them, and the interrupts of the guest
; run during a wait. The frame holds the complete state of the call:
;
;   SS:BP-16  script words, SP points to the next one
;   SS:BP+0   state: step, flags, digital input register and recalibrations
;   SS:BP+4   AX, BX, CX, DX, BP, ES, DS
;   SS:BP+18  interrupt number of the call, then the IRET frame
;
; A script word holds a value in AL and an operation in AH. A script of eight
; words ends with an implied step operation. The order of the operation table is
; part of the HLE interface.
;
; The refresh toggle of port 61h gives the time of the waits. It flips every
; 15.09 microseconds.
;
; The including file defines:
;   TRAP_PORT          port of the HLE trap
;   VEC_FLOPPY_STEP    trap value of a step

; The Rust side holds the same values in
; crates/machine_at/src/bus/bios/floppy_script.rs.
FLOPPY_SCRIPT_BYTES     equ 16      ; Script area: eight words
FLOPPY_STATE_BYTES      equ 4       ; Call state below the saved registers
FLOPPY_STATE_FLAGS      equ 1       ; State byte: flags of the call
FLOPPY_STATE_INPUT      equ 2       ; State byte: digital input register
FLOPPY_TIMED_OUT        equ 0x01    ; Flag of a script that ended with a time-out

BDA_SEGMENT             equ 0x0040  ; Segment of the BIOS data area
BDA_FLOPPY_INTERRUPT    equ 0x003E  ; Bit 7: a diskette interrupt occurred
BDA_FLOPPY_RESULTS      equ 0x0042  ; FDC result bytes of the last operation

FDC_DIGITAL_OUTPUT      equ 0x03F2  ; Digital output register
FDC_MAIN_STATUS         equ 0x03F4  ; Main status register, data register above
FDC_DIGITAL_INPUT       equ 0x03F7  ; Digital input and data rate register
FDC_STATUS_TRANSFER     equ 0xC0    ; Main status: RQM and DIO
FDC_STATUS_TAKES_BYTE   equ 0x80    ; Main status: RQM set, DIO clear

DMA_ADDRESS_2           equ 0x04    ; Address of channel 2
DMA_COUNT_2             equ 0x05    ; Count of channel 2
DMA_SINGLE_MASK         equ 0x0A    ; Mask of one channel
DMA_MODE                equ 0x0B    ; Mode of a channel
DMA_BYTE_POINTER_RESET  equ 0x0C    ; Selects the low byte of the next word
DMA_PAGE_2              equ 0x81    ; Address bits 16 to 23 of channel 2
DMA_UNMASK_2            equ 0x02    ; Opens channel 2

REFRESH_PORT            equ 0x61    ; Port with the refresh toggle
REFRESH_TOGGLE          equ 0x10    ; Bit of the refresh toggle
FLIPS_PER_MILLISECOND   equ 67      ; Refresh flips of one millisecond
FLIPS_PER_EIGHTH        equ 8286    ; Refresh flips of an eighth of a second

floppy_call_run:
    push ds
    push es
    push bp
    push dx
    push cx
    push bx
    push ax
    xor  ax, ax
    push ax                         ; State: input register and recalibrations
    push ax                         ; State: step and flags
    mov  bp, sp
    mov  ax, BDA_SEGMENT
    mov  ds, ax
    sti                             ; the wait for IRQ 6 needs interrupts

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
    jmp  [cs:bx + floppy_operation_table]

.finish:
    lea  sp, [bp + FLOPPY_STATE_BYTES]
    pop  ax
    pop  bx
    pop  cx
    pop  dx
    pop  bp
    pop  es
    pop  ds
    add  sp, 2                      ; interrupt number
    iret

; Waits AL milliseconds.
.wait_milliseconds:
    mov  ah, FLIPS_PER_MILLISECOND
    mul  ah
    mov  cx, ax
    call .wait_flips
    jmp  .next

; Waits AL eighths of a second.
.wait_eighths:
    mov  bl, al
.next_eighth:
    mov  cx, FLIPS_PER_EIGHTH
    call .wait_flips
    dec  bl
    jnz  .next_eighth
    jmp  .next

; Waits CX flips of the refresh toggle.
.wait_flips:
    in   al, REFRESH_PORT
    and  al, REFRESH_TOGGLE
    cmp  al, ah
    je   .wait_flips
    mov  ah, al
    loop .wait_flips
    ret

; Writes AL to the digital output register.
.write_digital_output:
    mov  dx, FDC_DIGITAL_OUTPUT
    out  dx, al
    jmp  .next

; Reads the digital input register into the state.
.read_digital_input:
    mov  dx, FDC_DIGITAL_INPUT
    in   al, dx
    mov  [bp + FLOPPY_STATE_INPUT], al
    jmp  .next

; Writes AL to the data rate register.
.write_data_rate:
    mov  dx, FDC_DIGITAL_INPUT
    out  dx, al
    jmp  .next

; Writes a command or parameter byte when the FDC requests one.
.write_data:
    mov  ah, al
    mov  dx, FDC_MAIN_STATUS
    xor  cx, cx
.poll_write_request:
    in   al, dx
    and  al, FDC_STATUS_TRANSFER
    cmp  al, FDC_STATUS_TAKES_BYTE
    loopne .poll_write_request
    jne  .timeout
    mov  al, ah
    inc  dx                         ; Data register
    out  dx, al
    jmp  .next

; Reads AL result bytes into the BIOS data area.
.read_results:
    mov  ah, al
    mov  bx, BDA_FLOPPY_RESULTS
.next_result:
    mov  dx, FDC_MAIN_STATUS
    xor  cx, cx
.poll_read_request:
    in   al, dx
    and  al, FDC_STATUS_TRANSFER
    cmp  al, FDC_STATUS_TRANSFER
    loopne .poll_read_request
    jne  .timeout
    inc  dx                         ; Data register
    in   al, dx
    mov  [bx], al
    inc  bx
    dec  ah
    jnz  .next_result
    jmp  .next

; Programs DMA channel 2 with the mode of AL and opens it. The next script words
; hold the count, the address and the page. An interrupt handler that uses the
; controller has to find the byte pointer in a known state.
.program_dma:
    cli
    out  DMA_BYTE_POINTER_RESET, al
    out  DMA_MODE, al
    pop  ax
    out  DMA_COUNT_2, al
    mov  al, ah
    out  DMA_COUNT_2, al
    pop  ax
    out  DMA_ADDRESS_2, al
    mov  al, ah
    out  DMA_ADDRESS_2, al
    pop  ax
    out  DMA_PAGE_2, al
    mov  al, DMA_UNMASK_2
    out  DMA_SINGLE_MASK, al
    sti
    jmp  .next

; Waits at most AL eighths of a second until the INT 0Eh handler sets the
; interrupt flag, and takes the flag.
.wait_interrupt:
    mov  bl, al
.next_wait_eighth:
    mov  cx, FLIPS_PER_EIGHTH
.poll_interrupt:
    test byte [BDA_FLOPPY_INTERRUPT], 0x80
    jnz  .take_interrupt
    in   al, REFRESH_PORT
    and  al, REFRESH_TOGGLE
    cmp  al, ah
    je   .poll_interrupt
    mov  ah, al
    loop .poll_interrupt
    dec  bl
    jnz  .next_wait_eighth
.timeout:
    or   byte [bp + FLOPPY_STATE_FLAGS], FLOPPY_TIMED_OUT
    jmp  .step
.take_interrupt:
    and  byte [BDA_FLOPPY_INTERRUPT], 0x7F
    jmp  .next

floppy_operation_table:
    dw floppy_call_run.step                 ; 0
    dw floppy_call_run.finish               ; 1
    dw floppy_call_run.wait_milliseconds    ; 2
    dw floppy_call_run.wait_eighths         ; 3
    dw floppy_call_run.write_digital_output ; 4
    dw floppy_call_run.read_digital_input   ; 5
    dw floppy_call_run.write_data_rate      ; 6
    dw floppy_call_run.write_data           ; 7
    dw floppy_call_run.read_results         ; 8
    dw floppy_call_run.program_dma          ; 9
    dw floppy_call_run.wait_interrupt       ; 10
