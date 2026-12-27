; floppy_script.inc - Interpreter of the INT 1Bh floppy calls that run in steps
;
; The code enters floppy_call_run with the registers of the caller on the stack.
; It adds the state of the call and traps for each step. The HLE handler writes
; a script of up to eight words into the frame. The interpreter executes the
; script and traps again. All port accesses and waits of the call are guest
; instructions. A protected-mode or V86 monitor observes them, and the interrupts
; of the guest run during a wait. The frame holds the complete state of the call:
;
;   SS:BP-16  script words, SP points to the next one
;   SS:BP+0   state: step, attempts, input byte, FDC interface and timeout
;   SS:BP+4   end of the wait for a ready drive in milliseconds
;   SS:BP+6   AX, BX, CX, DX, BP, ES, DI, SI, DS, then the IRET frame
;
; A script word holds a value in AL and an operation in AH. A script of eight
; words ends with an implied step operation. Operations from
; FLOPPY_PORT_OPERATION on write AL to an entry of floppy_port_table. The order
; of both tables is part of the HLE interface. The code runs on every CPU of the
; PC-98 and uses only 8086 instructions.
;
; The including file defines:
;   TRAP_PORT          port of the HLE trap
;   FLOPPY_STEP_TRAP   trap value of a step
;   FLOPPY_TABLE_BASE  distance from the assembly origin to CS:0000

; The Rust side holds the same values in
; crates/machine_98/src/bus/bios/floppy_script.rs.
FLOPPY_SCRIPT_BYTES     equ 16      ; Script area: eight words
FLOPPY_STATE_BYTES      equ 6       ; Call state below the saved registers
FLOPPY_STATE_INPUT      equ 2       ; State byte: result or input register byte
FLOPPY_STATE_INTERFACE  equ 3       ; State byte: MSR port, bit 0 = timeout
FLOPPY_PORT_OPERATION   equ 0x10    ; First operation that writes a port
FLOPPY_INTERRUPT_FLAGS  equ 0x055E  ; Work area word with the FDC interrupt flags
FDC_INPUT_REGISTER      equ 0x04    ; Port bit from the MSR to the input register
FDC_STATUS_BUSY         equ 0x10    ; MSR: command in progress
FDC_STATUS_TRANSFER     equ 0xC0    ; MSR: RQM and DIO
FDC_STATUS_TAKES_BYTE   equ 0x80    ; MSR: RQM set, DIO clear
SLAVE_PIC_MASK_PORT     equ 0x0A    ; Slave PIC IMR

floppy_call_run:
    xor  ax, ax
    push ax                         ; State: end of the wait for a ready drive
    push ax                         ; State: input byte and interface
    push ax                         ; State: step and attempts
    mov  ds, ax
    mov  bp, sp

.step:
    lea  sp, [bp - FLOPPY_SCRIPT_BYTES]
    push ax
    push dx
    mov  dx, TRAP_PORT
    mov  al, FLOPPY_STEP_TRAP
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
    jmp  [cs:bx + floppy_operation_table - FLOPPY_TABLE_BASE]

.write_port:
    mov  dx, [cs:bx + floppy_port_table - 2 * FLOPPY_PORT_OPERATION - FLOPPY_TABLE_BASE]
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
    dw floppy_call_run.step             - FLOPPY_TABLE_BASE ; 0
    dw floppy_call_run.finish           - FLOPPY_TABLE_BASE ; 1
    dw floppy_call_run.delay            - FLOPPY_TABLE_BASE ; 2
    dw floppy_call_run.write_command    - FLOPPY_TABLE_BASE ; 3
    dw floppy_call_run.write_parameter  - FLOPPY_TABLE_BASE ; 4
    dw floppy_call_run.read_result      - FLOPPY_TABLE_BASE ; 5
    dw floppy_call_run.mask_interrupt   - FLOPPY_TABLE_BASE ; 6
    dw floppy_call_run.unmask_interrupt - FLOPPY_TABLE_BASE ; 7
    dw floppy_call_run.wait_interrupt   - FLOPPY_TABLE_BASE ; 8
    dw floppy_call_run.read_input_register - FLOPPY_TABLE_BASE ; 9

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
