; Hardware information disk for NEC PC-98.
; Licensed under 0BSD.
;
; The program is a self-contained bootable image that runs without an OS. The
; disk geometry is selected at assembly time via -DFDD_TYPE=2DD or
; -DFDD_TYPE=2HD. Both layouts boot the same program:
;   - The PC-98 BIOS loads the first sector (256 B for 2DD, 1024 B for 2HD)
;     to 1FC0:0000 and jumps to ipl_entry.
;   - The IPL reads the whole image, first sector included, to
;     PROGRAM_SEG:0000 and continues at main_entry.
;
; The program needs 128 KB of RAM. Code, data and stack fill 10000h up to
; 10000h + STACK_TOP. CS = DS = SS = PROGRAM_SEG.
;
; The information screen shows one line for every entry of information_rows
; and a map of the conventional RAM. The RAM size menu writes the conventional
; RAM size to memory switch 3 and restarts the machine. information_screen and
; menu_screen name the draw routine and the key table of each screen.

[bits 16]
[cpu 8086]
[org 0x0000]

%ifndef FDD_TYPE
%define FDD_TYPE 2DD
%endif

%ifidn FDD_TYPE, 2DD
SECTOR_SIZE         equ 256
SECTOR_SIZE_CODE    equ 1               ; INT 1Bh sector length: 128 << 1
SECTORS_PER_TRACK   equ 16
%elifidn FDD_TYPE, 2HD
SECTOR_SIZE         equ 1024
SECTOR_SIZE_CODE    equ 3               ; INT 1Bh sector length: 128 << 3
SECTORS_PER_TRACK   equ 8
%else
%error "FDD_TYPE must be 2DD or 2HD"
%endif
TRACK_BYTES         equ SECTORS_PER_TRACK * SECTOR_SIZE

; Memory layout.
PROGRAM_SEG         equ 0x1000
STACK_TOP           equ 0x3E00          ; the first RAM probe cell of the segment
STACK_BYTES         equ 0x0400
PROGRAM_LOAD_END    equ ((program_end - $$ + SECTOR_SIZE - 1) / SECTOR_SIZE) * SECTOR_SIZE

; Disk BIOS, INT 1Bh.
FDD_READ_DATA       equ 0x56            ; read data, MFM, with seek
FDD_RECALIBRATE     equ 0x07
IPL_READ_TRIES      equ 3

; CRT BIOS and keyboard BIOS, INT 18h.
KEYBOARD_BIOS_READ  equ 0x00            ; wait for a key, AH = scan code
CRT_BIOS_SET_MODE   equ 0x0A
CRT_BIOS_START      equ 0x0C
CRT_BIOS_CURSOR_OFF equ 0x12
CRT_BIOS_GRAPHICS_STOP equ 0x41
CRT_MODE_80X25      equ 0x00            ; 80 columns, 25 rows, vertical line
SCAN_CODE_ESC       equ 0x00
SCAN_CODE_1         equ 0x01            ; the digits 1 to 5 follow each other
SCAN_CODE_R         equ 0x13
SCAN_CODE_Y         equ 0x15
SCAN_CODE_RETURN    equ 0x1C
SCAN_CODE_M         equ 0x2F
SCAN_CODE_UP        equ 0x3A
SCAN_CODE_DOWN      equ 0x3D

; BIOS work area in segment 0.
BIOS_EXTENDED_RAM_ADDR equ 0x0401       ; units of 128 KB
BIOS_SYS_TYPE_ADDR  equ 0x0480          ; bits 0-1 = CPU type
BIOS_SYS_TYPE_CPU_MASK equ 0x03
BIOS_SYS_TYPE_8086  equ 0x00            ; 8086 or V30
BIOS_SYS_TYPE_286   equ 0x01
BIOS_SYS_TYPE_386   equ 0x03            ; 386 or later
BIOS_FLAG1_ADDR     equ 0x0501
BIOS_FLAG1_V30      equ 0x40
BIOS_FLAG1_HIRES    equ 0x08            ; high resolution mode
BIOS_PRXCRT_ADDR    equ 0x054C
BIOS_PRXCRT_E_PLANE equ 0x04
BIOS_PRXCRT_GRCG    equ 0x02
BIOS_PRXDUPD_ADDR   equ 0x054D
BIOS_PRXDUPD_EGC    equ 0x40
BIOS_BOOT_DAUA_ADDR equ 0x0584          ; device address of the boot drive

; RAM size field of memory switch 3 and of BIOS_FLAG1_ADDR: (n + 1) * 128 KB.
RAM_SIZE_MASK       equ 0x07
RAM_SIZE_640K       equ 4               ; the largest size in normal mode
RAM_SIZE_UNIT_SHIFT equ 7
RAM_SIZE_UNIT_KB    equ 1 << RAM_SIZE_UNIT_SHIFT
RAM_SIZE_INVALID    equ 0x8000          ; flag of a size field above 640 KB

; Text display.
TEXT_VRAM_SEG       equ 0xA000
HIRES_TEXT_VRAM_SEG equ 0xE000
TEXT_ATTR_OFFSET    equ 0x2000
MEMORY_SWITCH_3_OFFSET equ 0x3FEA
MODE1_PORT          equ 0x68            ; mode flip-flop register 1
MODE1_SWITCH_PROTECT equ 0x0C           ; write protect the memory switches
MODE1_SWITCH_PERMIT equ 0x0D
TEXT_COLUMNS        equ 80
TEXT_ROWS           equ 25
TEXT_ATTR_NORMAL    equ 0xE1            ; white
TEXT_ATTR_REVERSE   equ 0xE5            ; white, reverse
%define text_position(row, column) (((row) * TEXT_COLUMNS + (column)) * 2)

; Screen layout.
COLUMN_LABEL        equ 2
COLUMN_PROBE        equ 28
COLUMN_BIOS         equ 46
COLUMN_RESULT       equ 64
ROW_TITLE           equ 0
ROW_HEADER          equ 2
ROW_INFORMATION     equ 4
ROW_RAM_MAP_TITLE   equ 13
ROW_RAM_MAP_HEADER  equ 14
ROW_RAM_MAP_MARKS   equ 15
ROW_RAM_MAP_STATE   equ 16
ROW_HINTS           equ 18
ROW_KEYS            equ 24
RAM_MAP_BANK_COLUMNS equ 12

; Layout of the RAM size menu.
ROW_MENU_SWITCH     equ 2
ROW_MENU_FOUND      equ 3
ROW_MENU_BIOS       equ 4
ROW_MENU_DIP_SWITCH equ 5
ROW_MENU_WARNING    equ 7
ROW_MENU_SELECT     equ 10
ROW_MENU_SIZES      equ 12
ROW_MENU_MESSAGE    equ 19

; System port.
SYSTEM_PORT_A       equ 0x31            ; DIP switch 2, 1 = OFF
PORT_A_SWITCH_2_5   equ 0x10            ; OFF = the BIOS initializes the memory switches
SHUT1_ON            equ 0x0B            ; SHUT0 and SHUT1 on select a cold start
SHUT0_ON            equ 0x0F

; CPU reset and reset vector.
CPU_RESET_PORT      equ 0xF0
CPU_RESET_286       equ 0x00            ; start the 286 or later
RESET_VECTOR_SEG    equ 0xFFFF

; Parity check and NMI.
NMI_MASK_PORT       equ 0x50            ; a write of any value masks the NMI
NMI_ENABLE_PORT     equ 0x52            ; a write of any value enables the NMI
SYSTEM_PORT_B       equ 0x33            ; bits 1-2 = pending parity errors
SYSTEM_PORT_C       equ 0x35
PORT_C_PARITY_CHECK equ 0x10
SYSTEM_PORT_CONTROL equ 0x37
PARITY_CHECK_OFF    equ 0x08
PARITY_CHECK_ON     equ 0x09

; RAM probe.
RAM_STEP_KB_SHIFT   equ 4
RAM_STEP_KB         equ 1 << RAM_STEP_KB_SHIFT
RAM_STEP_SEGMENT_SHIFT equ 10           ; 16 KB are 400h paragraphs
RAM_STEPS           equ 40
RAM_BANKS           equ 5
RAM_BANK_STEPS      equ RAM_STEPS / RAM_BANKS
RAM_CELL_0          equ STACK_TOP       ; cell offsets in a step
RAM_CELL_1          equ 0x3FFE
RAM_PATTERN         equ 0xA55A

; Extended RAM probe. A cell index holds the MiB in bits 0-3 and the index into
; extended_ram_banks in bits 4-6.
EXTENDED_RAM_MIB_MASK equ 0x0F
EXTENDED_RAM_BANK_SHIFT equ 4
EXTENDED_RAM_CELLS  equ (extended_ram_banks_end - extended_ram_banks) << EXTENDED_RAM_BANK_SHIFT
EXTENDED_RAM_MIB_KB equ 1024
EXTENDED_RAM_ROM_BANK equ 0x0F          ; holds the BIOS in the low 1 MB
EXTENDED_RAM_STEP   equ 0xC000          ; the last 16 KB step of a 64 KB bank
A20_UNMASK_PORT     equ 0xF2            ; a write of any value unmasks A20
A20_CONTROL_PORT    equ 0xF6            ; machines with a 386 or later
A20_CONTROL_UNMASK  equ 0x02
A20_CONTROL_MASK    equ 0x03

; LOADALL of the 286. The table lies in segment 0.
LOADALL_ADDR        equ 0x0800
LOADALL_WORDS       equ 51
LOADALL_MSW_REAL    equ 0xFFF0
LOADALL_FLAGS       equ 0x0002          ; interrupts disabled
LOADALL_DATA_ACCESS equ 0x9300          ; present, writable data, accessed
LOADALL_TASK_ACCESS equ 0x8300          ; present, busy task state segment
LOADALL_LDT_ACCESS  equ 0x8200          ; present, local descriptor table
LOADALL_LIMIT       equ 0xFFFF
LOADALL_IDT_LIMIT   equ 0x03FF

; Protected mode of a 386 or later.
CR0_PROTECTION      equ 0x01
FLAT_SELECTOR       equ 0x08

; Graphics hardware.
VRAM_BLUE_SEG       equ 0xA800
VRAM_RED_SEG        equ 0xB000
VRAM_GREEN_SEG      equ 0xB800
VRAM_INTENSITY_SEG  equ 0xE000
VRAM_CELL           equ 0x7FFC          ; two words past the visible lines
VRAM_PATTERN        equ 0x5AA5
MODE2_PORT          equ 0x6A            ; mode flip-flop register 2
MODE2_8_COLORS      equ 0x00
MODE2_16_COLORS     equ 0x01
MODE2_EGC_COMPATIBLE equ 0x04           ; GRCG compatible mode
MODE2_EGC_EXTENDED  equ 0x05
MODE2_EGC_LOCK      equ 0x06            ; disable the EGC mode change
MODE2_EGC_UNLOCK    equ 0x07
GRCG_MODE_PORT      equ 0x7C
GRCG_TILE_PORT      equ 0x7E
GRCG_OFF            equ 0x00
GRCG_TILE_WRITE     equ 0x88            ; on, TDW mode, planes B, R and G
GRCG_ON             equ 0x80
GRCG_TILE_BLUE      equ 0x3C
GRCG_TILE_RED       equ 0x69
GRCG_TILE_GREEN     equ 0xD2
GRCG_TILE_INTENSITY equ 0x96
EGC_PLANE_PORT      equ 0x04A0          ; plane write disable bits
EGC_SOURCE_PORT     equ 0x04A2          ; pattern source
EGC_OPERATION_PORT  equ 0x04A4
EGC_FOREGROUND_PORT equ 0x04A6
EGC_MASK_PORT       equ 0x04A8          ; 1 = the bit is written
EGC_BACKGROUND_PORT equ 0x04AA
EGC_SHIFT_PORT      equ 0x04AC
EGC_LENGTH_PORT     equ 0x04AE          ; bit length minus one
EGC_PLANES_ALL      equ 0xFFF0
EGC_PLANES_BRG      equ 0xFFF8
EGC_SOURCE_PATTERN  equ 0x00FF          ; pattern register
EGC_SOURCE_FOREGROUND equ 0x40FF        ; foreground color
EGC_OPERATION_FILL  equ 0x2CAA          ; raster operation P
EGC_FILL_COLOR      equ 0x0005          ; planes B and G
EGC_OLD_CONTENT     equ 0x1E87          ; VRAM word before the fill
EGC_MASK_ALL        equ 0xFFFF
EGC_LENGTH_WORD     equ 0x000F

; CPU values.
CPU_8086            equ 0
CPU_V30             equ 1
CPU_286             equ 2
CPU_386             equ 3
CPU_486             equ 4
CPU_UNKNOWN         equ 5

; An entry of information_rows. Values with equal match bits are a match.
ROW_LABEL           equ 0
ROW_PROBE_VALUE     equ 2               ; address of the value of the probe
ROW_PROBE_PRINT     equ 4               ; routine that prints AX
ROW_BIOS_VALUE      equ 6               ; address of the value of the BIOS
ROW_BIOS_PRINT      equ 8               ; routine that prints AX
ROW_MATCH_BITS      equ 10
ROW_SIZE            equ 12
MATCH_ALL           equ 0xFFFF
MATCH_MIB           equ ~(EXTENDED_RAM_MIB_KB - 1) & 0xFFFF ; whole MiB of a size in KB

; A screen.
SCREEN_DRAW         equ 0               ; routine that draws the screen
SCREEN_KEYS         equ 2               ; address of the key table
SCREEN_KEYS_END     equ 4

; An entry of a key table. The handler gets the scan code in AL.
KEY_SCAN_CODE       equ 0
KEY_HANDLER         equ 1
KEY_SIZE            equ 3

; ipl_entry - load the program and start it. Runs in the segment of the BIOS.
ipl_entry:
    cli
    cld
    mov ax, PROGRAM_SEG
    mov ss, ax
    mov sp, STACK_TOP
    mov es, ax
    xor ax, ax
    mov ds, ax
    mov al, [BIOS_BOOT_DAUA_ADDR]
    push cs
    pop ds
    mov [ipl_daua], al
    sti

    ; One track per read. Every read stays inside the 64 KB page at 10000h.
    xor cx, cx
    mov dx, 0x0001                  ; head 0, sector 1
    xor bp, bp
.track:
    mov bx, PROGRAM_LOAD_END
    sub bx, bp
    cmp bx, TRACK_BYTES
    jbe .read
    mov bx, TRACK_BYTES
.read:
    call ipl_read
    add bp, TRACK_BYTES
    xor dh, 1
    jnz .next
    inc cx
.next:
    cmp bp, PROGRAM_LOAD_END
    jb .track
    jmp PROGRAM_SEG:main_entry

; ipl_read - read BX bytes from cylinder CL, head DH, sector DL on to ES:BP. A
; failed read is tried again after a recalibrate, up to IPL_READ_TRIES tries,
; and then shows an error. Trashes AX, SI.
ipl_read:
    mov si, IPL_READ_TRIES
.try:
    mov ah, FDD_READ_DATA
    call ipl_disk_bios
    jnc .done
    dec si
    jz .error
    mov ah, FDD_RECALIBRATE
    call ipl_disk_bios
    jmp .try
.error:
    mov si, ipl_str_read_error
    jmp show_message
.done:
    ret

; ipl_disk_bios - call INT 1Bh with the command AH on the boot drive. Returns
; the carry flag of the BIOS. Trashes AX.
ipl_disk_bios:
    push bx
    push cx
    push dx
    push si
    push bp
    push es
    push ds
    mov al, [ipl_daua]
    mov ch, SECTOR_SIZE_CODE
    int 0x1B
    pop ds
    pop es
    pop bp
    pop si
    pop dx
    pop cx
    pop bx
    ret

; show_message - write the string at CS:SI to the top left of the text RAM of
; the current display mode and halt.
show_message:
    push si
    mov ah, CRT_BIOS_START
    int 0x18
    pop si
    xor ax, ax
    mov es, ax
    mov ax, TEXT_VRAM_SEG
    test byte [es:BIOS_FLAG1_ADDR], BIOS_FLAG1_HIRES
    jz .text
    mov ax, HIRES_TEXT_VRAM_SEG
.text:
    mov es, ax
    xor di, di
    xor ah, ah
.character:
    cs lodsb
    or al, al
    jz .halt
    mov byte [es:di + TEXT_ATTR_OFFSET], TEXT_ATTR_NORMAL
    stosw
    jmp .character
.halt:
    cli
    hlt
    jmp .halt

ipl_daua:           db 0
ipl_str_read_error: db "DISK READ ERROR", 0

%if $ - $$ > SECTOR_SIZE
%error "the IPL does not fit the first sector"
%endif
    times SECTOR_SIZE - ($ - $$) db 0

; main_entry - show the screen at current_screen and run the handler of every
; key of its key table. A handler returns to draw the current screen again.
main_entry:
    push cs
    pop ds
    xor ax, ax
    mov es, ax
    test byte [es:BIOS_FLAG1_ADDR], BIOS_FLAG1_HIRES
    jz .normal_mode
    mov si, str_hires
    jmp show_message
.normal_mode:
    call initialize_display
    call detect_hardware
    call open_information
.draw:
    mov bx, [current_screen]
    call [bx + SCREEN_DRAW]
.key:
    call read_key
    mov si, [current_screen]
    mov bx, [si + SCREEN_KEYS]
.entry:
    cmp al, [bx + KEY_SCAN_CODE]
    je .handler
    add bx, KEY_SIZE
    cmp bx, [si + SCREEN_KEYS_END]
    jb .entry
    jmp .key
.handler:
    call [bx + KEY_HANDLER]
    jmp .draw

; initialize_display - set 80 x 25 text with the cursor off and stop the
; graphics display. Trashes all general registers and ES.
initialize_display:
    mov ah, CRT_BIOS_SET_MODE
    mov al, CRT_MODE_80X25
    int 0x18
    mov ah, CRT_BIOS_CURSOR_OFF
    int 0x18
    mov ah, CRT_BIOS_GRAPHICS_STOP
    int 0x18
    call clear_screen
    mov ah, CRT_BIOS_START
    int 0x18
    push cs
    pop ds
    ret

; read_key - wait for a key and return its scan code in AL. Trashes AH.
read_key:
    mov ah, KEYBOARD_BIOS_READ
    int 0x18
    mov al, ah
    ret

; detect_hardware - fill the values of information_rows and ram_map. Every
; probe runs on every machine and takes its result from the hardware. Trashes
; all general registers and ES.
detect_hardware:
    call read_bios_values
    call detect_cpu
    call match_bios_cpu
    pushf
    cli
    call parity_check_off
    call detect_ram
    call detect_extended_ram
    call parity_check_restore
    call detect_e_plane
    call detect_grcg
    call detect_egc
    popf
    ret

; read_bios_values - read the flags of the BIOS work area and memory switch 3
; and fill the BIOS values. Trashes AX, BX, CX, ES.
read_bios_values:
    xor ax, ax
    mov es, ax
    mov bl, [es:BIOS_FLAG1_ADDR]

    mov al, [es:BIOS_SYS_TYPE_ADDR]
    and al, BIOS_SYS_TYPE_CPU_MASK
    mov cx, CPU_386
    cmp al, BIOS_SYS_TYPE_386
    je .cpu
    mov cx, CPU_286
    cmp al, BIOS_SYS_TYPE_286
    je .cpu
    mov cx, CPU_UNKNOWN
    cmp al, BIOS_SYS_TYPE_8086
    jne .cpu
    mov cx, CPU_V30
    test bl, BIOS_FLAG1_V30
    jnz .cpu
    mov cx, CPU_8086
.cpu:
    mov [cpu_bios], cx

    mov al, bl
    call ram_size_kilobytes
    mov [ram_bios], ax

    xor ah, ah
    mov al, [es:BIOS_EXTENDED_RAM_ADDR]
    mov cl, RAM_SIZE_UNIT_SHIFT
    shl ax, cl
    mov [extended_ram_bios], ax

    mov al, [es:BIOS_PRXCRT_ADDR]
    and ax, BIOS_PRXCRT_E_PLANE
    call flag_value
    mov [e_plane_bios], ax
    mov al, [es:BIOS_PRXCRT_ADDR]
    and ax, BIOS_PRXCRT_GRCG
    call flag_value
    mov [grcg_bios], ax
    mov al, [es:BIOS_PRXDUPD_ADDR]
    and ax, BIOS_PRXDUPD_EGC
    call flag_value
    mov [egc_bios], ax

; read_ram_switch - set ram_switch to the RAM size in memory switch 3. Trashes
; AX, ES.
read_ram_switch:
    mov ax, TEXT_VRAM_SEG
    mov es, ax
    mov al, [es:MEMORY_SWITCH_3_OFFSET]
    call ram_size_kilobytes
    mov [ram_switch], ax
    ret

; flag_value - return 1 in AX for a value other than zero in AX.
flag_value:
    or ax, ax
    jz .done
    mov ax, 1
.done:
    ret

; ram_size_kilobytes - convert the RAM size field in bits 0-2 of AL to KB in
; AX. A field above 640 KB returns RAM_SIZE_INVALID plus the field.
ram_size_kilobytes:
    and ax, RAM_SIZE_MASK
    cmp al, RAM_SIZE_640K
    ja .invalid
    inc ax
    push cx
    mov cl, RAM_SIZE_UNIT_SHIFT
    shl ax, cl
    pop cx
    ret
.invalid:
    or ax, RAM_SIZE_INVALID
    ret

; detect_cpu - set cpu_probe. FLAGS bits 12-15 read back as ones on the 8086
; and the V30. AAD divides by 10 on the V30 for every operand. FLAGS bits
; 12-14 read back as zeros on the 286 in real mode. The EFLAGS AC bit 18 can
; change from the 486 on. Keeps FLAGS. Trashes AX, BX and the high words of
; EAX and ECX on a 386 or later.
detect_cpu:
    pushf
    push cx
    xor ax, ax
    push ax
    popf
    pushf
    pop ax
    and ax, 0xF000
    cmp ax, 0xF000
    je .v30_or_8086
    mov ax, 0x7000
    push ax
    popf
    pushf
    pop ax
    mov bx, CPU_286
    test ax, 0x7000
    jz .done
[cpu 386]
    pushfd
    pop eax
    mov ecx, eax
    xor eax, 0x40000
    push eax
    popfd
    pushfd
    pop eax
    push ecx
    popfd
    xor eax, ecx
    mov bx, CPU_386
    test eax, 0x40000
    jz .done
    mov bx, CPU_486
    jmp .done
[cpu 8086]
.v30_or_8086:
    mov ax, 0x0101
    db 0xD5, 0x10                   ; aad 16
    mov bx, CPU_V30
    cmp al, 11
    je .done
    mov bx, CPU_8086
.done:
    mov [cpu_probe], bx
    pop cx
    popf
    ret

; match_bios_cpu - give cpu_bios the value of cpu_probe when both name a 386
; or later. The BIOS work area has one value for all of them. Trashes AX.
match_bios_cpu:
    cmp word [cpu_bios], CPU_386
    jne .done
    mov ax, [cpu_probe]
    cmp ax, CPU_386
    jb .done
    mov [cpu_bios], ax
.done:
    ret

; detect_ram - probe the RAM from 00000h to 9FFFFh in steps of 16 KB, fill
; ram_map with 1 for every step with RAM and set ram_probe to the KB of RAM
; from address 0 up to the first gap.
;
; 16 KB is the bank size of RAM cards with bank switching and shows every
; partly filled 128 KB bank. Two words at the end of a step take a pattern of
; their own and its complement. Both are free in every step: the program ends
; below them in the step at 10000h, and a mirror of a step writes to the same
; free words of another step.
;
; All writes come before the first read. The writes run from the top down and
; the lowest address of a mirrored cell keeps its pattern. The reads run from
; the top down too and start with the cell written first, whose value has left
; the bus. Runs with interrupts, NMI and parity check off. Trashes all general
; registers and ES.
detect_ram:
    mov bx, RAM_STEPS - 1
.write:
    call ram_step_cell
    mov [es:RAM_CELL_0], ax
    not ax
    mov [es:RAM_CELL_1], ax
    dec bx
    jns .write

    call flush_cache

    mov bx, RAM_STEPS - 1
.verify:
    call ram_step_cell
    xor dl, dl
    cmp [es:RAM_CELL_0], ax
    jne .store
    not ax
    cmp [es:RAM_CELL_1], ax
    jne .store
    inc dl
.store:
    mov [ram_map + bx], dl
    dec bx
    jns .verify

    xor ax, ax
    xor bx, bx
.count:
    cmp byte [ram_map + bx], 0
    je .counted
    add ax, RAM_STEP_KB
    inc bx
    cmp bx, RAM_STEPS
    jb .count
.counted:
    mov [ram_probe], ax
    ret

; ram_step_cell - return the segment of the RAM step BX in ES and its pattern
; in AX. Trashes CL.
ram_step_cell:
    mov ax, bx
    mov cl, RAM_STEP_SEGMENT_SHIFT
    shl ax, cl
    mov es, ax

; ram_pattern - return the pattern of the index BL in AX.
ram_pattern:
    mov al, bl
    mov ah, bl
    xor ax, RAM_PATTERN
    ret

; detect_extended_ram - probe the RAM from 100000h to FFFFFFh in steps of 1 MiB
; and set extended_ram_probe to the KB of RAM from 100000h up to the first gap.
; extended_ram_gap takes the MiB with RAM above the gap as bits. A CPU before
; the 286 has no address above 1 MiB and gives 0 KB.
;
; A MiB counts as RAM when the cells of detect_ram hold in the last 16 KB of
; every 64 KB bank of extended_ram_banks. Banks 1, 2, 4 and 8 differ from bank 0
; in one address line each. A bank decoder that ignores any of the lines A16-A19
; puts one of them on bank 0. Bank 8 lies in the upper half, and a MiB with
; packed pixel VRAM in the lower half is missing. Bank 15 ends the MiB, and a
; partly filled MiB is missing.
;
; The probe also writes the cells of banks 0-8 below 1 MB, which are free cells
; of detect_ram. A mirror of these banks in the low 1 MB falls on them.
;
; The writes run from the last entry of extended_ram_banks to the first, and in
; each bank from MiB 15 down to the low 1 MB. An ignored address line makes
; cells equal that differ in one bit of the bank or of the MiB. The lowest
; address of a mirrored cell has the lowest bank and the lowest MiB, takes the
; last write and keeps its pattern. The cache is emptied after every write,
; which keeps this order on the memory bus. Runs with interrupts, NMI and parity
; check off. Trashes all general registers and ES.
detect_extended_ram:
    xor ax, ax
    mov [extended_ram_probe], ax
    mov [extended_ram_gap], ax
    cmp word [cpu_probe], CPU_286
    jae .supported
    ret
.supported:
[cpu 286]
    call open_extended_ram

    mov bx, EXTENDED_RAM_CELLS - 1
.write:
    call select_extended_cell
    jc .write_flat
    mov [es:RAM_CELL_0], ax
    mov [es:RAM_CELL_1], cx
    jmp short .written
.write_flat:
[cpu 386]
    mov [es:edi + RAM_CELL_0], ax
    mov [es:edi + RAM_CELL_1], cx
[cpu 286]
.written:
    call flush_cache
    dec bx
    jns .write

    mov bp, 0xFFFF                  ; bit n = MiB n has RAM
    mov bx, EXTENDED_RAM_CELLS - 1
.verify:
    call select_extended_cell
    jc .verify_flat
    cmp [es:RAM_CELL_0], ax
    jne .missing
    cmp [es:RAM_CELL_1], cx
    jne .missing
    jmp short .verified
.verify_flat:
[cpu 386]
    cmp [es:edi + RAM_CELL_0], ax
    jne .missing
    cmp [es:edi + RAM_CELL_1], cx
    je .verified
[cpu 286]
.missing:
    mov cl, bl
    and cl, EXTENDED_RAM_MIB_MASK
    mov ax, ~1
    rol ax, cl
    and bp, ax
.verified:
    dec bx
    jns .verify

    call close_extended_ram

    shr bp, 1                       ; drop the low 1 MB
    xor ax, ax
.count:
    shr bp, 1
    jnc .counted
    add ax, EXTENDED_RAM_MIB_KB
    jmp .count
.counted:
    mov [extended_ram_probe], ax
    mov [extended_ram_gap], bp
    ret

; select_extended_cell - return the pattern of the cell index BX in AX and its
; complement in CX, and make the cell accessible. The low 1 MB has the BIOS in
; EXTENDED_RAM_ROM_BANK and takes the cell of its bank 0 there. A 286 returns
; with the carry flag clear and the base of ES at the 16 KB step of the cell. A
; 386 or later returns with the carry flag set and the address of the step in
; ES:EDI. Trashes DL, SI and ES.
select_extended_cell:
    mov si, bx
    shr si, EXTENDED_RAM_BANK_SHIFT
    mov dl, bl
    shl dl, 4
    or dl, [extended_ram_banks + si] ; address bits 16-23
    cmp dl, EXTENDED_RAM_ROM_BANK
    jne .pattern
    xor dl, dl
.pattern:
    call ram_pattern
    mov cx, ax
    not cx
    cmp word [cpu_probe], CPU_386
    jb load_extended_segment
[cpu 386]
    movzx edi, dl
    shl edi, 16
    mov di, EXTENDED_RAM_STEP
    stc
    ret
[cpu 286]

; load_extended_segment - load the base of ES with LOADALL. DL holds the address
; bits 16-23 and bits 0-15 are EXTENDED_RAM_STEP. All other registers keep
; their values. Returns with the carry flag clear.
load_extended_segment:
    pusha
    mov [loadall_es_bank], dl
    mov [loadall_sp], sp
    xor ax, ax
    mov es, ax
    mov si, loadall_table
    mov di, LOADALL_ADDR
    mov cx, LOADALL_WORDS
    rep movsw
    db 0x0F, 0x05                   ; loadall
.loaded:
    popa
    clc
    ret

; open_extended_ram - unmask A20. A 386 or later also gets the base 0 and a
; limit of 4 GB in ES. Trashes EAX, CX, ES.
open_extended_ram:
    out A20_UNMASK_PORT, al
    cmp word [cpu_probe], CPU_386
    jb .done
[cpu 386]
    mov al, A20_CONTROL_UNMASK
    out A20_CONTROL_PORT, al

    lgdt [flat_gdt_register]
    mov eax, cr0
    or al, CR0_PROTECTION
    mov cr0, eax
    jmp short .protected
.protected:
    mov cx, FLAT_SELECTOR
    mov es, cx
    and al, ~CR0_PROTECTION & 0xFF
    mov cr0, eax
    jmp short .real
.real:
    xor cx, cx
    mov es, cx
[cpu 286]
.done:
    ret

; close_extended_ram - give ES a real mode base and mask A20 on a 386 or later.
; A 286 masks A20 with a CPU reset only and keeps it unmasked. Trashes AL, ES.
close_extended_ram:
    push ds
    pop es
    cmp word [cpu_probe], CPU_386
    jb .done
    mov al, A20_CONTROL_MASK
    out A20_CONTROL_PORT, al
.done:
    ret
[cpu 8086]

; flush_cache - write back and empty the caches of a 486 or later. The next
; reads come from the memory bus.
flush_cache:
    cmp word [cpu_probe], CPU_486
    jb .done
[cpu 486]
    wbinvd
[cpu 8086]
.done:
    ret

; parity_check_off - mask the NMI and turn the parity check off. Keeps the
; state of the check in parity_check_state. Trashes AL.
parity_check_off:
    out NMI_MASK_PORT, al
    in al, SYSTEM_PORT_C
    mov [parity_check_state], al
    mov al, PARITY_CHECK_OFF
    out SYSTEM_PORT_CONTROL, al
    ret

; parity_check_restore - clear a pending parity error, restore the parity
; check of parity_check_off and enable the NMI. The PC-H98 clears the error on
; a read of port B. Its parity check is always on. The other models clear the
; error while the check is off. Trashes AL.
parity_check_restore:
    test byte [parity_check_state], PORT_C_PARITY_CHECK
    jz .clear
    mov al, PARITY_CHECK_ON
    out SYSTEM_PORT_CONTROL, al
.clear:
    in al, SYSTEM_PORT_B
    out NMI_ENABLE_PORT, al
    ret

; detect_e_plane - set e_plane_probe to 1 when the memory at E0000h is the E
; plane. Two tests can prove it. The plane keeps two words of 16-color mode
; over a write of other words in 8-color mode, where a RAM card takes the
; second write. The GRCG puts the tile of the E plane there with a write to the
; blue plane. The reads go to registers, which keeps the expected values out of
; the instruction fetches around a read of an open bus. Clears the words and
; returns to 8-color mode. Trashes AX, BX, CX, DX, ES.
detect_e_plane:
    mov al, MODE2_16_COLORS
    out MODE2_PORT, al
    mov ax, VRAM_INTENSITY_SEG
    mov es, ax
    mov bx, VRAM_PATTERN
    mov dx, bx
    not dx
    mov [es:VRAM_CELL], bx
    mov [es:VRAM_CELL + 2], dx
    mov al, MODE2_8_COLORS
    out MODE2_PORT, al
    mov [es:VRAM_CELL], dx
    mov [es:VRAM_CELL + 2], bx
    mov al, MODE2_16_COLORS
    out MODE2_PORT, al
    mov cx, 1
    mov ax, [es:VRAM_CELL]
    cmp ax, bx
    jne .grcg
    mov ax, [es:VRAM_CELL + 2]
    cmp ax, dx
    je .store
.grcg:
    mov bx, GRCG_TILE_INTENSITY * 0x0101
    mov al, GRCG_ON
    call grcg_start
    call write_vram_cell
    mov al, GRCG_OFF
    out GRCG_MODE_PORT, al
    mov ax, VRAM_INTENSITY_SEG
    mov es, ax
    mov ax, [es:VRAM_CELL]
    cmp ax, bx
    je .store
    xor cx, cx
.store:
    mov [e_plane_probe], cx
    mov ax, VRAM_INTENSITY_SEG
    mov es, ax
    xor ax, ax
    mov [es:VRAM_CELL], ax
    mov [es:VRAM_CELL + 2], ax
    mov al, MODE2_8_COLORS
    out MODE2_PORT, al
    jmp clear_vram_cell

; detect_grcg - set grcg_probe to 1 when one write in the TDW mode of the GRCG
; puts a different tile into each of the planes B, R and G. Turns the GRCG off
; and clears the word. Trashes AX, BX, CX, DX, ES.
detect_grcg:
    call clear_vram_cell
    mov al, GRCG_TILE_WRITE
    call grcg_start
    call write_vram_cell
    mov al, GRCG_OFF
    out GRCG_MODE_PORT, al
    mov bx, GRCG_TILE_BLUE * 0x0101
    mov cx, GRCG_TILE_RED * 0x0101
    mov dx, GRCG_TILE_GREEN * 0x0101
    call compare_vram_cell
    mov [grcg_probe], ax
    jmp clear_vram_cell

; detect_egc - set egc_probe to 1 when one write in the extended mode of the
; EGC replaces a pattern in the planes B, R and G by the foreground color. The
; same write through the GRCG gives the tiles, and without both it changes the
; blue plane only. Returns to the GRCG compatible mode, turns the GRCG off and
; clears the word. Trashes AX, BX, CX, DX, ES.
detect_egc:
    mov bx, EGC_OLD_CONTENT
    call fill_vram_cell
    mov al, GRCG_ON
    call grcg_start
    mov al, MODE2_EGC_UNLOCK
    out MODE2_PORT, al
    mov al, MODE2_EGC_EXTENDED
    out MODE2_PORT, al

    mov dx, EGC_PLANE_PORT
    mov ax, EGC_PLANES_BRG
    out dx, ax
    ; The mask register takes a value while the pattern register is the source.
    mov dx, EGC_SOURCE_PORT
    mov ax, EGC_SOURCE_PATTERN
    out dx, ax
    mov dx, EGC_MASK_PORT
    mov ax, EGC_MASK_ALL
    out dx, ax
    mov dx, EGC_SOURCE_PORT
    mov ax, EGC_SOURCE_FOREGROUND
    out dx, ax
    mov dx, EGC_OPERATION_PORT
    mov ax, EGC_OPERATION_FILL
    out dx, ax
    mov dx, EGC_FOREGROUND_PORT
    mov ax, EGC_FILL_COLOR
    out dx, ax
    xor ax, ax
    mov dx, EGC_BACKGROUND_PORT
    out dx, ax
    mov dx, EGC_SHIFT_PORT
    out dx, ax
    mov dx, EGC_LENGTH_PORT
    mov ax, EGC_LENGTH_WORD
    out dx, ax

    call write_vram_cell

    ; The return to the compatible mode needs all planes enabled.
    mov dx, EGC_PLANE_PORT
    mov ax, EGC_PLANES_ALL
    out dx, ax
    mov al, MODE2_EGC_COMPATIBLE
    out MODE2_PORT, al
    mov al, MODE2_EGC_LOCK
    out MODE2_PORT, al
    mov al, GRCG_OFF
    out GRCG_MODE_PORT, al

    mov bx, 0xFFFF
    xor cx, cx
    mov dx, 0xFFFF
    call compare_vram_cell
    mov [egc_probe], ax
    jmp clear_vram_cell

; grcg_start - write the GRCG mode in AL and the four tiles. Trashes AL.
grcg_start:
    out GRCG_MODE_PORT, al
    mov al, GRCG_TILE_BLUE
    out GRCG_TILE_PORT, al
    mov al, GRCG_TILE_RED
    out GRCG_TILE_PORT, al
    mov al, GRCG_TILE_GREEN
    out GRCG_TILE_PORT, al
    mov al, GRCG_TILE_INTENSITY
    out GRCG_TILE_PORT, al
    ret

; write_vram_cell - write a word to the VRAM cell of the blue plane. Trashes
; AX, ES.
write_vram_cell:
    mov ax, VRAM_BLUE_SEG
    mov es, ax
    mov word [es:VRAM_CELL], VRAM_PATTERN
    ret

; clear_vram_cell - clear the VRAM cell in the planes B, R and G.
; fill_vram_cell - write BX to the VRAM cell in the planes B, R and G. Both
; trash AX, BX, ES.
clear_vram_cell:
    xor bx, bx
fill_vram_cell:
    mov ax, VRAM_BLUE_SEG
    mov es, ax
    mov [es:VRAM_CELL], bx
    mov ax, VRAM_RED_SEG
    mov es, ax
    mov [es:VRAM_CELL], bx
    mov ax, VRAM_GREEN_SEG
    mov es, ax
    mov [es:VRAM_CELL], bx
    ret

; compare_vram_cell - return 1 in AX when the VRAM cell holds BX in the blue,
; CX in the red and DX in the green plane, and 0 otherwise. Trashes ES.
compare_vram_cell:
    mov ax, VRAM_BLUE_SEG
    mov es, ax
    cmp [es:VRAM_CELL], bx
    jne .different
    mov ax, VRAM_RED_SEG
    mov es, ax
    cmp [es:VRAM_CELL], cx
    jne .different
    mov ax, VRAM_GREEN_SEG
    mov es, ax
    cmp [es:VRAM_CELL], dx
    jne .different
    mov ax, 1
    ret
.different:
    xor ax, ax
    ret

; draw_information - draw the information screen. Trashes all general
; registers and ES.
draw_information:
    call clear_screen
    mov bx, information_texts
    mov cx, information_texts_end
    call draw_texts

    mov bx, information_rows
    mov dx, text_position(ROW_INFORMATION, 0)
.row:
    call draw_information_row
    add dx, TEXT_COLUMNS * 2
    add bx, ROW_SIZE
    cmp bx, information_rows_end
    jb .row

    call draw_ram_map
    jmp draw_hints

; draw_texts - draw the texts of the table from BX up to CX. An entry holds the
; text offset and the address of a string. Trashes AX, BX, SI, DI, ES.
draw_texts:
    mov ax, [bx]
    mov [cursor], ax
    mov si, [bx + 2]
    call print_string
    add bx, 4
    cmp bx, cx
    jb draw_texts
    ret

; draw_information_row - draw the entry BX of information_rows at the text
; offset DX. Trashes AX, CX, SI, DI, ES.
draw_information_row:
    mov ax, dx
    add ax, COLUMN_LABEL * 2
    mov [cursor], ax
    mov si, [bx + ROW_LABEL]
    call print_string

    mov ax, dx
    add ax, COLUMN_PROBE * 2
    mov [cursor], ax
    mov si, [bx + ROW_PROBE_VALUE]
    mov ax, [si]
    call [bx + ROW_PROBE_PRINT]

    mov ax, dx
    add ax, COLUMN_BIOS * 2
    mov [cursor], ax
    mov si, [bx + ROW_BIOS_VALUE]
    mov ax, [si]
    call [bx + ROW_BIOS_PRINT]

    mov ax, dx
    add ax, COLUMN_RESULT * 2
    mov [cursor], ax
    mov si, [bx + ROW_PROBE_VALUE]
    mov ax, [si]
    mov si, [bx + ROW_BIOS_VALUE]
    xor ax, [si]
    test ax, [bx + ROW_MATCH_BITS]
    jz .match
    mov byte [text_attribute], TEXT_ATTR_REVERSE
    mov si, str_mismatch
    call print_string
    mov byte [text_attribute], TEXT_ATTR_NORMAL
    ret
.match:
    mov si, str_match
    jmp print_string

; draw_ram_map - draw the address, the marks of the steps and the state of
; every 128 KB bank of ram_map. Trashes all general registers and ES.
draw_ram_map:
    xor bx, bx                      ; step
    xor dx, dx                      ; column offset of the bank
.bank:
    mov ax, text_position(ROW_RAM_MAP_HEADER, COLUMN_LABEL)
    add ax, dx
    mov [cursor], ax
    mov al, bl
    shr al, 1
    shr al, 1
    add al, '0'
    call print_character
    mov si, str_bank_address
    call print_string

    mov ax, text_position(ROW_RAM_MAP_MARKS, COLUMN_LABEL)
    add ax, dx
    mov [cursor], ax
    xor cx, cx                      ; CH = steps with RAM
.step:
    mov al, '-'
    cmp byte [ram_map + bx], 0
    je .mark
    mov al, '#'
    inc ch
.mark:
    call print_character
    inc bx
    inc cl
    cmp cl, RAM_BANK_STEPS
    jb .step

    mov ax, text_position(ROW_RAM_MAP_STATE, COLUMN_LABEL)
    add ax, dx
    mov [cursor], ax
    mov si, str_bank_ram
    cmp ch, RAM_BANK_STEPS
    je .state
    mov byte [text_attribute], TEXT_ATTR_REVERSE
    mov si, str_bank_partial
    or ch, ch
    jnz .state
    mov si, str_bank_missing
.state:
    call print_string
    mov byte [text_attribute], TEXT_ATTR_NORMAL
    add dx, RAM_MAP_BANK_COLUMNS * 2
    cmp bx, RAM_STEPS
    jb .bank
    ret

; draw_hints - draw a hint for RAM above a gap, for a BIOS RAM size that
; differs from the RAM found, for a memory switch with an invalid size or a
; size that differs from this boot, and for extended RAM above a gap. Trashes
; AX, BX, CX, SI, DI, ES.
draw_hints:
    mov word [cursor], text_position(ROW_HINTS, COLUMN_LABEL)

    mov ax, [ram_probe]
    mov cl, RAM_STEP_KB_SHIFT
    shr ax, cl
    mov bx, ax
.gap:
    cmp bx, RAM_STEPS
    jae .gap_done
    cmp byte [ram_map + bx], 0
    jne .gap_found
    inc bx
    jmp .gap
.gap_found:
    mov si, str_hint_gap
    call print_hint
.gap_done:

    mov ax, [ram_probe]
    and ax, ~(RAM_SIZE_UNIT_KB - 1) & 0xFFFF
    mov si, str_hint_less
    cmp [ram_bios], ax
    jb .size
    mov si, str_hint_more
    je .switch
.size:
    call print_hint
.switch:
    mov ax, [ram_switch]
    mov si, str_hint_invalid
    test ax, RAM_SIZE_INVALID
    jnz .switch_hint
    cmp ax, [ram_bios]
    je .extended
    mov si, str_hint_switch
.switch_hint:
    call print_hint
.extended:
    cmp word [extended_ram_gap], 0
    je .done
    mov si, str_hint_extended
    call print_hint
.done:
    ret

; open_information - make the information screen the current screen.
open_information:
    mov word [current_screen], information_screen
    ret

; open_menu - make the RAM size menu the current screen and put the cursor on
; the size of the RAM found. Trashes AX, CL, ES.
open_menu:
    mov word [current_screen], menu_screen
    mov ax, [ram_probe]
    mov cl, RAM_SIZE_UNIT_SHIFT
    shr ax, cl
    jz .store
    dec ax
.store:
    mov [menu_cursor], al
    jmp read_ram_switch

; menu_up - put the cursor on the next smaller size.
menu_up:
    cmp byte [menu_cursor], 0
    je .done
    dec byte [menu_cursor]
.done:
    ret

; menu_down - put the cursor on the next larger size.
menu_down:
    cmp byte [menu_cursor], RAM_SIZE_640K
    jae .done
    inc byte [menu_cursor]
.done:
    ret

; menu_digit - put the cursor on the size of the digit key with the scan code AL
; and write the size. Trashes all general registers and ES.
menu_digit:
    sub al, SCAN_CODE_1
    mov [menu_cursor], al
    call draw_menu

; menu_write - write the size at the cursor to memory switch 3 and show the
; result. A size above the RAM found needs a confirmation. Trashes all general
; registers and ES.
menu_write:
    mov al, [menu_cursor]
    call ram_size_kilobytes
    cmp ax, [ram_probe]
    jbe .write
    mov si, str_confirm
    mov bx, str_confirm_keys
    call ask_key
    cmp al, SCAN_CODE_Y
    jne .done
.write:
    call write_ram_switch
    pushf
    call read_ram_switch
    call draw_menu
    popf
    jne .failed
    mov si, str_written
    in al, SYSTEM_PORT_A
    test al, PORT_A_SWITCH_2_5
    jz .ask
    mov si, str_written_reset
.ask:
    mov bx, str_restart_keys
    call ask_key
    cmp al, SCAN_CODE_R
    je restart_machine
.done:
    ret
.failed:
    mov si, str_write_failed
    mov bx, str_failed_keys
    mov byte [text_attribute], TEXT_ATTR_REVERSE

; ask_key - show the strings at SI and BX as the message of the menu and return
; the scan code of the next key in AL. The string at SI takes text_attribute,
; which is normal again on return. Trashes AH, SI, DI, ES.
ask_key:
    mov word [cursor], text_position(ROW_MENU_MESSAGE, COLUMN_LABEL)
    call print_hint
    mov byte [text_attribute], TEXT_ATTR_NORMAL
    mov si, bx
    call print_hint
    jmp read_key

; write_ram_switch - write the size at menu_cursor to bits 0-2 of memory switch
; 3. The switches are write protected again right after the write. Returns the
; zero flag set when the switch holds the new value. Trashes AX, ES.
write_ram_switch:
    mov ax, TEXT_VRAM_SEG
    mov es, ax
    cli
    mov al, MODE1_SWITCH_PERMIT
    out MODE1_PORT, al
    mov ah, [es:MEMORY_SWITCH_3_OFFSET]
    and ah, ~RAM_SIZE_MASK & 0xFF
    or ah, [menu_cursor]
    mov [es:MEMORY_SWITCH_3_OFFSET], ah
    mov al, MODE1_SWITCH_PROTECT
    out MODE1_PORT, al
    sti
    cmp [es:MEMORY_SWITCH_3_OFFSET], ah
    ret

; restart_machine - cold start the machine. A 286 or later gets a CPU reset and
; keeps its CPU type. The jump to the reset vector starts an 8086 or V30, and a
; machine that ignores the CPU reset port. The code at the reset vector can read
; SHUT0 and SHUT1 too, for example on a machine with both a V30 and a 286.
restart_machine:
    cli
    mov al, SHUT0_ON
    out SYSTEM_PORT_CONTROL, al
    mov al, SHUT1_ON
    out SYSTEM_PORT_CONTROL, al
    cmp word [cpu_probe], CPU_286
    jb .jump
    mov al, CPU_RESET_286
    out CPU_RESET_PORT, al
    xor cx, cx
.wait:
    loop .wait
.jump:
    jmp RESET_VECTOR_SEG:0

; draw_menu - draw the RAM size menu. Trashes all general registers and ES.
draw_menu:
    call clear_screen
    mov bx, menu_texts
    mov cx, menu_texts_end
    call draw_texts

    mov word [cursor], text_position(ROW_MENU_SWITCH, COLUMN_PROBE)
    mov ax, [ram_switch]
    call print_ram_size
    mov word [cursor], text_position(ROW_MENU_FOUND, COLUMN_PROBE)
    mov ax, [ram_probe]
    call print_ram_size
    mov word [cursor], text_position(ROW_MENU_BIOS, COLUMN_PROBE)
    mov ax, [ram_bios]
    call print_ram_size

    mov word [cursor], text_position(ROW_MENU_DIP_SWITCH, COLUMN_PROBE)
    mov si, str_on
    in al, SYSTEM_PORT_A
    test al, PORT_A_SWITCH_2_5
    jz .switch
    mov si, str_off
    call print_string
    mov word [cursor], text_position(ROW_MENU_WARNING, COLUMN_LABEL)
    mov byte [text_attribute], TEXT_ATTR_REVERSE
    mov si, str_warning_reset
    call print_hint
    mov si, str_warning_keep
.switch:
    call print_string
    mov byte [text_attribute], TEXT_ATTR_NORMAL

    xor bx, bx                      ; size field
    mov dx, text_position(ROW_MENU_SIZES, COLUMN_LABEL)
.size:
    mov [cursor], dx
    mov al, ' '
    cmp bl, [menu_cursor]
    jne .mark
    mov byte [text_attribute], TEXT_ATTR_REVERSE
    mov al, '>'
.mark:
    call print_character
    mov al, bl
    add al, '1'
    call print_character
    mov si, str_size_separator
    call print_string
    mov al, bl
    call ram_size_kilobytes
    mov cx, ax
    call print_ram_size
    mov byte [text_attribute], TEXT_ATTR_NORMAL
    cmp cx, [ram_switch]
    jne .next
    mov si, str_stored
    call print_string
.next:
    add dx, TEXT_COLUMNS * 2
    inc bx
    cmp bl, RAM_SIZE_640K
    jbe .size
    ret

; print_hint - print the string at SI and set the cursor to the next row.
; Trashes AX, DI, ES.
print_hint:
    push word [cursor]
    call print_string
    pop ax
    add ax, TEXT_COLUMNS * 2
    mov [cursor], ax
    ret

; print_probed_cpu - print the name of the CPU value AX. Trashes AX, SI, DI,
; ES.
print_probed_cpu:
    mov si, cpu_probe_names
    jmp print_name

; print_bios_cpu - print the name of the CPU value AX in the precision of the
; BIOS work area. Trashes AX, SI, DI, ES.
print_bios_cpu:
    mov si, cpu_bios_names
    jmp print_name

; print_yes_no - print no for 0 and yes for 1 in AX. Trashes AX, SI, DI, ES.
print_yes_no:
    mov si, yes_no_names

; print_name - print the string with the index AX of the table at SI. Trashes
; AX, SI, DI, ES.
print_name:
    shl ax, 1
    add si, ax
    mov si, [si]
    jmp print_string

; print_ram_size - print the RAM size AX in KB, or the field of an invalid
; size. Trashes AX, SI, DI, ES.
print_ram_size:
    test ax, RAM_SIZE_INVALID
    jnz .invalid
    call print_number
    mov si, str_kilobytes
    jmp print_string
.invalid:
    push ax
    mov si, str_invalid
    call print_string
    pop ax
    and ax, RAM_SIZE_MASK

; print_number - print AX as an unsigned decimal number. Trashes AX, DI, ES.
print_number:
    push bx
    push cx
    push dx
    mov bx, 10
    xor cx, cx
.divide:
    xor dx, dx
    div bx
    push dx
    inc cx
    or ax, ax
    jnz .divide
.digit:
    pop ax
    add al, '0'
    call print_character
    loop .digit
    pop dx
    pop cx
    pop bx
    ret

; print_string - print the string at SI. Trashes AX, SI, DI, ES.
print_string:
    lodsb
    or al, al
    jz .done
    call print_character
    jmp print_string
.done:
    ret

; print_character - write the character AL with text_attribute at the text
; offset cursor and advance the cursor. Trashes AX, DI, ES.
print_character:
    mov di, TEXT_VRAM_SEG
    mov es, di
    mov di, [cursor]
    xor ah, ah
    mov [es:di], ax
    mov al, [text_attribute]
    mov [es:di + TEXT_ATTR_OFFSET], ax
    add word [cursor], 2
    ret

; clear_screen - clear the text and set every attribute to normal. Trashes AX,
; CX, DI, ES.
clear_screen:
    mov ax, TEXT_VRAM_SEG
    mov es, ax
    xor di, di
    mov cx, TEXT_COLUMNS * TEXT_ROWS
    mov ax, ' '
    rep stosw
    mov di, TEXT_ATTR_OFFSET
    mov cx, TEXT_COLUMNS * TEXT_ROWS
    mov ax, TEXT_ATTR_NORMAL
    rep stosw
    ret

; Data

information_rows:
    dw str_label_cpu,       cpu_probe,     print_probed_cpu, cpu_bios,     print_bios_cpu, MATCH_ALL
    dw str_label_ram,       ram_probe,     print_ram_size,   ram_bios,     print_ram_size, MATCH_ALL
    dw str_label_switch,    ram_switch,    print_ram_size,   ram_bios,     print_ram_size, MATCH_ALL
    dw str_label_extended,  extended_ram_probe, print_ram_size, extended_ram_bios, print_ram_size, MATCH_MIB
    dw str_label_e_plane,   e_plane_probe, print_yes_no,     e_plane_bios, print_yes_no,   MATCH_ALL
    dw str_label_grcg,      grcg_probe,    print_yes_no,     grcg_bios,    print_yes_no,   MATCH_ALL
    dw str_label_egc,       egc_probe,     print_yes_no,     egc_bios,     print_yes_no,   MATCH_ALL
information_rows_end:
%if (information_rows_end - information_rows) / ROW_SIZE > ROW_RAM_MAP_TITLE - ROW_INFORMATION - 1
%error "the information rows reach the RAM map"
%endif

information_texts:
    dw text_position(ROW_TITLE, COLUMN_LABEL), str_title
    dw text_position(ROW_HEADER, COLUMN_PROBE), str_header_probe
    dw text_position(ROW_HEADER, COLUMN_BIOS), str_header_bios
    dw text_position(ROW_RAM_MAP_TITLE, COLUMN_LABEL), str_ram_map_title
    dw text_position(ROW_KEYS, COLUMN_LABEL), str_keys
information_texts_end:

menu_texts:
    dw text_position(ROW_TITLE, COLUMN_LABEL), str_menu_title
    dw text_position(ROW_MENU_SWITCH, COLUMN_LABEL), str_label_switch
    dw text_position(ROW_MENU_FOUND, COLUMN_LABEL), str_label_found
    dw text_position(ROW_MENU_BIOS, COLUMN_LABEL), str_label_bios
    dw text_position(ROW_MENU_DIP_SWITCH, COLUMN_LABEL), str_label_dip_switch
    dw text_position(ROW_MENU_SELECT, COLUMN_LABEL), str_menu_select
    dw text_position(ROW_KEYS, COLUMN_LABEL), str_menu_keys
menu_texts_end:

information_screen: dw draw_information, information_keys, information_keys_end
menu_screen:        dw draw_menu, menu_keys, menu_keys_end

information_keys:
    db SCAN_CODE_R
    dw detect_hardware
    db SCAN_CODE_M
    dw open_menu
information_keys_end:

menu_keys:
    db SCAN_CODE_UP
    dw menu_up
    db SCAN_CODE_DOWN
    dw menu_down
    db SCAN_CODE_RETURN
    dw menu_write
    db SCAN_CODE_ESC
    dw open_information
%assign digit 0
%rep RAM_SIZE_640K + 1
    db SCAN_CODE_1 + digit
    dw menu_digit
%assign digit digit + 1
%endrep
menu_keys_end:

cpu_probe_names:    dw str_8086, str_v30, str_286, str_386, str_486
cpu_bios_names:     dw str_8086, str_v30, str_286, str_386_later, str_386_later, str_unknown
yes_no_names:       dw str_no, str_yes

extended_ram_banks: db 0, 1, 2, 4, 8, 15 ; 64 KB banks of a MiB with a cell
extended_ram_banks_end:

; Global descriptor table with the flat data segment.
    alignb 2, db 0
flat_gdt:
    dw 0, 0, 0, 0
    dw 0xFFFF, 0x0000, 0x9300, 0x00CF   ; base 0, limit 4 GB, writable data
flat_gdt_end:
flat_gdt_register:
    dw flat_gdt_end - flat_gdt - 1
    dd PROGRAM_SEG * 16 + flat_gdt

; LOADALL table. The descriptors hold address bits 0-15, address bits 16-23
; with the access byte, and the limit.
loadall_table:
    dw 0, 0, 0                      ; internal registers
    dw LOADALL_MSW_REAL
    times 7 dw 0                    ; internal registers
    dw 0                            ; TR
    dw LOADALL_FLAGS
    dw load_extended_segment.loaded ; IP
    dw 0                            ; LDTR
    dw PROGRAM_SEG, PROGRAM_SEG, PROGRAM_SEG, 0 ; DS, SS, CS, ES
    dw 0, 0, 0                      ; DI, SI, BP
loadall_sp:
    dw 0
    dw 0, 0, 0, 0                   ; BX, DX, CX, AX
    dw EXTENDED_RAM_STEP            ; ES
loadall_es_bank:
    dw LOADALL_DATA_ACCESS, LOADALL_LIMIT
%rep 3                                  ; CS, SS, DS
    dw (PROGRAM_SEG << 4) & 0xFFFF, LOADALL_DATA_ACCESS | (PROGRAM_SEG >> 12), LOADALL_LIMIT
%endrep
    dw 0, 0, LOADALL_LIMIT          ; GDTR
    dw 0, LOADALL_LDT_ACCESS, LOADALL_LIMIT ; LDTR
    dw 0, 0, LOADALL_IDT_LIMIT      ; IDTR
    dw 0, LOADALL_TASK_ACCESS, LOADALL_LIMIT ; TR
%if $ - loadall_table != LOADALL_WORDS * 2
%error "the LOADALL table has a wrong size"
%endif

str_hires:          db "HIGH RESOLUTION MODE. START THE MACHINE IN NORMAL MODE.", 0
str_title:          db "PC-98 hardware information", 0
str_header_probe:   db "Hardware", 0
str_header_bios:    db "BIOS work area", 0
str_label_cpu:      db "CPU", 0
str_label_ram:      db "Conventional RAM", 0
str_label_switch:   db "RAM in memory switch 3", 0
str_label_extended: db "Extended RAM", 0
str_label_e_plane:  db "16 colors", 0
str_label_grcg:     db "GRCG", 0
str_label_egc:      db "EGC", 0
str_match:          db "ok", 0
str_mismatch:       db " MISMATCH ", 0
str_8086:           db "8086", 0
str_v30:            db "V30", 0
str_286:            db "80286", 0
str_386:            db "80386", 0
str_486:            db "80486+", 0
str_386_later:      db "80386+", 0
str_unknown:        db "unknown", 0
str_no:             db "no", 0
str_yes:            db "yes", 0
str_kilobytes:      db " KB", 0
str_invalid:        db "invalid, ", 0
str_ram_map_title:  db "RAM found in each 128 KB bank, # = 16 KB of RAM, - = missing", 0
str_bank_address:   db "0000h", 0
str_bank_ram:       db "RAM", 0
str_bank_partial:   db "partial", 0
str_bank_missing:   db "missing", 0
str_hint_gap:       db "RAM above a gap is unusable. Check the address setting of the RAM card.", 0
str_hint_less:      db "The BIOS uses less RAM than found. Memory switch 3 sets the size.", 0
str_hint_more:      db "The BIOS uses more RAM than found. Check the RAM and memory switch 3.", 0
str_hint_invalid:   db "Memory switch 3 holds an invalid RAM size.", 0
str_hint_switch:    db "Memory switch 3 differs from this boot. Its value applies after a reset.", 0
str_hint_extended:  db "Extended RAM above a gap is unusable. Check the address of the RAM card.", 0
str_keys:           db "R: run the detection again   M: set the conventional RAM size", 0
str_menu_title:     db "Conventional RAM size", 0
str_label_found:    db "RAM found", 0
str_label_bios:     db "RAM used in this boot", 0
str_label_dip_switch: db "DIP SW 2-5", 0
str_on:             db "ON", 0
str_off:            db "OFF", 0
str_warning_reset:  db "DIP SW 2-5 is OFF. The BIOS resets the size at the next boot.", 0
str_warning_keep:   db "Set DIP SW 2-5 to ON to keep the size.", 0
str_menu_select:    db "New size for memory switch 3", 0
str_size_separator: db ": ", 0
str_stored:         db "  stored", 0
str_menu_keys:      db "Up, Down: select   RETURN: write   1-5: select and write   ESC: back", 0
str_confirm:        db "The size is above the RAM found. Write it?", 0
str_confirm_keys:   db "Y: write   Any other key: cancel", 0
str_written:        db "The size is stored. It applies after a restart.", 0
str_written_reset:  db "The size is stored. The BIOS resets it at the next boot.", 0
str_restart_keys:   db "R: restart the machine   Any other key: back to the menu", 0
str_write_failed:   db "WRITE FAILED. Memory switch 3 does not hold the new size.", 0
str_failed_keys:    db "Any key: back to the menu", 0

text_attribute:     db TEXT_ATTR_NORMAL

program_end:

; Variables after the loaded image.
absolute program_end - $$
    alignb 2
cursor:             resw 1              ; text offset of the next character
current_screen:     resw 1
cpu_probe:          resw 1
cpu_bios:           resw 1
ram_probe:          resw 1              ; KB
ram_switch:         resw 1              ; KB
ram_bios:           resw 1              ; KB
extended_ram_probe: resw 1              ; KB
extended_ram_bios:  resw 1              ; KB
extended_ram_gap:   resw 1              ; bits
e_plane_probe:      resw 1
e_plane_bios:       resw 1
grcg_probe:         resw 1
grcg_bios:          resw 1
egc_probe:          resw 1
egc_bios:           resw 1
parity_check_state: resb 1
menu_cursor:        resb 1              ; size field of memory switch 3
ram_map:            resb RAM_STEPS
variables_end:

%if variables_end + STACK_BYTES > STACK_TOP || PROGRAM_LOAD_END + STACK_BYTES > STACK_TOP
%error "the program reaches the stack"
%endif
