; slave_eoi.inc - End of a hardware interrupt of the slave PIC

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
