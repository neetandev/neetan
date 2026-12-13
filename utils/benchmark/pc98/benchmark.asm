; Dhrystone Benchmark Version 2.1, NASM port for NEC PC-98.
; Licensed under MIT-0.
;
; Translated from dhry.p (Pascal, Reinhold P. Weicker, 1988).
;
; The program is a self-contained bootable image. The disk geometry is
; selected at assembly time via -DFDD_TYPE=2DD or -DFDD_TYPE=2HD; both
; layouts boot the same payload:
;   - PC-98 BIOS loads the first sector (256 B for 2DD, 1024 B for 2HD)
;     to 1FC0:0000 (this IPL).
;   - The IPL reads the remaining sectors of the first part from the floppy
;     via INT 1Bh to 1FC0, up to PROGRAM_LOAD_END, the end of the code and
;     data of the first part rounded up to whole sectors. The first part fills
;     TOTAL_SECTORS sectors from cylinder 0 on. The second part follows on the
;     disk from cylinder PART2_CYLINDER on and goes to 1FC0:PART2_ADDRESS,
;     past the BSS of the first part.
;   - Control transfers to main_entry at the byte after the IPL pad
;     (offset 0x0100 for 2DD, 0x0400 for 2HD).
;   - The program runs without an OS, halts via cli/hlt loop when finished.
;   - The Dhrystone run fills the first result page. A key press then starts
;     the timing tests, which fill the next RESULT_TIMING_PAGES pages. Before
;     it halts, the program saves the RESULT_PAGES pages to its own disk.
;     Cylinder 6, head 0, sector 1 holds a directory with the format magic
;     and the run count. Run n is saved as ASCII in slot
;     (n - 1) mod RESULT_SLOTS. A slot fills both heads of three cylinders on
;     2HD and of six cylinders on 2DD, from cylinder 7 + slot *
;     RESULT_SLOT_CYLINDERS on. The pages collect in RAM at RESULT_SEG:0000.
;     read_results.py prints the saved runs of an image.
;
; Calling convention (Borland Turbo Pascal style):
;   - Arguments pushed left-to-right.
;   - Callee removes them via "ret n".
;   - 16-bit values returned in AX. 32-bit in DX:AX. Booleans/enums in AL.
;   - var (reference) parameters pass a near 16-bit offset.
;   - All near pointers; the entire program lives in segment CS = DS = ES = SS.

[bits 16]
[cpu 8086]
[org 0x0000]

; Constants

TEXT_VRAM_SEG       equ 0xA000
TEXT_ATTR_OFFSET    equ 0x2000
TEXT_COLS           equ 80
TEXT_ROWS           equ 25
TEXT_ATTR           equ 0xE1            ; normal-intensity readable text

BIOS_BOOT_DAUA_ADDR equ 0x0584          ; BDA byte: boot DAUA passed by BIOS
BIOS_FLAG0_ADDR     equ 0x0500          ; BDA byte: bit 0 = 0 on PC-9801/E/F/M
BIOS_FLAG1_ADDR     equ 0x0501          ; BDA byte: bits 0-2 = RAM size in 128 KB steps
BIOS_FLAG0_LATER    equ 0x01
BIOS_FLAG1_NOT_FIRST equ 0x20           ; 0 on the first PC-9801
BIOS_FLAG1_U        equ 0x10            ; the PC-9801U
BIOS_FLAG1_HIRES    equ 0x08            ; hi-res mode
BIOS_RAM_SIZE_MASK  equ 0x07
BIOS_RAM_SIZE_384K  equ 2
; The program at 1FC00h to 2FBFFh and the timing segment at 30000h to 3FFFFh
; need 256 KB of RAM.
BIOS_RAM_SIZE_MINIMUM equ 1
%define MINIMUM_RAM_TEXT "256"
BIOS_RAM_SIZE_640K  equ 4
HIRES_TEXT_SEG      equ 0xE000          ; text RAM in hi-res mode

; Bits of hardware: the optional devices that detect_hardware found.
HW_GRCG             equ 0x01
HW_PAGE1            equ 0x02
HW_E_PLANE          equ 0x04            ; 16-color board with the E plane
HW_CG_WINDOW        equ 0x08
HW_GAIJI            equ 0x10            ; gaiji RAM through ports A1h to A9h
HW_EGC              equ 0x20
HW_DOT_ACCESS       equ 0x40            ; kanji CG dot access mode
HW_GDC_5MHZ         equ 0x80            ; the graphics GDC runs at 5 MHz

%ifndef FDD_TYPE
%define FDD_TYPE 2DD
%endif

%ifidn FDD_TYPE, 2DD
SECTOR_SIZE         equ 256
SECTOR_SIZE_CODE    equ 1               ; PC-98 INT 1Bh "N": 128 << N = 256
TOTAL_SECTORS       equ 64              ; 16384 / 256 = 64 sectors total program
SECTORS_PER_TRACK   equ 16
%elifidn FDD_TYPE, 2HD
SECTOR_SIZE         equ 1024
SECTOR_SIZE_CODE    equ 3               ; PC-98 INT 1Bh "N": 128 << N = 1024
TOTAL_SECTORS       equ 16              ; 16384 / 1024 = 16 sectors total program
SECTORS_PER_TRACK   equ 8
%else
%error "FDD_TYPE must be 2DD or 2HD"
%endif

; Bytes the IPL reads into the offsets from %1 up to %2: the part below the
; program end, rounded up to whole sectors.
PROGRAM_LOAD_END    equ ((program_end - $$ + SECTOR_SIZE - 1) / SECTOR_SIZE) * SECTOR_SIZE
%define ipl_load_bytes(from, to) (PROGRAM_LOAD_END <= (from) ? 0 : (PROGRAM_LOAD_END >= (to) ? (to) - (from) : PROGRAM_LOAD_END - (from)))

; Pascal enum (Ident1..Ident5) -> 0..4.
IDENT1              equ 0
IDENT2              equ 1
IDENT3              equ 2
IDENT4              equ 3
IDENT5              equ 4

; RecordType layout (36 bytes, only Ident1 variant ever used):
REC_PointerComp     equ 0               ; word
REC_Discr           equ 2               ; byte
REC_EnumComp        equ 3               ; byte (aliases Char1Comp / Enum2Comp)
REC_IntComp         equ 4               ; word (aliases Char2Comp / first 2 bytes of String2Comp)
REC_StringComp      equ 6               ; 30 bytes
REC_SIZE            equ 36

; Dhrystone timing (100 Hz PC-98 interval timer).
BenchmarkTicks       equ 1000           ; 10 seconds at 100 Hz
VaxDhrystonesPerSec  equ 1757           ; VAX 11/780, nominal 1 MIPS

; Ports of the timing tests.
SYSTEM_PORT_B        equ 0x42           ; i8255 port B, bit 5 = 8 MHz clock lineage
PORT_B_CLOCK_8MHZ    equ 0x20
PIT_COUNTER0_PORT    equ 0x71
PIT_CONTROL_PORT     equ 0x77
PIT_COUNTER0_MODE0   equ 0x30           ; counter 0, LSB then MSB, mode 0, binary
PIT_COUNTER0_MODE2   equ 0x34           ; counter 0, LSB then MSB, mode 2, binary
PIT_COUNTER0_LATCH   equ 0x00
GDC_STATUS_PORT      equ 0xA0
GDC_STATUS_VSYNC     equ 0x20
GRCG_MODE_PORT       equ 0x7C           ; 0 = GRCG off
GRAPHICS_DRAW_PAGE_PORT equ 0xA6        ; 0 = page 0

; PIT input clock divided by 100, per clock lineage.
PIT_HZ_DIV100_10MHZ  equ 24576          ; 2.4576 MHz
PIT_HZ_DIV100_8MHZ   equ 19968          ; 1.9968 MHz

; Timing measurement. Every cell runs a long and a short form of one
; loop TIMING_REPS times and divides the difference of the PIT counts by the
; difference of the iterations. The fixed overhead of a run cancels out.
TIMING_REPS          equ 8
VSYNC_FRAMES         equ 16
EXEC_BLOCK_INSNS     equ 4096           ; instructions in a generated block
EXEC_LONG            equ 4096
EXEC_SHORT           equ 1024
RAM_LONG             equ 4096
RAM_SHORT            equ 1024
SLOW_LONG            equ 4096
SLOW_SHORT           equ 512
TRAM_LONG            equ 2048
TRAM_SHORT           equ 512
MOVSW_DESTINATION    equ 0x4000         ; destination offset of the MOVSW test
CELL_WIDTH           equ 7

; Clocks of one DIV BX with DX:AX = 1 and BX = 1 in the generated block,
; measured on the clock-exact cores of Neetan. The block runs from a full
; prefetch queue and does not depend on bus waits. The 8086 runs a shorter
; block to keep a timed run below 65536 PIT counts at 2 CPU clocks per count.
DIV_BX_CLOCKS_8086   equ 147
DIV_BX_CLOCKS_V30    equ 28
DIV_BX_CLOCKS_286    equ 22
DIV_BX_CLOCKS_386    equ 22             ; Intel 80386 manual, DIV r16
DIV_BX_CLOCKS_486    equ 24             ; Intel 80486 manual, DIV r16
DIV_LONG_8086        equ 512
DIV_SHORT_8086       equ 128

; Micro tests. Every test runs an unrolled block of a group of instructions
; in on-board RAM. The iterations of a test fit the slowest group on the 8086.
MICRO_LONG_FAST      equ 2048
MICRO_LONG_SLOW      equ 512
MICRO_LONG_SLOWEST   equ 256
MICRO_LONG_MEDIUM    equ 1024
MICRO_SHORT_DIVISOR_SHIFT equ 2         ; short run = long run / 4
MICRO_DATA           equ 0xE000         ; even data word of 1
MICRO_ODD_DATA       equ MICRO_DATA + 3 ; odd data word of 1
MICRO_WRITE_OFFSET   equ 0x100          ; DI = MICRO_DATA + this
MICRO_ENTRY_SIZE     equ 8
MICRO_LABEL_WIDTH    equ 27
MICRO_SECOND_LABEL_WIDTH equ 31
MICRO_COLUMN_GAP     equ 2

; Display memory tests. Every group accesses ES:0000 of a region.
DISPLAY_RAM_SEG      equ 0x3E20         ; on-board RAM 3E200h

; Refresh histograms. Every histogram times single runs of the fetch block.
HISTOGRAM_SAMPLES    equ 256
HISTOGRAM_BINS       equ 32
HISTOGRAM_BINS_PER_ROW equ 16
HISTOGRAM_BIN_COLUMNS equ 4             ; print columns of one bin
HISTOGRAM_INDENT_COLUMNS equ 14         ; print columns of "N=nnn c0=nnnnn"
HISTOGRAM_SHORT_RUN  equ 64
HISTOGRAM_LONG_RUN   equ 96
HISTOGRAM_LFSR_SEED  equ 0xACE1
HISTOGRAM_LFSR_TAPS  equ 0xB400         ; x^16 + x^14 + x^13 + x^11 + 1

; Instruction words of the generated blocks (little endian).
INSN_DIV_BX          equ 0xF3F7         ; div bx
INSN_MOV_BX_AX       equ 0xD88B         ; mov bx, ax
INSN_IN_AL_42        equ 0x42E4         ; in al, 0x42
OPCODE_RETF          equ 0xCB
OPCODE_RET           equ 0xC3

; Constants of the timing pages.
PART2_PAGES          equ 19
TEST_ENTRY_SIZE      equ 14             ; a micro test entry, flags, AX and DX
TEST_FLAGS           equ 8
TEST_NEEDS           equ 9              ; HW_* bits of the devices of the test
TEST_AX              equ 10
TEST_DX              equ 12
CELL_AX_FROM_MEMORY  equ 0x02           ; AX is the word at ES:0 of the column
CELL_AX_FROM_PORT    equ 0x08           ; AL is read from the port in the DX field
CELL_KANJI_DOT       equ 0x10           ; kanji CG in dot access mode
CELL_AT_VSYNC        equ 0x20           ; the runs start at the VSYNC rising edge
CELL_AT_DISPLAY      equ 0x40           ; the runs start 10 ms after the VSYNC rising edge
CELL_ANALOG          equ 0x80           ; 16-color mode, only with the E plane
COLUMN_LABEL         equ 0
COLUMN_SEG           equ 2
COLUMN_GRCG          equ 4
COLUMN_FLAGS         equ 5
COLUMN_SIZE          equ 6
MICRO_LONG_HEAVY     equ 128
MICRO_LONG_RASTER    equ 64             ; a run stays inside the vertical blanking
INTA_SAMPLES         equ 128
DISPLAY_TEXT_SEG     equ 0xA100         ; char plane past the 25 visible rows
DISPLAY_VRAM_SEG     equ 0xAFD0         ; blue plane past the 400 visible lines
VRAM_INTENSITY_SEG   equ 0xE7D0
CG_WINDOW_SEG        equ 0xA400
OPEN_BUS_SEG         equ 0xC000
GRCG_TILE_PORT       equ 0x7E
GRCG_TILE_COUNT      equ 4
GRCG_TDW             equ 0x80           ; GRCG on, TDW writes and TCR reads, all planes
GRCG_RMW             equ 0xC0
PIC_COMMAND_PORT     equ 0x00
PIC_MASK_PORT        equ 0x02
PIC_OCW3_READ_IRR    equ 0x0A
PIC_EOI              equ 0x20
PIC_ONLY_IRQ0        equ 0xFE           ; IMR with every line but IRQ 0 masked
PIC_IRQ0             equ 0x01
INT08_VECTOR         equ 0x08 * 4
GRAPHICS_GDC_DATA_PORT equ 0xA2         ; write: command
GRAPHICS_GDC_PARAMETER_PORT equ 0xA0    ; write: parameter
GDC_BLANK            equ 0x0C           ; BCTRL: display blanked
GDC_DISPLAY          equ 0x0D           ; BCTRL: display on
GDC_CSRW             equ 0x49
GDC_FIGS             equ 0x4C
GDC_FIGD             equ 0x6C
GDC_STATUS_FIFO_EMPTY equ 0x04
GDC_STATUS_DRAWING   equ 0x08
GDC_STATUS_IDLE_MASK equ GDC_STATUS_FIFO_EMPTY | GDC_STATUS_DRAWING
GDC_FIGS_LINE_RIGHT  equ 0x0A           ; line, direction 2
GDC_LINE_ADDRESS     equ 0x3E80         ; plane B word past the visible lines
GDC_DRAW_REPS        equ 8
GDC_START_POLLS      equ 4096           ; status reads until the drawing flag sets
GDC_COUNT_WIDTH      equ 9
GDC_SEEN_WIDTH       equ 5
GDC_RESET_D          equ 8              ; FIGS parameters after a GDC reset
GDC_RESET_D1         equ 0x3FFF
MODE_FLIP_FLOP_1_PORT equ 0x68
MODE_FLIP_FLOP_2_PORT equ 0x6A
MODE2_DIGITAL        equ 0x00           ; 8-color mode
MODE2_ANALOG         equ 0x01           ; 16-color mode
E_PLANE_TEST_OFFSET  equ 0x7FFC         ; two words past the visible lines
E_PLANE_TEST_PATTERN equ 0x5AA5
PALETTE_PORT_0       equ 0xA8           ; digital colors 7 and 3, analog index
PALETTE_PORT_1       equ 0xAA           ; digital colors 5 and 1, analog green
PALETTE_PORT_2       equ 0xAC           ; digital colors 6 and 2, analog red
PALETTE_PORT_3       equ 0xAE           ; digital colors 4 and 0, analog blue
DIGITAL_PALETTE_0    equ 0x37           ; the digital palette of the BIOS
DIGITAL_PALETTE_1    equ 0x15
DIGITAL_PALETTE_2    equ 0x26
DIGITAL_PALETTE_3    equ 0x04
ANALOG_PALETTE_ENTRIES equ 16
KANJI_CODE_ACCESS    equ 0x0A           ; mode flip-flop 1: kanji CG code access
KANJI_DOT_ACCESS     equ 0x0B
KANJI_CODE_SECOND_PORT equ 0xA1
KANJI_CODE_FIRST_PORT equ 0xA3
KANJI_LINE_PORT      equ 0xA5
KANJI_DATA_PORT      equ 0xA9
KANJI_LINE_LEFT      equ 0x20           ; line counter bit 5: left half
GAIJI_CODE_SECOND    equ 0x21           ; gaiji code 7621h
GAIJI_CODE_FIRST     equ 0x56
GAIJI_LINES          equ 16
GAIJI_GLYPH_BYTES    equ 2 * GAIJI_LINES
BIOS_CRT_STATUS_ADDR equ 0x053C         ; BDA byte: bit 3 = kanji CG dot access
BIOS_CRT_KANJI_DOT   equ 0x08
EMPTY_INTERRUPT      equ 0x80           ; vector of the empty interrupt
EMPTY_INTERRUPT_VECTOR equ EMPTY_INTERRUPT * 4
KEYBOARD_BIOS_READ   equ 0x00
KEYBOARD_BIOS_SENSE  equ 0x01
TIMER_BIOS_READ_CLOCK equ 0x00
CALENDAR_BYTES       equ 6

; Memory regions of the timing tests.
ONBOARD_RAM_SEG      equ 0x3000
CBUS_RAM_SEG         equ 0x8000
TRAM_TEST_OFFSET     equ 0x1000         ; char plane past the 25 visible rows
GRAPHICS_VRAM_SEG    equ 0xA800
VRAM_RED_PLANE_SEG   equ 0xB000
VRAM_GREEN_PLANE_SEG equ 0xB800
VRAM_INTENSITY_PLANE_SEG equ 0xE000
GRAPHICS_PLANE_WORDS equ 0x4000         ; 32 KB per plane
BIOS_ROM_SEG         equ 0xF800

; Result saving. INT 1Bh commands with MFM and seek.
FDD_READ_DATA        equ 0x56
FDD_WRITE_DATA       equ 0x55
FDD_RECALIBRATE      equ 0x07
RESULT_READ_TRIES    equ 3
RESULT_WRITE_TRIES   equ 3
IPL_READ_TRIES       equ 3
RESULT_DIRECTORY_CYLINDER equ 6
RESULT_FIRST_CYLINDER equ 7
RESULT_SLOTS         equ 10
RESULT_SLOT_BYTES    equ 49152
RESULT_SEG           equ 0x1000         ; result pages at 10000h, inside one DMA page
result_buffer        equ 0              ; offset of the result pages in RESULT_SEG
RESULT_HEADS         equ 2
RESULT_TRACK_BYTES   equ SECTORS_PER_TRACK * SECTOR_SIZE
RESULT_SLOT_CYLINDERS equ RESULT_SLOT_BYTES / (RESULT_HEADS * RESULT_TRACK_BYTES)
RESULT_MAGIC_LENGTH  equ 16
RESULT_HEADER_BYTES  equ 17             ; "NEETAN RUN nnnnn" and LF
RESULT_PAGE_BYTES    equ TEXT_ROWS * (TEXT_COLS + 1)
RESULT_DHRYSTONE_PAGE equ 0
RESULT_FIRST_TIMING_PAGE equ 1
RESULT_PART1_PAGES   equ 2              ; timing pages of the first part
RESULT_TIMING_PAGES  equ RESULT_PART1_PAGES + PART2_PAGES
RESULT_PAGES         equ RESULT_FIRST_TIMING_PAGE + RESULT_TIMING_PAGES
%if RESULT_HEADER_BYTES + RESULT_PAGES * RESULT_PAGE_BYTES > RESULT_SLOT_BYTES
%error "the result pages do not fit a slot"
%endif

; Second part of the program: disk position and load address. The part
; starts on the cylinder after the first part and is loaded past the BSS.
PART1_BYTES          equ TOTAL_SECTORS * SECTOR_SIZE
PART2_ADDRESS        equ 0x6000
PART2_MAX_BYTES      equ 0x8000
%ifidn FDD_TYPE, 2DD
PART2_CYLINDER       equ 2
%else
PART2_CYLINDER       equ 1
%endif
PART2_TRACK_BYTES    equ SECTORS_PER_TRACK * SECTOR_SIZE

; IPL stub (offset 0x0000..0x00FF)

ipl_entry:
    cli

    ; The program needs 256 KB of RAM. The check runs before the program sets
    ; its stack and uses no RAM.
    xor ax, ax
    mov ds, ax
    mov al, [BIOS_FLAG1_ADDR]
    and al, BIOS_RAM_SIZE_MASK
    cmp al, BIOS_RAM_SIZE_MINIMUM
    jae .ram_ok
    mov si, ipl_str_ram
    jmp ipl_message
.ram_ok:
    mov ax, cs
    mov ss, ax
    mov sp, 0xFFFE
    mov ds, ax
    mov es, ax
    sti

    ; Read the DAUA the BIOS stored in the BIOS data area at 0:0584.
    push ds
    xor ax, ax
    mov ds, ax
    mov al, [BIOS_BOOT_DAUA_ADDR]
    pop ds
    mov [ipl_daua], al

    ; Every pass reads only the part of the program below program_end. The
    ; last two passes of a 2DD disk exist only when the program reaches them,
    ; the build fails if another pass gets no bytes. Every transfer stays inside
    ; one 64 KB page: the PC-98 INT 1Bh read rejects a DMA transfer across a
    ; page.
%ifidn FDD_TYPE, 2DD
    ; Segment 0x1FC0 spans linear 0x1FC00..0x2FBFF, which crosses the 64 KB
    ; physical-page boundary at 0x20000. Up to four reads:
    ;   - Pass 1: cylinder 0, head 0 from sector 2 into offsets 0x100..0x3FF
    ;             (linear 0x1FD00..0x1FFFF, page 1).
    ;   - Pass 2: cylinder 0 from head 0, sector 5 on, multi-track into
    ;             offsets 0x400..0x1FFF (page 2).
    ;   - Pass 3 and 4: head 0 and head 1 of cylinder 1 into offsets
    ;             0x2000..0x2FFF and 0x3000..0x3FFF (page 2), each only when
    ;             PROGRAM_LOAD_END reaches past its start.
    mov ah, 0xD6                    ; multi-track + MFM + update seek + read
    xor cx, cx
    mov dx, 0x0002
    mov bx, ipl_load_bytes(0x0100, 0x0400)
    mov bp, 0x0100
    call ipl_read

    mov ah, 0xC6                    ; multi-track + MFM + read (no seek; cyl unchanged)
    mov dx, 0x0005
    mov bx, ipl_load_bytes(0x0400, 0x2000)
    mov bp, 0x0400
    call ipl_read

%if ipl_load_bytes(0x2000, 0x3000) > 0
    mov ah, 0xD6                    ; multi-track + MFM + update seek + read
    mov cl, 0x01
    mov dx, 0x0001
    mov bx, ipl_load_bytes(0x2000, 0x3000)
    mov bp, 0x2000
    call ipl_read
%endif

%if ipl_load_bytes(0x3000, 0x4000) > 0
    mov ah, 0xD6
    mov cl, 0x01
    mov dx, 0x0101
    mov bx, ipl_load_bytes(0x3000, 0x4000)
    mov bp, 0x3000
    call ipl_read
%endif
%elifidn FDD_TYPE, 2HD
    ; 2HD has 8 sectors of 1024 B per track, so the entire 16 KB program is
    ; one cylinder. Sector 1 is the IPL; sectors 2..8 of head 0 go to offset
    ; 0x0400 (linear 0x20000, the start of page 2) and sectors 1..8 of head 1
    ; to offset 0x2000 (linear 0x21C00), both inside page 2.
    mov ah, 0xC6                    ; multi-track + MFM + read (no seek)
    xor cx, cx
    mov dx, 0x0002
    mov bx, ipl_load_bytes(0x0400, 0x2000)
    mov bp, 0x0400
    call ipl_read

    mov ah, 0xC6
    xor cx, cx
    mov dx, 0x0101
    mov bx, ipl_load_bytes(0x2000, 0x4000)
    mov bp, 0x2000
    call ipl_read
%endif

    ; The second part: one track per read, head 0 and then head 1 of each
    ; cylinder from PART2_CYLINDER on, with seek. The reads fill linear
    ; 0x25C00..0x2DBFF, inside page 2.
    mov cx, PART2_CYLINDER
    mov dx, 0x0001
    mov bx, PART2_TRACK_BYTES
    mov bp, PART2_ADDRESS
.part2_track:
    mov ah, 0xD6
    call ipl_read
    add bp, bx
    xor dh, 1
    jnz .part2_track
    inc cx
    cmp bp, PART2_ADDRESS + PART2_MAX_BYTES
    jb .part2_track

    jmp main_entry

; ipl_read - INT 1Bh command AH on cylinder CL, head DH, from sector DL, BX
; bytes to CS:BP. A failed read is tried again after a recalibrate, up to
; IPL_READ_TRIES tries, and then shows BOOT ERR.
ipl_read:
    mov byte [ipl_tries], IPL_READ_TRIES
.try:
    push ax
    push bx
    push cx
    push dx
    push bp
    push cs
    pop es
    mov al, [ipl_daua]
    mov ch, SECTOR_SIZE_CODE
    int 0x1B
    pop bp
    pop dx
    pop cx
    pop bx
    pop ax
    jnc .done
    dec byte [ipl_tries]
    jnz .recalibrate
    mov si, ipl_str_boot_error
    jmp ipl_message
.recalibrate:
    push ax
    mov ah, FDD_RECALIBRATE
    mov al, [ipl_daua]
    int 0x1B
    pop ax
    jmp .try
.done:
    ret

; ipl_message - write the string at CS:SI to the top left of the text RAM of
; the current display mode and halt. The attributes of the BIOS stay. Uses no
; stack.
ipl_message:
    xor ax, ax
    mov es, ax
    mov ax, TEXT_VRAM_SEG
    test byte [es:BIOS_FLAG1_ADDR], BIOS_FLAG1_HIRES
    jz .text
    mov ax, HIRES_TEXT_SEG
.text:
    mov es, ax
    xor di, di
.char:
    mov al, [cs:si]
    inc si
    or al, al
    jz .halt
    mov [es:di], al
    mov byte [es:di + 1], 0
    add di, 2
    jmp .char
.halt:
    cli
    hlt
    jmp .halt

ipl_daua: db 0
ipl_tries: db 0
ipl_str_boot_error: db "BOOT ERR", 0
ipl_str_ram: db "This benchmark needs ", MINIMUM_RAM_TEXT, " KB of RAM.", 0

; Pad IPL to exactly one sector so main_entry lands at the start of the
; second sector (offset 0x0100 for 2DD, 0x0400 for 2HD).
times SECTOR_SIZE - ($ - $$) db 0

; main_entry

main_entry:
    ; Segments are already CS = DS = ES = SS, SP = 0xFFFE from the IPL.
    cli

    ; The program needs the normal display mode.
    push ds
    xor ax, ax
    mov ds, ax
    test byte [BIOS_FLAG1_ADDR], BIOS_FLAG1_HIRES
    pop ds
    jz .normal_mode
    mov si, str_hires
    jmp ipl_message
.normal_mode:
    mov word [div_num_high], 0

    ; Install the tick counter as the INT 8 handler.
    push ds
    xor ax, ax
    mov ds, ax
    mov word [0x0020], int8_handler
    mov [0x0022], cs
    pop ds

    sti

    ; Enable the text screen.
    mov ah, 0x0C
    int 0x18

    call detect_hardware

    ; Program the 16-entry analog palette to a known state, only with the
    ; 16-color board.
    ;
    ; Briefly enter 16-colour analog mode (mode2 bit 0 = 1) so writes to
    ; ports 0xA8/AA/AC/AE address the analog palette (index/G/R/B)
    ; instead of the digital palette pack registers.
    test byte [hardware], HW_E_PLANE
    jz .palette_done
    mov al, 0x01
    out 0x6A, al

    mov si, analog_palette_table
    mov cx, 16
    xor bl, bl
.set_palette_entry:
    mov al, bl
    out 0xA8, al                    ; palette index
    lodsb
    out 0xAA, al                    ; green
    lodsb
    out 0xAC, al                    ; red
    lodsb
    out 0xAE, al                    ; blue
    inc bl
    loop .set_palette_entry

    ; Restore 8-colour digital palette mode (mode2 bit 0 = 0).
    mov al, 0x00
    out 0x6A, al
.palette_done:

    ; Initialize cursor + clear screen.
    mov byte [cursor_row], 0
    mov byte [cursor_col], 0
    call clear_screen

    ; Start the BIOS interval timer so IRQ 0 fires every 10 ms (100 Hz).
    ; INT 1Ch AH=02h reprograms PIT counter 0 for the interval and unmasks
    ; IRQ 0. extended_benchmark restores the IMR of the boot and the PIT
    ; mode of the BIOS. The user callback (set via ES:BX) only fires when CX
    ; hits 0. It points at a do-nothing IRET. CX=0xFFFF gives ~10.9 minutes
    ; of headroom.
    cli
    in al, PIC_MASK_PORT
    mov [boot_irq_mask], al
    mov ah, 0x02
    push cs
    pop es
    mov bx, dummy_timer_callback
    mov cx, 0xFFFF
    int 0x1C
    push cs
    pop es
    mov word [tick_count], 0
    mov word [tick_count + 2], 0
    sti

    ; Dhrystone initializations
    ; new(NextPointerGlob); new(PointerGlob);
    ; PointerGlob^.PointerComp := NextPointerGlob;
    ; PointerGlob^.Discr       := Ident1;
    ; PointerGlob^.EnumComp    := Ident3;
    ; PointerGlob^.IntComp     := 40;
    ; PointerGlob^.StringComp  := 'DHRYSTONE PROGRAM, SOME STRING';
    ;
    ; (NextPointerGlob is left zero-initialised; the canonical final values
    ;  rely on Discr=0 i.e. Ident1.)
    mov word [NextPointerGlob], NextPointerGlob_storage
    mov word [PointerGlob], PointerGlob_storage

    mov bx, [PointerGlob]
    mov ax, [NextPointerGlob]
    mov [bx + REC_PointerComp], ax
    mov byte [bx + REC_Discr], IDENT1
    mov byte [bx + REC_EnumComp], IDENT3
    mov word [bx + REC_IntComp], 40

    mov si, str_some_string
    mov di, bx
    add di, REC_StringComp
    mov cx, 30
    rep movsb

    ; String1Glob := 'DHRYSTONE PROGRAM, 1''ST STRING';
    mov si, str_first_string
    mov di, String1Glob
    mov cx, 30
    rep movsb

    ; Array2Glob[8,7] := 10;  (offset = (8-1)*100 + (7-1)*2 = 712)
    mov word [Array2Glob + (7 * 100) + (6 * 2)], 10

    ; Banner
    mov si, str_banner
    call print_string
    call print_hardware
    mov si, str_exec_starts
    call print_string

    ; Start the 10-second measurement window.
    cli
    mov word [NumberOfRuns],     0
    mov word [NumberOfRuns + 2], 0
    mov byte [benchmark_done], 0
    mov word [benchmark_ticks_remaining], BenchmarkTicks
    mov byte [benchmark_active], 1
    mov ax, [tick_count]
    mov dx, [tick_count + 2]
    mov [BeginClock], ax
    mov [BeginClock + 2], dx
    sti

main_loop:
    cmp byte [benchmark_done], 0
    jne main_loop_done
    cmp word [NumberOfRuns + 2], 0xFFFF
    jne .body
    cmp word [NumberOfRuns], 0xFFFF
    je main_loop_done
.body:

    call Proc5
    call Proc4

    mov word [Int1Glob], 2
    mov word [Int2Glob], 3

    mov si, str_second_string
    mov di, String2Glob
    mov cx, 30
    rep movsb

    mov byte [EnumGlob], IDENT2

    ; BoolGlob := not Func2(String1Glob, String2Glob);
    mov ax, String1Glob
    push ax
    mov ax, String2Glob
    push ax
    call Func2
    xor al, 1
    mov [BoolGlob], al

    ; while Int1Glob < Int2Glob do ...
.while_int:
    mov ax, [Int1Glob]
    cmp ax, [Int2Glob]
    jge .while_int_done
    ; Int3Glob := 5 * Int1Glob - Int2Glob;
    mov ax, [Int1Glob]
    mov bx, 5
    imul bx                         ; AX = Int1Glob * 5 (low 16 bits = wrap)
    sub ax, [Int2Glob]
    mov [Int3Glob], ax
    ; Proc7(Int1Glob, Int2Glob, Int3Glob);
    push word [Int1Glob]
    push word [Int2Glob]
    mov ax, Int3Glob
    push ax
    call Proc7
    ; Int1Glob := Int1Glob + 1;
    inc word [Int1Glob]
    jmp .while_int
.while_int_done:

    ; Proc8(Array1Glob, Array2Glob, Int1Glob, Int3Glob);
    mov ax, Array1Glob
    push ax
    mov ax, Array2Glob
    push ax
    push word [Int1Glob]
    push word [Int3Glob]
    call Proc8

    ; Proc1(PointerGlob);
    mov ax, [PointerGlob]
    push ax
    call Proc1

    ; for CharIndex := 'A' to Char2Glob do ...
    mov al, 'A'
    mov [CharIndex], al
.for_char:
    mov al, [CharIndex]
    cmp al, [Char2Glob]
    ja .for_char_done
    ; if EnumGlob = Func1(CharIndex, 'C') then ...
    ; LTR push: CharIndex (Char1ParVal) first, then 'C' (Char2ParVal).
    mov al, [CharIndex]
    xor ah, ah
    push ax
    mov ax, 'C'
    push ax
    call Func1                      ; AL = enum result
    cmp al, [EnumGlob]
    jne .for_char_skip
    ; (not executed branch in canonical Dhrystone, but coded for fidelity)
    mov ax, IDENT1
    push ax
    mov ax, EnumGlob
    push ax
    call Proc6
    mov si, str_third_string
    mov di, String2Glob
    mov cx, 30
    rep movsb
    mov ax, [NumberOfRuns]
    mov [Int2Glob], ax
    mov [IntGlob], ax
.for_char_skip:
    inc byte [CharIndex]
    jmp .for_char
.for_char_done:

    ; Int2Glob := Int2Glob * Int1Glob;
    mov ax, [Int2Glob]
    imul word [Int1Glob]
    mov [Int2Glob], ax

    ; Int1Glob := Int2Glob div Int3Glob;
    mov ax, [Int2Glob]
    cwd
    idiv word [Int3Glob]
    mov [Int1Glob], ax

    ; Int2Glob := 7 * (Int2Glob - Int3Glob) - Int1Glob;
    mov ax, [Int2Glob]
    sub ax, [Int3Glob]
    mov bx, 7
    imul bx
    sub ax, [Int1Glob]
    mov [Int2Glob], ax

    ; Proc2(Int1Glob);
    mov ax, Int1Glob
    push ax
    call Proc2

    add word [NumberOfRuns],     1
    adc word [NumberOfRuns + 2], 0
    jmp main_loop

main_loop_done:
    ; EndClock := clock;
    cli
    mov byte [benchmark_active], 0
    mov ax, [tick_count]
    mov dx, [tick_count + 2]
    sti
    mov [EndClock], ax
    mov [EndClock + 2], dx

    mov si, str_exec_ends
    call print_string
    call do_self_check

    ; SumClocks := EndClock - BeginClock; (32-bit)
    mov ax, [EndClock]
    sub ax, [BeginClock]
    mov [SumClocks], ax
    mov ax, [EndClock + 2]
    sbb ax, [BeginClock + 2]
    mov [SumClocks + 2], ax

    call print_perf_results
    call extended_benchmark

    cli
.halt_loop:
    hlt
    jmp .halt_loop

; do_self_check - compare every Dhrystone final value against its canonical
; expected value and print "Self check: OK" or "Self check: FAILED".
; First failing comparison short-circuits to the FAILED branch.
; Trashes AX, BX, CX, SI, DI.

do_self_check:
    cmp word [IntGlob], 5
    jne .fail
    cmp byte [BoolGlob], 1
    jne .fail
    cmp byte [Char1Glob], 'A'
    jne .fail
    cmp byte [Char2Glob], 'B'
    jne .fail
    cmp word [Array1Glob + (7 * 2)], 7
    jne .fail
    mov ax, [NumberOfRuns]
    add ax, 10
    cmp [Array2Glob + (7 * 100) + (6 * 2)], ax
    jne .fail

    cmp byte [PointerGlob_storage + REC_Discr], IDENT1
    jne .fail
    cmp byte [PointerGlob_storage + REC_EnumComp], IDENT3
    jne .fail
    cmp word [PointerGlob_storage + REC_IntComp], 17
    jne .fail
    mov si, str_some_string
    lea di, [PointerGlob_storage + REC_StringComp]
    mov cx, 30
    repe cmpsb
    jne .fail

    cmp byte [NextPointerGlob_storage + REC_Discr], IDENT1
    jne .fail
    cmp byte [NextPointerGlob_storage + REC_EnumComp], IDENT2
    jne .fail
    cmp word [NextPointerGlob_storage + REC_IntComp], 18
    jne .fail
    mov si, str_some_string
    lea di, [NextPointerGlob_storage + REC_StringComp]
    mov cx, 30
    repe cmpsb
    jne .fail

    cmp word [Int1Glob], 5
    jne .fail
    cmp word [Int2Glob], 13
    jne .fail
    cmp word [Int3Glob], 7
    jne .fail
    cmp byte [EnumGlob], IDENT2
    jne .fail

    mov si, str_first_string
    mov di, String1Glob
    mov cx, 30
    repe cmpsb
    jne .fail

    mov si, str_second_string
    mov di, String2Glob
    mov cx, 30
    repe cmpsb
    jne .fail

    mov si, str_self_check_ok
    call print_string
    ret
.fail:
    mov si, str_self_check_failed
    call print_string
    ret

; print_perf_results -- prints the Microseconds/Dhrystone, Dhrystones/Sec, and
; DMIPS lines using 32-bit integer math (one-decimal fixed-point).
;
;   Microseconds (per run) = SumClocks * 10000 / NumberOfRuns
;   DhrystonesPerSecond    = NumberOfRuns * 1000 / SumClocks  (10x), then /10
;   DMIPS                  = DhrystonesPerSecond / 1757
;
; DhrystonesPerSecond is computed as quotient and remainder terms to avoid
; truncating NumberOfRuns * 1000 before division.

print_perf_results:
    ; Measured runtime in seconds (SumClocks counts 10 ms ticks).
    mov si, str_seconds
    call print_string

    mov ax, [SumClocks]
    mov [div_num], ax
    mov ax, [SumClocks + 2]
    mov [div_num + 2], ax
    mov word [div_den],     10
    mov word [div_den + 2], 0
    call udiv32_32                  ; div_quot = SumClocks / 10

    mov ax, [div_quot]
    mov [div_num], ax
    mov ax, [div_quot + 2]
    mov [div_num + 2], ax
    mov word [div_den],     10
    mov word [div_den + 2], 0
    call udiv32_32                  ; div_quot = integer seconds, div_rem = decimal digit

    mov ax, 8
    push ax                         ; width
    push word [div_quot + 2]        ; integer high
    push word [div_quot]            ; integer low
    push word [div_rem]             ; decimal digit (low byte used)
    call print_real_field
    call print_newline

    mov si, str_us_per_run
    call print_string

    ; If NumberOfRuns is zero (impossible in practice) skip the line.
    mov ax, [NumberOfRuns]
    or ax, [NumberOfRuns + 2]
    jz .skip_us

    ; div_num := SumClocks * 10000
    mov ax, [SumClocks]
    mov [div_num], ax
    mov ax, [SumClocks + 2]
    mov [div_num + 2], ax
    mov bx, 10000
    call mul32_16

    ; div_den := NumberOfRuns
    mov ax, [NumberOfRuns]
    mov [div_den], ax
    mov ax, [NumberOfRuns + 2]
    mov [div_den + 2], ax

    call udiv32_32
    ; div_quot = integer microseconds, div_rem = remainder

    ; Save the integer part on the stack while we extract the first decimal
    ; digit from (div_rem * 10) / div_den.
    push word [div_quot + 2]
    push word [div_quot]

    mov ax, [div_rem]
    mov [div_num], ax
    mov ax, [div_rem + 2]
    mov [div_num + 2], ax
    mov bx, 10
    call mul32_16
    call udiv32_32
    ; div_quot = first decimal digit (low byte 0..9)

    pop ax                          ; integer low
    pop dx                          ; integer high
    mov bx, 8
    push bx                         ; width
    push dx                         ; integer high
    push ax                         ; integer low
    push word [div_quot]            ; decimal digit (low byte used)
    call print_real_field

.skip_us:
    call print_newline

    mov si, str_drys_per_sec
    call print_string

    mov word [DhrystonesPerSecondTimes10], 0
    mov word [DhrystonesPerSecondTimes10 + 2], 0

    ; If SumClocks is zero, skip.
    mov ax, [SumClocks]
    or ax, [SumClocks + 2]
    jz .skip_dps

    ; div_den := SumClocks
    mov ax, [SumClocks]
    mov [div_den], ax
    mov ax, [SumClocks + 2]
    mov [div_den + 2], ax

    ; div_num := NumberOfRuns
    mov ax, [NumberOfRuns]
    mov [div_num], ax
    mov ax, [NumberOfRuns + 2]
    mov [div_num + 2], ax
    call udiv32_32
    ; div_quot = whole runs per tick, div_rem = remaining runs.

    mov ax, [div_quot]
    mov [div_num], ax
    mov ax, [div_quot + 2]
    mov [div_num + 2], ax
    mov bx, 1000
    call mul32_16
    mov ax, [div_num]
    mov [DhrystonesPerSecondTimes10], ax
    mov ax, [div_num + 2]
    mov [DhrystonesPerSecondTimes10 + 2], ax

    mov ax, [div_rem]
    mov [div_num], ax
    mov ax, [div_rem + 2]
    mov [div_num + 2], ax
    mov bx, 1000
    call mul32_16
    call udiv32_32
    mov ax, [div_quot]
    add [DhrystonesPerSecondTimes10], ax
    mov ax, [div_quot + 2]
    adc [DhrystonesPerSecondTimes10 + 2], ax

    ; Split 10x DhrystonesPerSecond into integer + first decimal digit.
    mov ax, [DhrystonesPerSecondTimes10]
    mov [div_num], ax
    mov ax, [DhrystonesPerSecondTimes10 + 2]
    mov [div_num + 2], ax
    mov word [div_den],     10
    mov word [div_den + 2], 0
    call udiv32_32
    ; div_quot = integer Dhrystones/sec, div_rem (low byte) = decimal digit

    mov ax, 8
    push ax                         ; width
    push word [div_quot + 2]        ; integer high
    push word [div_quot]            ; integer low
    push word [div_rem]             ; decimal digit (low byte used)
    call print_real_field

.skip_dps:
    call print_newline

    mov si, str_dmips
    call print_string

    ; DMIPS, scaled by 10, is (DhrystonesPerSecond * 10) / 1757.
    mov ax, [DhrystonesPerSecondTimes10]
    mov [div_num], ax
    mov ax, [DhrystonesPerSecondTimes10 + 2]
    mov [div_num + 2], ax
    mov word [div_den],     VaxDhrystonesPerSec
    mov word [div_den + 2], 0
    call udiv32_32

    ; Split 10x DMIPS into integer + first decimal digit.
    mov ax, [div_quot]
    mov [div_num], ax
    mov ax, [div_quot + 2]
    mov [div_num + 2], ax
    mov word [div_den],     10
    mov word [div_den + 2], 0
    call udiv32_32

    mov ax, 8
    push ax                         ; width
    push word [div_quot + 2]        ; integer high
    push word [div_quot]            ; integer low
    push word [div_rem]             ; decimal digit (low byte used)
    call print_real_field
    call print_newline
    ret

; Dhrystone procedures - Pascal calling convention:
;   args pushed left-to-right, callee pops via "ret n".

; Proc1(PointerParVal: RecordPointer)
;   stack on entry: [BP+4] = PointerParVal (word)
Proc1:
    push bp
    mov bp, sp
    push si
    push di

    mov bx, [bp + 4]                ; BX = PointerParVal
    mov si, [bx + REC_PointerComp]  ; SI = PointerParVal^.PointerComp (= NextPointerGlob)

    ; PointerParVal^.PointerComp^ := PointerGlob^;
    ; (copy 36 bytes from PointerGlob to SI)
    push si
    mov di, si
    mov si, [PointerGlob]
    mov cx, REC_SIZE
    rep movsb
    pop si

    ; PointerParVal^.IntComp := 5;
    mov word [bx + REC_IntComp], 5

    ; IntComp := PointerParVal^.IntComp;          (i.e. SI^.IntComp := 5)
    mov word [si + REC_IntComp], 5

    ; PointerComp := PointerParVal^.PointerComp;
    ; Both are SI (since PointerParVal^.PointerComp = SI), so SI^.PointerComp := SI.
    mov [si + REC_PointerComp], si

    ; Proc3(PointerComp);   var-ref to SI.PointerComp
    lea ax, [si + REC_PointerComp]
    push ax
    call Proc3

    ; Proc3 (via Proc7) clobbers BX, so reload PointerParVal before any
    ; further [BX + ...] accesses below.
    mov bx, [bp + 4]

    ; if Discr = Ident1 then ...
    cmp byte [si + REC_Discr], IDENT1
    jne .else_branch

    ; IntComp := 6;
    mov word [si + REC_IntComp], 6

    ; Proc6(PointerParVal^.EnumComp, EnumComp);
    mov al, [bx + REC_EnumComp]
    xor ah, ah
    push ax
    lea ax, [si + REC_EnumComp]
    push ax
    call Proc6

    ; PointerComp := PointerGlob^.PointerComp;
    mov bx, [PointerGlob]
    mov ax, [bx + REC_PointerComp]
    mov [si + REC_PointerComp], ax

    ; Proc7(IntComp, 10, IntComp);
    push word [si + REC_IntComp]
    mov ax, 10
    push ax
    lea ax, [si + REC_IntComp]
    push ax
    call Proc7
    jmp .done

.else_branch:
    ; PointerParVal^ := PointerParVal^.PointerComp^;
    push di
    push si
    mov di, bx
    ; SI is already the source PointerParVal^.PointerComp.
    mov cx, REC_SIZE
    rep movsb
    pop si
    pop di

.done:
    pop di
    pop si
    pop bp
    ret 2

; Proc2(var IntParRef: OneToFifty)
;   stack on entry: [BP+4] = IntParRef offset (word)
; locals: IntLoc (word), EnumLoc (byte)
Proc2:
    push bp
    mov bp, sp
    sub sp, 4                       ; [BP-2]=IntLoc, [BP-4]=EnumLoc (byte; word for align)

    mov bx, [bp + 4]                ; BX = IntParRef
    mov ax, [bx]
    add ax, 10
    mov [bp - 2], ax                ; IntLoc := IntParRef + 10
.repeat:
    cmp byte [Char1Glob], 'A'
    jne .check_until
    dec word [bp - 2]               ; IntLoc := IntLoc - 1
    mov ax, [bp - 2]
    sub ax, [IntGlob]
    mov bx, [bp + 4]
    mov [bx], ax                    ; IntParRef := IntLoc - IntGlob
    mov byte [bp - 4], IDENT1
.check_until:
    cmp byte [bp - 4], IDENT1
    jne .repeat

    mov sp, bp
    pop bp
    ret 2

; Proc3(var PointerParRef: RecordPointer)
;   stack on entry: [BP+4] = PointerParRef offset (word, points to a "word")
Proc3:
    push bp
    mov bp, sp

    ; Pascal: if PointerGlob <> nil then PointerParRef := PointerGlob^.PointerComp;
    mov ax, [PointerGlob]
    or ax, ax
    jz .after_pointer_assignment
    mov bx, ax
    mov ax, [bx + REC_PointerComp]
    mov bx, [bp + 4]
    mov [bx], ax
.after_pointer_assignment:

    ; Proc7(10, IntGlob, var PointerGlob^.IntComp);
    mov ax, 10
    push ax
    push word [IntGlob]
    mov bx, [PointerGlob]
    lea ax, [bx + REC_IntComp]
    push ax
    call Proc7

    pop bp
    ret 2

; Proc4 (no params)  - executed once
; locals: BoolLoc (byte)
Proc4:
    push bp
    mov bp, sp
    sub sp, 2                       ; BoolLoc

    xor al, al
    cmp byte [Char1Glob], 'A'
    jne .b_set
    mov al, 1
.b_set:
    mov [bp - 2], al                ; BoolLoc

    mov al, [bp - 2]
    or al, [BoolGlob]
    mov [BoolGlob], al

    mov byte [Char2Glob], 'B'

    mov sp, bp
    pop bp
    ret

; Proc5 (no params)  - executed once
Proc5:
    mov byte [Char1Glob], 'A'
    mov byte [BoolGlob], 0
    ret

; Proc6(EnumParVal: Enumeration; var EnumParRef: Enumeration)
;   stack: [BP+6] = EnumParVal (low byte), [BP+4] = EnumParRef offset
Proc6:
    push bp
    mov bp, sp
    push bx

    mov bx, [bp + 4]                ; BX = EnumParRef
    mov al, [bp + 6]                ; AL = EnumParVal byte
    mov [bx], al                    ; EnumParRef := EnumParVal

    ; if not Func3(EnumParVal) then EnumParRef := Ident4
    push word [bp + 6]
    call Func3                      ; AL = boolean (Func3's `ret 2` pops the arg)
    or al, al
    jnz .case
    mov bx, [bp + 4]
    mov byte [bx], IDENT4

.case:
    mov al, [bp + 6]
    mov bx, [bp + 4]
    cmp al, IDENT1
    je .ident1
    cmp al, IDENT2
    je .ident2
    cmp al, IDENT3
    je .ident3
    cmp al, IDENT4
    je .ident4
    cmp al, IDENT5
    je .ident5
    jmp .case_done
.ident1:
    mov byte [bx], IDENT1
    jmp .case_done
.ident2:
    cmp word [IntGlob], 100
    jle .ident2_else
    mov byte [bx], IDENT1
    jmp .case_done
.ident2_else:
    mov byte [bx], IDENT4
    jmp .case_done
.ident3:
    mov byte [bx], IDENT2
    jmp .case_done
.ident4:
    jmp .case_done
.ident5:
    mov byte [bx], IDENT3
.case_done:

    pop bx
    pop bp
    ret 4

; Proc7(Int1ParVal, Int2ParVal: OneToFifty; var IntParRef: OneToFifty)
;   stack: [BP+8]=Int1ParVal, [BP+6]=Int2ParVal, [BP+4]=IntParRef
Proc7:
    push bp
    mov bp, sp

    mov ax, [bp + 8]                ; Int1ParVal
    add ax, 2                       ; IntLoc := Int1ParVal + 2
    add ax, [bp + 6]                ; Int2ParVal + IntLoc
    mov bx, [bp + 4]
    mov [bx], ax

    pop bp
    ret 6

; Proc8(var Array1ParRef: Array1DimInteger;
;       var Array2ParRef: Array2DimInteger;
;           Int1ParVal, Int2ParVal: integer)
;   stack: [BP+10]=Array1, [BP+8]=Array2, [BP+6]=Int1, [BP+4]=Int2
; locals: IntLoc (word) at [BP-2], IntIndex (word) at [BP-4]
Proc8:
    push bp
    mov bp, sp
    sub sp, 4
    push si
    push di

    ; IntLoc := Int1ParVal + 5;
    mov ax, [bp + 6]
    add ax, 5
    mov [bp - 2], ax

    ; Array1ParRef[IntLoc] := Int2ParVal;
    mov bx, [bp + 10]               ; Array1 base
    mov ax, [bp - 2]                ; IntLoc
    dec ax                          ; 1-indexed -> 0-indexed
    shl ax, 1                       ; *2 for word offset
    add bx, ax
    mov ax, [bp + 4]                ; Int2ParVal
    mov [bx], ax

    ; Array1ParRef[IntLoc+1] := Array1ParRef[IntLoc];
    mov bx, [bp + 10]
    mov ax, [bp - 2]
    dec ax
    shl ax, 1
    add bx, ax
    mov ax, [bx]                    ; AX = Array1[IntLoc]
    mov [bx + 2], ax                ; Array1[IntLoc+1]

    ; Array1ParRef[IntLoc+30] := IntLoc;
    mov bx, [bp + 10]
    mov ax, [bp - 2]
    add ax, 30 - 1                  ; (IntLoc+30) - 1 for 0-indexed
    shl ax, 1
    add bx, ax
    mov ax, [bp - 2]
    mov [bx], ax

    ; for IntIndex := IntLoc to IntLoc+1 do
    ;   Array2ParRef[IntLoc, IntIndex] := IntLoc;
    mov ax, [bp - 2]
    mov [bp - 4], ax                ; IntIndex := IntLoc
.for8:
    mov ax, [bp - 4]
    mov bx, [bp - 2]
    inc bx
    cmp ax, bx
    jg .for8_done

    ; offset = base + (IntLoc-1)*100 + (IntIndex-1)*2
    mov bx, [bp + 8]                ; Array2 base
    mov ax, [bp - 2]
    dec ax
    mov cx, 100
    mul cx
    add bx, ax
    mov ax, [bp - 4]
    dec ax
    shl ax, 1
    add bx, ax
    mov ax, [bp - 2]
    mov [bx], ax

    inc word [bp - 4]
    jmp .for8
.for8_done:

    ; Array2ParRef[IntLoc, IntLoc-1] := Array2ParRef[IntLoc, IntLoc-1] + 1;
    mov bx, [bp + 8]
    mov ax, [bp - 2]
    dec ax
    mov cx, 100
    mul cx
    add bx, ax
    mov ax, [bp - 2]
    sub ax, 2                       ; (IntLoc-1) - 1 for 0-indexed
    shl ax, 1
    add bx, ax
    inc word [bx]

    ; Array2ParRef[IntLoc+20, IntLoc] := Array1ParRef[IntLoc];
    mov bx, [bp + 10]
    mov ax, [bp - 2]
    dec ax
    shl ax, 1
    add bx, ax
    mov dx, [bx]                    ; DX = Array1[IntLoc]
    mov bx, [bp + 8]
    mov ax, [bp - 2]
    add ax, 20 - 1
    mov cx, 100
    mul cx
    add bx, ax
    mov ax, [bp - 2]
    dec ax
    shl ax, 1
    add bx, ax
    mov [bx], dx

    ; IntGlob := 5;
    mov word [IntGlob], 5

    pop di
    pop si
    mov sp, bp
    pop bp
    ret 8

; Func1(Char1ParVal, Char2ParVal: CapitalLetter): Enumeration
;   stack: [BP+6]=Char1ParVal (word), [BP+4]=Char2ParVal (word)
Func1:
    push bp
    mov bp, sp
    sub sp, 4                       ; [BP-2]=Char1Loc, [BP-4]=Char2Loc

    mov al, [bp + 6]                ; Char1ParVal
    mov [bp - 2], al                ; Char1Loc

    ; Pascal: Char2Loc := Char1Loc;
    mov al, [bp - 2]
    mov [bp - 4], al

    ; if Char2Loc <> Char2ParVal then Func1 := Ident1
    ; else begin Char1Glob := Char1Loc; Func1 := Ident2 end;
    mov al, [bp - 4]
    cmp al, [bp + 4]
    je .equal
    mov al, IDENT1
    jmp .done
.equal:
    mov bl, [bp - 2]
    mov [Char1Glob], bl
    mov al, IDENT2
.done:
    mov sp, bp
    pop bp
    ret 4

; Func2(var String1ParRef, String2ParRef: String30): boolean
;   stack: [BP+6]=String1Ref, [BP+4]=String2Ref
;   IntLoc:OneToThirty (word) at [BP-2], CharLoc:CapitalLetter at [BP-4]
Func2:
    push bp
    mov bp, sp
    sub sp, 4

    mov word [bp - 2], 2
    mov byte [bp - 4], 0
.while2:
    cmp word [bp - 2], 2
    jg .after_while
    ; Func1(String1ParRef[IntLoc], String2ParRef[IntLoc+1])
    mov bx, [bp + 6]
    mov ax, [bp - 2]
    dec ax
    add bx, ax                      ; &String1[IntLoc] (1-indexed)
    mov al, [bx]
    xor ah, ah
    push ax
    mov bx, [bp + 4]
    mov ax, [bp - 2]
    add bx, ax                      ; &String2[IntLoc+1]  (= base + (IntLoc+1-1) = base+IntLoc)
    mov al, [bx]
    xor ah, ah
    push ax
    call Func1
    cmp al, IDENT1
    jne .while2
    mov byte [bp - 4], 'A'
    inc word [bp - 2]
    jmp .while2
.after_while:

    ; if (CharLoc >= 'W') and (CharLoc < 'Z') then IntLoc := 7;
    cmp byte [bp - 4], 'W'
    jb .skip_w
    cmp byte [bp - 4], 'Z'
    jae .skip_w
    mov word [bp - 2], 7
.skip_w:

    ; if CharLoc = 'R' then Func2 := true
    cmp byte [bp - 4], 'R'
    jne .else_r
    mov al, 1
    jmp .done
.else_r:
    ; if String1ParRef > String2ParRef then ... else Func2 := false
    push si
    push di
    mov si, [bp + 6]
    mov di, [bp + 4]
    mov cx, 30
.cmp_loop:
    mov al, [si]
    mov bl, [di]
    cmp al, bl
    ja .gt
    jb .lt_or_eq
    inc si
    inc di
    loop .cmp_loop
    jmp .lt_or_eq                   ; equal -> not greater
.gt:
    pop di
    pop si
    add word [bp - 2], 7
    mov ax, [bp - 2]
    mov [IntGlob], ax
    mov al, 1
    jmp .done
.lt_or_eq:
    pop di
    pop si
    xor al, al
.done:
    mov sp, bp
    pop bp
    ret 4

; Func3(EnumParVal: Enumeration): boolean
;   stack: [BP+4]=EnumParVal (word)
Func3:
    push bp
    mov bp, sp
    sub sp, 2                       ; EnumLoc

    ; Pascal: EnumLoc := EnumParVal;
    mov al, [bp + 4]
    mov [bp - 2], al

    cmp byte [bp - 2], IDENT3
    jne .false
    mov al, 1
    jmp .done
.false:
    xor al, al
.done:
    mov sp, bp
    pop bp
    ret 2

; I/O routines

; clear_screen - zero text VRAM and attribute plane.
clear_screen:
    push es
    push di
    mov ax, TEXT_VRAM_SEG
    mov es, ax
    xor di, di
    mov cx, TEXT_COLS * TEXT_ROWS
    mov ax, 0x0000
    rep stosw                       ; clear char plane (chars + reserved byte)
    mov di, TEXT_ATTR_OFFSET
    mov cx, TEXT_COLS * TEXT_ROWS
    mov ax, TEXT_ATTR
    rep stosw                       ; clear attr plane (attribute byte + 0)
    mov byte [cursor_row], 0
    mov byte [cursor_col], 0
    pop di
    pop es
    ret

; scroll_one_line - shift rows 1..24 up to 0..23, clear row 24.
; Trashes AX, CX, SI, DI, ES.
scroll_one_line:
    push es
    push ds
    push si
    push di

    mov ax, TEXT_VRAM_SEG
    mov es, ax
    mov ds, ax

    ; Char plane: copy 24*80*2 = 3840 bytes from offset 160 to 0.
    xor di, di
    mov si, TEXT_COLS * 2
    mov cx, TEXT_COLS * 2 * (TEXT_ROWS - 1) / 2
    rep movsw

    ; Clear last row in char plane.
    mov di, TEXT_COLS * 2 * (TEXT_ROWS - 1)
    mov cx, TEXT_COLS
    xor ax, ax
    rep stosw

    ; Attr plane.
    mov di, TEXT_ATTR_OFFSET
    mov si, TEXT_ATTR_OFFSET + TEXT_COLS * 2
    mov cx, TEXT_COLS * 2 * (TEXT_ROWS - 1) / 2
    rep movsw

    mov di, TEXT_ATTR_OFFSET + TEXT_COLS * 2 * (TEXT_ROWS - 1)
    mov cx, TEXT_COLS
    mov ax, TEXT_ATTR
    rep stosw

    pop di
    pop si
    pop ds
    pop es
    ret

; print_newline - emit CRLF via print_char.
print_newline:
    mov al, 0x0D
    call print_char
    mov al, 0x0A
    call print_char
    ret

; print_char(AL) - write a character at the cursor position; handle CR/LF/wrap.
print_char:
    push ax
    push bx
    push cx
    push dx
    push di
    push es

    cmp al, 0x0D
    je .cr
    cmp al, 0x0A
    je .lf

    mov bl, al                      ; preserve char in BL

    xor ax, ax
    mov al, [cursor_row]
    mov dl, TEXT_COLS
    mul dl                          ; AX = row * 80
    xor cx, cx
    mov cl, [cursor_col]
    add ax, cx
    shl ax, 1                       ; byte offset in plane
    mov di, ax

    mov ax, TEXT_VRAM_SEG
    mov es, ax
    mov [es:di], bl
    mov byte [es:di + 1], 0
    mov byte [es:di + TEXT_ATTR_OFFSET], TEXT_ATTR
    mov byte [es:di + TEXT_ATTR_OFFSET + 1], 0

    inc byte [cursor_col]
    cmp byte [cursor_col], TEXT_COLS
    jb .done
    mov byte [cursor_col], 0
    jmp .advance_row

.cr:
    mov byte [cursor_col], 0
    jmp .done

.lf:
.advance_row:
    mov al, [cursor_row]
    inc al
    cmp al, TEXT_ROWS
    jb .row_store
    call scroll_one_line
    mov al, TEXT_ROWS - 1
.row_store:
    mov [cursor_row], al

.done:
    pop es
    pop di
    pop dx
    pop cx
    pop bx
    pop ax
    ret

; print_string(SI) - print null-terminated string at DS:SI.
; Trashes AX.
print_string:
    push si
.loop:
    lodsb
    or al, al
    jz .done
    call print_char
    jmp .loop
.done:
    pop si
    ret

; print_int32_field - print an unsigned 32-bit integer right-aligned in a field.
; Stack on entry: [BP+8] = width (word), [BP+4..7] = value (dword: low at +4).
print_int32_field:
    push bp
    mov bp, sp
    push ax
    push bx
    push cx
    push dx
    push si

    mov ax, [bp + 4]
    mov [div_num], ax
    mov ax, [bp + 6]
    mov [div_num + 2], ax

    mov si, int_buffer + 11         ; end of buffer; we fill backwards
    mov byte [si], 0

    ; Repeatedly divide div_num by 10, recording the remainder as a digit.
    ; 32/16 division on 8086 is done in two halves: high half first to seed
    ; DX with the remainder, then low half with that DX as the upper word.
    mov cx, 10
.div_loop:
    mov ax, [div_num + 2]
    xor dx, dx
    div cx                          ; AX = quot_high, DX = remainder
    mov [div_num + 2], ax
    mov ax, [div_num]
    div cx                          ; AX = quot_low, DX = digit (0..9)
    mov [div_num], ax
    add dl, '0'
    dec si
    mov [si], dl
    mov ax, [div_num]
    or ax, [div_num + 2]
    jnz .div_loop

    ; Compute used length.
    mov bx, int_buffer + 11
    sub bx, si                      ; BX = digit count
    mov ax, [bp + 8]                ; width
    sub ax, bx                      ; spaces to print
    jle .print_digits
    mov cx, ax
.pad:
    mov al, ' '
    call print_char
    loop .pad
.print_digits:
    call print_string

    pop si
    pop dx
    pop cx
    pop bx
    pop ax
    pop bp
    ret 6

int_buffer: times 12 db 0

; print_real_field - emit "<int>.<digit>" right-aligned in a field.
; Stack on entry: [BP+10]=width, [BP+6..9]=integer (dword), [BP+4]=decimal digit.
; Uses div_num as scratch for the digit-extraction loop.
print_real_field:
    push bp
    mov bp, sp
    push ax
    push bx
    push cx
    push dx
    push si

    ; Render "<int>.<digit>" into int_buffer.
    mov si, int_buffer + 11
    mov byte [si], 0
    dec si
    mov al, [bp + 4]
    add al, '0'
    mov [si], al
    dec si
    mov byte [si], '.'

    ; Load 32-bit integer into div_num.
    mov ax, [bp + 6]
    mov [div_num], ax
    mov ax, [bp + 8]
    mov [div_num + 2], ax

    or ax, [div_num]
    jnz .render_int
    dec si
    mov byte [si], '0'
    jmp .pad

.render_int:
    mov cx, 10
.di:
    mov ax, [div_num + 2]
    xor dx, dx
    div cx
    mov [div_num + 2], ax
    mov ax, [div_num]
    div cx
    mov [div_num], ax
    add dl, '0'
    dec si
    mov [si], dl
    mov ax, [div_num]
    or ax, [div_num + 2]
    jnz .di

.pad:
    mov bx, int_buffer + 11
    sub bx, si
    mov ax, [bp + 10]
    sub ax, bx
    jle .print_real
    mov cx, ax
.padloop:
    mov al, ' '
    call print_char
    loop .padloop

.print_real:
    call print_string

    pop si
    pop dx
    pop cx
    pop bx
    pop ax
    pop bp
    ret 8

; mul32_16 - the exact 48-bit product of the 32-bit div_num and BX in
; div_num_high:div_num. Trashes AX, CX, DX.
mul32_16:
    mov ax, [div_num]
    mul bx                          ; DX:AX = low word * BX
    mov [div_num], ax
    mov cx, dx
    mov ax, [div_num + 2]
    mul bx                          ; DX:AX = high word * BX
    add ax, cx
    adc dx, 0
    mov [div_num + 2], ax
    mov [div_num_high], dx
    ret

; udiv32_32 - div_quot, div_rem := the 48-bit div_num_high:div_num / div_den,
; div_num_high:div_num mod div_den. The quotient keeps its low 32 bits.
; Restoring long division, 48 iterations. The numerator is consumed (shifted
; out), which leaves div_num_high at zero. Caller must ensure div_den != 0.
; Trashes AX, CX. div_den is preserved.
udiv32_32:
    push cx
    xor ax, ax
    mov [div_quot],     ax
    mov [div_quot + 2], ax
    mov [div_rem],      ax
    mov [div_rem + 2],  ax

    mov cx, 48
.loop:
    ; Q <<= 1
    shl word [div_quot],     1
    rcl word [div_quot + 2], 1
    ; Shift N left, capturing old MSB into CF.
    shl word [div_num],      1
    rcl word [div_num + 2],  1
    rcl word [div_num_high], 1
    ; R <<= 1, bringing CF (old MSB of N) into bit 0.
    rcl word [div_rem],      1
    rcl word [div_rem + 2],  1

    ; If R >= D (unsigned 32-bit), subtract D from R and set Q's bit 0.
    mov ax, [div_rem + 2]
    cmp ax, [div_den + 2]
    ja .ge
    jb .next
    mov ax, [div_rem]
    cmp ax, [div_den]
    jb .next
.ge:
    mov ax, [div_rem]
    sub ax, [div_den]
    mov [div_rem], ax
    mov ax, [div_rem + 2]
    sbb ax, [div_den + 2]
    mov [div_rem + 2], ax
    or word [div_quot], 1
.next:
    loop .loop
    pop cx
    ret

; measure_bus - detect the CPU, measure the CPU clock, the PIT clock against
; VSYNC, the clocks per access of memory regions and an I/O port and the
; clocks of the micro tests, then print them as one full text screen page.
; All times come from PIT counter 0 in mode 2. The CPU clocks per PIT count
; come from a block of DIV BX instructions with the time of the detected CPU.
; Returns with interrupts disabled. Trashes all general registers.
measure_bus:
    cli
    mov word [timing_prepare], no_prepare
    mov al, PIT_COUNTER0_MODE2
    out PIT_CONTROL_PORT, al
    jmp short $+2
    xor al, al
    out PIT_COUNTER0_PORT, al
    jmp short $+2
    out PIT_COUNTER0_PORT, al

    mov word [cell_width], CELL_WIDTH
    mov si, str_bus_title
    call print_string

    mov si, str_bus_cpu
    call print_string
    mov bx, [cpu_entry]
    mov si, [bx + CPU_NAME]
    call print_string

    ; Clock lineage from the system port.
    mov si, str_bus_lineage
    call print_string
    in al, SYSTEM_PORT_B
    test al, PORT_B_CLOCK_8MHZ
    jz .lineage_10mhz
    mov word [pit_hz_div100], PIT_HZ_DIV100_8MHZ
    mov si, str_bus_lineage_8mhz
    jmp .lineage_print
.lineage_10mhz:
    mov word [pit_hz_div100], PIT_HZ_DIV100_10MHZ
    mov si, str_bus_lineage_10mhz
.lineage_print:
    call print_string

    ; CPU clocks per PIT count, from a DIVU block in on-board RAM.
    mov word [timing_seg], ONBOARD_RAM_SEG
    mov word [timing_off], 0
    mov ax, INSN_DIV_BX
    call generate_block
    mov word [timing_routine], exec_block
    mov bx, [cpu_entry]
    mov ax, [bx + CPU_DIV_LONG]
    mov [timing_long], ax
    mov ax, [bx + CPU_DIV_SHORT]
    mov [timing_short], ax
    call measure_counts
    mov word [timing_max_counts], 0
    mov bx, [cpu_entry]
    mov ax, [bx + CPU_CALIBRATION]
    mov [div_num], ax
    mov ax, [bx + CPU_CALIBRATION + 2]
    mov [div_num + 2], ax
    mov ax, [timing_sum]
    mov [div_den], ax
    mov ax, [timing_sum + 2]
    mov [div_den + 2], ax
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov [cpu_per_pit_x1000], ax

    ; Raw PIT counts per 100 DIV BX x 100 = sum * 10000 / (iterations * reps).
    mov si, str_bus_div_counts
    call print_string
    mov ax, [timing_sum]
    mov [div_num], ax
    mov ax, [timing_sum + 2]
    mov [div_num + 2], ax
    mov bx, 10000
    call mul32_16
    mov ax, [timing_long]
    sub ax, [timing_short]
    mov bx, TIMING_REPS
    mul bx
    mov [div_den], ax
    mov [div_den + 2], dx
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    mov bx, 8
    call print_fixed2
    call print_newline

    mov si, str_bus_ratio
    call print_string
    mov ax, [cpu_per_pit_x1000]
    add ax, 5
    xor dx, dx
    mov bx, 10
    div bx                          ; AX = ratio x 100
    xor dx, dx
    xor bx, bx
    call print_fixed2

    ; CPU MHz x 100 = ratio x 1000 * (PIT Hz / 100) / 100000.
    mov si, str_bus_cpu_mhz
    call print_string
    mov ax, [cpu_per_pit_x1000]
    mov [div_num], ax
    mov word [div_num + 2], 0
    mov bx, [pit_hz_div100]
    call mul32_16
    mov word [div_den], 100000 & 0xFFFF
    mov word [div_den + 2], 100000 >> 16
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    mov bx, 7
    call print_fixed2
    mov si, str_bus_mhz
    call print_string

    call measure_vsync

    mov si, str_bus_header
    call print_string

    ; On-board RAM.
    mov si, str_bus_onboard
    call print_string
    mov word [timing_seg], ONBOARD_RAM_SEG
    call measure_ram_row

    ; RAM at 80000h (the C-bus RAM board on a PC-9801VM2 with 640 KB). A
    ; machine with less RAM gets an empty row.
    mov si, str_bus_cbus
    call print_string
    push ds
    xor ax, ax
    mov ds, ax
    mov al, [BIOS_FLAG1_ADDR]
    pop ds
    and al, BIOS_RAM_SIZE_MASK
    cmp al, BIOS_RAM_SIZE_640K
    jb .no_cbus_ram
    mov word [timing_seg], CBUS_RAM_SEG
    call measure_ram_row
    jmp .cbus_done
.no_cbus_ram:
    call print_dash
    call print_dash
    call print_dash
    call print_dash
    call print_newline
.cbus_done:

    ; Text RAM, char plane past the visible rows.
    mov si, str_bus_tram
    call print_string
    call print_dash
    mov word [timing_seg], TEXT_VRAM_SEG
    mov word [timing_off], TRAM_TEST_OFFSET
    mov word [timing_long], TRAM_LONG
    mov word [timing_short], TRAM_SHORT
    mov word [timing_routine], run_lodsw
    call measure_cell
    mov word [timing_routine], run_stosw
    call measure_cell
    call print_dash
    call print_newline

    ; Graphics VRAM, blue plane.
    mov si, str_bus_vram
    call print_string
    call print_dash
    mov word [timing_seg], GRAPHICS_VRAM_SEG
    mov word [timing_off], 0
    mov word [timing_long], SLOW_LONG
    mov word [timing_short], SLOW_SHORT
    mov word [timing_routine], run_lodsw
    call measure_cell
    mov word [timing_routine], run_stosw
    call measure_cell
    call print_dash
    call print_newline

    ; BIOS ROM.
    mov si, str_bus_rom
    call print_string
    call print_dash
    mov word [timing_seg], BIOS_ROM_SEG
    mov word [timing_off], 0
    mov word [timing_routine], run_lodsw
    call measure_cell
    call print_dash
    call print_dash
    call print_newline

    ; I/O read of the system port, from a block in on-board RAM.
    mov si, str_bus_io
    call print_string
    mov word [timing_seg], ONBOARD_RAM_SEG
    mov word [timing_off], 0
    mov ax, INSN_IN_AL_42
    call generate_block
    mov word [timing_routine], exec_block
    mov word [timing_long], EXEC_LONG
    mov word [timing_short], EXEC_SHORT
    call measure_cell
    call print_newline

    ; Micro tests, two to a row. The last row ends the page without a line
    ; feed so that the screen does not scroll.
    mov si, str_bus_micro
    call print_string
    mov word [micro_label_width], MICRO_LABEL_WIDTH
    mov word [micro_columns], 2
    mov word [micro_gap], MICRO_COLUMN_GAP
    mov word [micro_table_stop], micro_table_end
    mov bx, micro_table
    call micro_run_table
    ret

; measure_bus_second_page - measure the micro tests of the second table and the
; refresh histograms, then print them as the second text screen page.
; Expects the PIT and the calibration of measure_bus. Trashes all general
; registers.
measure_bus_second_page:
    mov si, str_bus_second_title
    call print_string
    mov word [micro_label_width], MICRO_SECOND_LABEL_WIDTH
    mov word [micro_columns], 2
    mov word [micro_gap], MICRO_COLUMN_GAP
    mov word [micro_table_stop], micro_second_table_end
    mov bx, micro_second_table
    call micro_run_table
    call print_newline

    ; Refresh histograms of single runs of the fetch block.
    mov si, str_bus_histogram_title
    call print_string
    mov word [timing_seg], ONBOARD_RAM_SEG
    mov word [timing_off], 0
    mov ax, INSN_MOV_BX_AX
    call generate_block
    mov word [timing_routine], exec_block
    mov word [timing_prepare], no_prepare
    mov word [histogram_lfsr], HISTOGRAM_LFSR_SEED
    mov ax, HISTOGRAM_SHORT_RUN
    call measure_histogram
    call print_newline
    mov ax, HISTOGRAM_LONG_RUN
    call measure_histogram
    ret

; micro_run_table - measure and print the micro tests from the entry at BX up
; to micro_table_stop, micro_columns to a row with labels of
; micro_label_width columns and micro_gap spaces between the cells. The last
; row ends without a line feed. Trashes all general registers.
micro_run_table:
    mov word [timing_seg], ONBOARD_RAM_SEG
    mov word [timing_off], 0
    mov word [micro_es], ONBOARD_RAM_SEG
    mov word [timing_routine], micro_exec
    mov word [timing_prepare], micro_prepare
    mov word [micro_column], 0
.micro_test:
    push bx
    mov si, [bx + MICRO_LABEL]
    mov cx, [micro_label_width]
    call print_padded
    pop bx
    push bx
    call micro_generate_entry
    call measure_cell
    pop bx
    add bx, MICRO_ENTRY_SIZE
    cmp bx, [micro_table_stop]
    je .micro_done
    inc word [micro_column]
    mov ax, [micro_column]
    cmp ax, [micro_columns]
    je .micro_row_end
    mov cx, [micro_gap]
    jcxz .micro_test
.micro_gap:
    mov al, ' '
    call print_char
    loop .micro_gap
    jmp .micro_test
.micro_row_end:
    mov word [micro_column], 0
    call print_newline
    jmp .micro_test
.micro_done:
    ret

; micro_generate_entry - set timing_long, timing_short and micro_length from
; the micro test entry at BX and generate its block. Trashes all general
; registers.
micro_generate_entry:
    mov ax, [bx + MICRO_LONG]
    mov [timing_long], ax
    mov cl, MICRO_SHORT_DIVISOR_SHIFT
    shr ax, cl
    mov [timing_short], ax
    mov al, [bx + MICRO_LENGTH]
    xor ah, ah
    mov [micro_length], ax
    mov dl, [bx + MICRO_CALL_FIELD]
    mov si, [bx + MICRO_PATTERN]
    call micro_generate
    ret

; detect_cpu - set cpu_entry to the CPU table entry of the CPU. FLAGS
; bits 12-15 read back as ones on the 8086 and the V30 only. AAD ignores its
; base operand on the V30 and divides by 10. FLAGS bits 12-14 read back as
; zeros on the 286 in real mode. The EFLAGS AC bit 18 can change on the 486
; only. The 32-bit instructions run on a 386 or later only. Restores FLAGS.
; Trashes AX, BX, CX.
detect_cpu:
    pushf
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
    mov bx, cpu_286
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
    mov bx, cpu_386
    test eax, 0x40000
    jz .done
    mov bx, cpu_486
    jmp .done
[cpu 8086]
.v30_or_8086:
    mov ax, 0x0101
    db 0xD5, 0x10                   ; aad 16
    mov bx, cpu_v30
    cmp al, 11
    je .done
    mov bx, cpu_8086
.done:
    popf
    mov [cpu_entry], bx
    ret

; print_padded - print the string at SI and pad it with spaces to CX columns.
; The string is shorter than CX. Trashes AX, CX, SI.
print_padded:
    lodsb
    or al, al
    jz .pad
    call print_char
    loop print_padded
    ret
.pad:
    mov al, ' '
    call print_char
    loop .pad
    ret

; micro_generate - fill timing_seg:0000 with timing_long copies of the group of
; micro_length bytes at SI, followed by RETF, a byte that never runs and a RET
; at an even offset. With DL not zero every group holds a near call with its
; rel16 field at offset DL, which is patched to call that RET.
micro_generate:
    push es
    mov es, [timing_seg]
    xor di, di
    mov bx, [timing_long]
    cld
.group:
    push si
    mov cx, [micro_length]
    rep movsb
    pop si
    dec bx
    jnz .group
    mov al, OPCODE_RETF
    stosb
    stosb
    mov al, OPCODE_RET
    stosb
    or dl, dl
    jz .done
    mov bx, di
    dec bx                          ; BX = offset of the RET
    lea cx, [bx - 2]                ; CX = end of the groups
    xor dh, dh
    mov di, dx
.call:
    lea ax, [bx - 2]
    sub ax, di
    mov [es:di], ax
    add di, [micro_length]
    cmp di, cx
    jb .call
.done:
    pop es
    ret

; micro_prepare - point timing_far at the group of the micro test block from
; which the block runs its last CX groups. Keeps CX.
micro_prepare:
    mov ax, [timing_long]
    sub ax, cx
    mul word [micro_length]
    mov [timing_far], ax
    mov ax, [timing_seg]
    mov [timing_far + 2], ax
    ret

; micro_exec - far call timing_far. AX = CX = 1, DX = 0, SI points to an even
; word of 1, BX to an odd word of 1 and DI to a free word, all in timing_seg.
; BP points to a word of 1 in SS. ES holds micro_es.
micro_exec:
    push ds
    push es
    push bp
    mov word [micro_stack_data], 1
    mov bp, micro_stack_data
    mov es, [micro_es]
    mov ds, [timing_seg]
    mov word [MICRO_DATA], 1
    mov word [MICRO_ODD_DATA - 1], 0x0100
    mov word [MICRO_ODD_DATA + 1], 0
    mov si, MICRO_DATA
    mov bx, MICRO_ODD_DATA
    mov di, MICRO_DATA + MICRO_WRITE_OFFSET
    mov ax, 1
    mov cx, ax
    xor dx, dx
    call far [cs:timing_far]
    pop bp
    pop es
    pop ds
    ret

; measure_ram_row - print the Fetch, LODSW, STOSW and MOVSW cells of the RAM at
; timing_seg:0000.
measure_ram_row:
    mov word [timing_off], 0
    mov ax, INSN_MOV_BX_AX
    call generate_block
    mov word [timing_routine], exec_block
    mov word [timing_long], EXEC_LONG
    mov word [timing_short], EXEC_SHORT
    call measure_cell
    mov word [timing_long], RAM_LONG
    mov word [timing_short], RAM_SHORT
    mov word [timing_routine], run_lodsw
    call measure_cell
    mov word [timing_routine], run_stosw
    call measure_cell
    mov word [timing_routine], run_movsw
    call measure_cell
    call print_newline
    ret

; measure_vsync - count PIT counts over VSYNC_FRAMES display frames and print
; the counts per frame and the frame rate for the PIT clock of the lineage.
measure_vsync:
.wait_low:
    in al, GDC_STATUS_PORT
    test al, GDC_STATUS_VSYNC
    jnz .wait_low
.wait_high:
    in al, GDC_STATUS_PORT
    test al, GDC_STATUS_VSYNC
    jz .wait_high

    call pit_read
    mov [vsync_previous], ax
    mov word [timing_sum], 0
    mov word [timing_sum + 2], 0
    mov cx, VSYNC_FRAMES
.frame:
.frame_low:
    call vsync_poll
    in al, GDC_STATUS_PORT
    test al, GDC_STATUS_VSYNC
    jnz .frame_low
.frame_high:
    call vsync_poll
    in al, GDC_STATUS_PORT
    test al, GDC_STATUS_VSYNC
    jz .frame_high
    call vsync_poll
    loop .frame

    ; Counts per frame x 100.
    mov si, str_bus_vsync_counts
    call print_string
    mov ax, [timing_sum]
    mov [div_num], ax
    mov ax, [timing_sum + 2]
    mov [div_num + 2], ax
    mov bx, 100
    call mul32_16
    mov word [div_den], VSYNC_FRAMES
    mov word [div_den + 2], 0
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    xor bx, bx
    call print_fixed2

    ; Frame rate x 100 = (PIT Hz / 100) * 10000 * frames / counts.
    mov si, str_bus_vsync_rate
    call print_string
    mov ax, [pit_hz_div100]
    mov [div_num], ax
    mov word [div_num + 2], 0
    mov bx, 10000
    call mul32_16
    mov bx, VSYNC_FRAMES
    call mul32_16
    mov ax, [timing_sum]
    mov [div_den], ax
    mov ax, [timing_sum + 2]
    mov [div_den + 2], ax
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    mov bx, 7
    call print_fixed2
    mov si, str_bus_hz
    call print_string
    ret

; vsync_poll - add the PIT counts since the last poll to timing_sum.
; Trashes AX, DX.
vsync_poll:
    call pit_read
    mov dx, [vsync_previous]
    mov [vsync_previous], ax
    sub dx, ax
    add [timing_sum], dx
    adc word [timing_sum + 2], 0
    ret

; measure_histogram - time HISTOGRAM_SAMPLES single runs of the last AX
; instructions of the block at timing_seg:timing_off and print the run
; length, then continue in histogram_print.
; A delay of 1 to 256 LOOP iterations from a 16-bit LFSR before every run
; spreads the runs over the phase of the DRAM refresh. Trashes all general
; registers.
measure_histogram:
    mov [timing_long], ax
    mov word [histogram_index], 0
.sample:
    mov ax, [histogram_lfsr]
    shr ax, 1
    jnc .lfsr_done
    xor ax, HISTOGRAM_LFSR_TAPS
.lfsr_done:
    mov [histogram_lfsr], ax
    mov cx, ax
    and cx, 0xFF
    inc cx
.delay:
    loop .delay
    mov cx, [timing_long]
    call timed_run
    mov bx, [histogram_index]
    mov [histogram_samples + bx], ax
    add bx, 2
    mov [histogram_index], bx
    cmp bx, HISTOGRAM_SAMPLES * 2
    jb .sample
    mov si, str_bus_histogram_run
    call print_string
    mov ax, [timing_long]
    mov bx, 3
    call print_word_field
    mov word [histogram_count], HISTOGRAM_SAMPLES

; histogram_print - print the smallest of the first histogram_count samples of
; histogram_samples as c0 and the number of samples with c0 + 0 to c0 +
; HISTOGRAM_BINS - 1 counts in two rows of HISTOGRAM_BINS_PER_ROW bins. The
; last bin also holds the longer runs. Trashes all general registers.
histogram_print:
    mov si, histogram_samples
    mov cx, [histogram_count]
    mov dx, 0xFFFF
    cld
.minimum:
    lodsw
    cmp ax, dx
    jae .not_smaller
    mov dx, ax
.not_smaller:
    loop .minimum

    push cs
    pop es
    mov di, histogram_bins
    mov cx, HISTOGRAM_BINS
    xor ax, ax
    rep stosw
    mov si, histogram_samples
    mov cx, [histogram_count]
.bin:
    lodsw
    sub ax, dx
    cmp ax, HISTOGRAM_BINS - 1
    jbe .in_range
    mov ax, HISTOGRAM_BINS - 1
.in_range:
    shl ax, 1
    mov bx, ax
    inc word [histogram_bins + bx]
    loop .bin

    push dx
    mov si, str_bus_histogram_base
    call print_string
    pop ax
    mov bx, 5
    call print_word_field
    mov si, histogram_bins
    mov cx, HISTOGRAM_BINS
.print_bin:
    cmp cx, HISTOGRAM_BINS - HISTOGRAM_BINS_PER_ROW
    jne .bin_column
    call print_newline
    push cx
    mov cx, HISTOGRAM_INDENT_COLUMNS
.indent:
    mov al, ' '
    call print_char
    loop .indent
    pop cx
.bin_column:
    lodsw
    mov bx, HISTOGRAM_BIN_COLUMNS
    call print_word_field
    loop .print_bin
    ret

; print_word_field - print AX right-aligned in a field of BX columns.
print_word_field:
    push bx
    xor bx, bx
    push bx
    push ax
    call print_int32_field
    ret

; measure_cell - measure timing_routine and print the CPU clocks per iteration
; in a cell of cell_width columns.
; clocks x 100 = sum * (ratio x 1000) / (iterations * TIMING_REPS * 10).
measure_cell:
    call measure_counts
    mov ax, [timing_sum]
    mov [div_num], ax
    mov ax, [timing_sum + 2]
    mov [div_num + 2], ax
    mov bx, [cpu_per_pit_x1000]
    call mul32_16
    mov ax, [timing_long]
    sub ax, [timing_short]
    mov bx, TIMING_REPS * 10
    mul bx
    mov [div_den], ax
    mov [div_den + 2], dx
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    mov bx, [cell_width]
    call print_fixed2
    ret

; print_dash - print an empty cell.
print_dash:
    mov si, str_bus_dash
    call print_string
    ret

; measure_counts - timing_sum := sum over TIMING_REPS runs of the PIT counts of
; timing_routine with CX = timing_long minus those with CX = timing_short.
measure_counts:
    mov word [timing_sum], 0
    mov word [timing_sum + 2], 0
    mov word [timing_rep], TIMING_REPS
.rep:
    mov cx, [timing_long]
    call timed_run
    push ax
    mov cx, [timing_short]
    call timed_run
    pop dx
    sub dx, ax
    add [timing_sum], dx
    adc word [timing_sum + 2], 0
    dec word [timing_rep]
    jnz .rep
    ret

; timed_run - run timing_prepare and then the timed timing_routine with CX and
; return the elapsed PIT counts in AX. Keeps the largest count since the
; calibration in timing_max_counts. Trashes all general registers.
timed_run:
    call [timing_prepare]
    call pit_read
    push ax
    call [timing_routine]
    call pit_read
    pop dx
    sub dx, ax
    mov ax, dx
    cmp ax, [timing_max_counts]
    jbe no_prepare
    mov [timing_max_counts], ax
no_prepare:
    ret

; pit_read - latch PIT counter 0 and return its count in AX. Keeps CX.
pit_read:
    mov al, PIT_COUNTER0_LATCH
    out PIT_CONTROL_PORT, al
    jmp short $+2
    in al, PIT_COUNTER0_PORT
    mov ah, al
    jmp short $+2
    in al, PIT_COUNTER0_PORT
    xchg al, ah
    ret

; generate_block - fill timing_seg:timing_off with EXEC_BLOCK_INSNS copies of
; the instruction word AX followed by RETF.
generate_block:
    push es
    mov di, [timing_off]
    mov es, [timing_seg]
    mov cx, EXEC_BLOCK_INSNS
    cld
    rep stosw
    mov al, OPCODE_RETF
    stosb
    pop es
    ret

; exec_block - far call the generated block so that it runs its last CX
; instructions. DX:AX / BX stays 1 for DIV BX with AX = 1, BX = 1 and DX = 0.
exec_block:
    mov ax, EXEC_BLOCK_INSNS
    sub ax, cx
    shl ax, 1
    add ax, [timing_off]
    mov [timing_far], ax
    mov ax, [timing_seg]
    mov [timing_far + 2], ax
    xor dx, dx
    mov ax, 1
    mov bx, ax
    call far [timing_far]
    ret

; run_lodsw - REP LODSW of CX words at timing_seg:timing_off.
run_lodsw:
    push ds
    mov si, [timing_off]
    mov ds, [timing_seg]
    cld
    rep lodsw
    pop ds
    ret

; run_stosw - REP STOSW of CX zero words at timing_seg:timing_off.
run_stosw:
    push es
    mov di, [timing_off]
    mov es, [timing_seg]
    xor ax, ax
    cld
    rep stosw
    pop es
    ret

; run_movsw - REP MOVSW of CX words from timing_seg:timing_off to
; timing_seg:timing_off + MOVSW_DESTINATION.
run_movsw:
    push ds
    push es
    mov si, [timing_off]
    mov di, si
    add di, MOVSW_DESTINATION
    mov es, [timing_seg]
    mov ds, [timing_seg]
    cld
    rep movsw
    pop es
    pop ds
    ret

; print_fixed2 - print DX:AX / 100 as "<int>.<two digits>" right-aligned in a
; field of BX columns with at least one blank before it. A value too wide for
; the field shows one decimal, then none, then thousands with k, each rounded.
; A width of 0 prints the value with two decimals without a field. Uses
; div_num, div_den, div_quot and div_rem. Trashes AX, BX, CX, DX, SI.
print_fixed2:
    push di
    mov [fixed_width], bx
    mov [fixed_value], ax
    mov [fixed_value + 2], dx
    xor di, di
.format:
    mov ax, [fixed_value]
    mov [div_num], ax
    mov ax, [fixed_value + 2]
    mov [div_num + 2], ax
    mov ax, [fixed_formats + di + FIXED_DIVISOR]
    mov [div_den], ax
    mov ax, [fixed_formats + di + FIXED_DIVISOR + 2]
    mov [div_den + 2], ax
    call udiv32_32_rounded
    mov si, int_buffer + 11
    mov byte [si], 0
    mov al, [fixed_formats + di + FIXED_SUFFIX]
    or al, al
    jz .digits
    dec si
    mov [si], al
.digits:
    xor bl, bl
    mov bh, [fixed_formats + di + FIXED_DECIMALS]
    mov cx, 10
.digit:
    cmp bl, bh
    jne .number
    or bh, bh
    jz .number
    dec si
    mov byte [si], '.'
.number:
    mov ax, [div_quot + 2]
    xor dx, dx
    div cx
    mov [div_quot + 2], ax
    mov ax, [div_quot]
    div cx
    mov [div_quot], ax
    add dl, '0'
    dec si
    mov [si], dl
    inc bl
    cmp bl, bh
    jbe .digit
    mov ax, [div_quot]
    or ax, [div_quot + 2]
    jnz .digit

    mov ax, [fixed_width]
    or ax, ax
    jz .print
    mov bx, int_buffer + 11
    sub bx, si
    cmp bx, ax
    jb .pad
    add di, FIXED_FORMAT_SIZE
    cmp di, fixed_formats_end - fixed_formats
    jb .format
.pad:
    sub ax, bx
    jle .print
    mov cx, ax
.pad_char:
    mov al, ' '
    call print_char
    loop .pad_char
.print:
    call print_string
    pop di
    ret

; Formats of print_fixed2 from the widest: the divisor of the value x 100, the
; decimals and the suffix.
FIXED_DIVISOR        equ 0
FIXED_DECIMALS       equ 4
FIXED_SUFFIX         equ 5
FIXED_FORMAT_SIZE    equ 6

fixed_formats:
    dd 1
    db 2, 0
    dd 10
    db 1, 0
    dd 100
    db 0, 0
    dd 100000
    db 0, 'k'
fixed_formats_end:

; print_hex_byte - print AL as two hex digits. Trashes AX.
print_hex_byte:
    push ax
    shr al, 1
    shr al, 1
    shr al, 1
    shr al, 1
    call print_hex_digit
    pop ax
    and al, 0x0F
    call print_hex_digit
    ret

print_hex_digit:
    add al, '0'
    cmp al, '9'
    jbe .print
    add al, 'A' - '9' - 1
.print:
    call print_char
    ret

; udiv32_32_rounded - udiv32_32 with the quotient rounded to the nearest
; integer. Adds div_den / 2 to div_num first. Trashes AX, CX, DX.
udiv32_32_rounded:
    mov ax, [div_den]
    mov dx, [div_den + 2]
    shr dx, 1
    rcr ax, 1
    add [div_num], ax
    adc [div_num + 2], dx
    adc word [div_num_high], 0
    call udiv32_32
    ret

; int8_handler - INT 8 (timer tick) handler. Increments the 32-bit tick_count,
; counts down the Dhrystone measurement window, sends a non-specific EOI and
; returns. It does not call the BIOS handler and does not reload PIT counter 0.
; INT 1Ch AH=02h sets counter 0 to mode 3, which reloads itself every 10 ms.
int8_handler:
    push ax
    add word [cs:tick_count], 1
    adc word [cs:tick_count + 2], 0
    cmp byte [cs:benchmark_active], 0
    je .eoi
    sub word [cs:benchmark_ticks_remaining], 1
    jnz .eoi
    mov byte [cs:benchmark_active], 0
    mov byte [cs:benchmark_done], 1
.eoi:
    mov al, 0x20                    ; non-specific EOI
    out 0x00, al
    pop ax
    iret

; dummy_timer_callback - INT 1Ch AH=02h fires this when its countdown hits 0.
; We don't actually want it to do anything; we use INT 1Ch only to start the
; periodic 100 Hz interrupt. The callback runs ~11 minutes in if it ever fires.
dummy_timer_callback:
    iret

; Initialized data

; Dhrystone strings (exactly 30 chars each). The even address keeps the
; source of the REP MOVSB copies even.
align 2
str_first_string:    db "DHRYSTONE PROGRAM, 1'ST STRING"
str_second_string:   db "DHRYSTONE PROGRAM, 2'ND STRING"
str_third_string:    db "DHRYSTONE PROGRAM, 3'RD STRING"
str_some_string:     db "DHRYSTONE PROGRAM, SOME STRING"

; Banner / prompts / status (CRLF terminated where the Pascal prints newlines).
str_banner:          db 0x0D, 0x0A, "Dhrystone Benchmark, Version 2.1 (NASM port)", 0x0D, 0x0A, 0x0D, 0x0A, 0
str_exec_starts:     db "Execution starts, benchmark will run for 10 seconds", 0x0D, 0x0A, 0
str_exec_ends:       db "Execution ends", 0x0D, 0x0A, 0x0D, 0x0A, 0

str_self_check_ok:     db "Self check: OK", 0x0D, 0x0A, 0x0D, 0x0A, 0
str_self_check_failed: db "Self check: FAILED", 0x0D, 0x0A, 0x0D, 0x0A, 0

str_seconds:         db "Measured runtime in Seconds:                ", 0
str_us_per_run:      db "Microseconds for one run through Dhrystone: ", 0
str_drys_per_sec:    db "Dhrystones per Second:                      ", 0
str_dmips:           db "DMIPS:                                      ", 0

; Strings of the first and second timing pages.
str_bus_title:          db "Timing tests (CPU clocks per iteration, timed by PIT counter 0)", 0x0D, 0x0A, 0
str_bus_cpu:            db "CPU ", 0
str_cpu_8086:           db "8086", 0
str_cpu_v30:            db "V30", 0
str_cpu_286:            db "80286", 0
str_cpu_386:            db "80386", 0
str_cpu_486:            db "80486", 0
str_hires:              db "This benchmark needs the normal display mode.", 0
str_hw_grcg:            db ", GRCG ", 0
str_hw_egc:             db ", EGC ", 0
str_hw_e_plane:         db ", 16 colors ", 0
str_hw_page1:           db ", page 1 ", 0
str_hw_gaiji:           db ", gaiji ", 0
str_hw_cg_window:       db ", CG win ", 0
str_hw_gdc_25:          db ", GDC 2.5 MHz", 0
str_hw_gdc_5:           db ", GDC 5 MHz", 0

; Optional devices of the hardware line: the label and the HW_* bit.
hardware_items:
    dw str_hw_grcg
    db HW_GRCG
    dw str_hw_egc
    db HW_EGC
    dw str_hw_e_plane
    db HW_E_PLANE
    dw str_hw_page1
    db HW_PAGE1
    dw str_hw_gaiji
    db HW_GAIJI
    dw str_hw_cg_window
    db HW_CG_WINDOW
hardware_items_end:
str_bus_lineage:        db ", port 42h bit 5: ", 0
str_bus_lineage_8mhz:   db "8 MHz lineage, PIT 1.9968 MHz", 0x0D, 0x0A, 0
str_bus_lineage_10mhz:  db "5/10 MHz lineage, PIT 2.4576 MHz", 0x0D, 0x0A, 0
str_bus_div_counts:     db "PIT counts per 100 DIV BX:", 0
str_bus_ratio:          db "CPU clocks per PIT count: ", 0
str_bus_cpu_mhz:        db "  CPU clock:", 0
str_bus_mhz:            db " MHz", 0x0D, 0x0A, 0
str_bus_vsync_counts:   db "PIT counts per VSYNC: ", 0
str_bus_vsync_rate:     db "  VSYNC:", 0
str_bus_hz:             db " Hz", 0x0D, 0x0A, 0
str_bus_header:         db "Region           Fetch  LODSW  STOSW  MOVSW", 0x0D, 0x0A, 0
str_bus_onboard:        db "RAM 30000h     ", 0
str_bus_cbus:           db "RAM 80000h     ", 0
str_bus_tram:           db "Text RAM A1000h", 0
str_bus_vram:           db "VRAM A8000h    ", 0
str_bus_rom:            db "ROM F8000h     ", 0
str_bus_io:             db "IN AL,42h      ", 0
str_bus_dash:           db "      -", 0
str_bus_micro:          db "Micro tests in RAM 30000h (CPU clocks per group)", 0x0D, 0x0A, 0
str_bus_second_title:   db "Timing tests, more micro tests in RAM 30000h (CPU clocks per group)", 0x0D, 0x0A, 0
str_bus_histogram_title: db 0x0D, 0x0A, "Refresh: PIT counts of 256 single runs of N x MOV BX,AX, from c0 to c0+31 up", 0x0D, 0x0A, 0
str_bus_histogram_run:  db "N=", 0
str_bus_histogram_base: db " c0=", 0

; CPU table: name, DIV BX block long and short runs, calibration clocks x 1000
; of the long minus the short runs over TIMING_REPS, the clocks of one
; instruction of the delay chain and the end of the chain.
CPU_NAME             equ 0
CPU_DIV_LONG         equ 2
CPU_DIV_SHORT        equ 4
CPU_CALIBRATION      equ 6
CPU_CHAIN_CLOCKS     equ 10
CPU_CHAIN_END        equ 12

%macro cpu_entry_data 6
    dw %1, %2, %3
    dd (%2 - %3) * %4 * TIMING_REPS * 1000
    dw %5, %6
%endmacro

; SHL AX,CL with CL = 9 takes 8 + 4 x 9 clocks on the 8086, 7 + 9 on the V30
; and 5 + 9 on the 286. AAM takes 17 clocks on the 386 and 15 on the 486.
cpu_8086: cpu_entry_data str_cpu_8086, DIV_LONG_8086, DIV_SHORT_8086, DIV_BX_CLOCKS_8086, 44, shl_chain_end
cpu_v30:  cpu_entry_data str_cpu_v30, EXEC_LONG, EXEC_SHORT, DIV_BX_CLOCKS_V30, 16, shl_chain_end
cpu_286:  cpu_entry_data str_cpu_286, EXEC_LONG, EXEC_SHORT, DIV_BX_CLOCKS_286, 14, shl_chain_end
cpu_386:  cpu_entry_data str_cpu_386, EXEC_LONG, EXEC_SHORT, DIV_BX_CLOCKS_386, 17, aam_chain_end
cpu_486:  cpu_entry_data str_cpu_486, EXEC_LONG, EXEC_SHORT, DIV_BX_CLOCKS_486, 15, aam_chain_end

; Micro test table: label, group bytes, long run (the short run is a quarter),
; group length and the offset of the rel16 field of a near call in the group
; or 0.
MICRO_LABEL          equ 0
MICRO_PATTERN        equ 2
MICRO_LONG           equ 4
MICRO_LENGTH         equ 6
MICRO_CALL_FIELD     equ 7

; Label, group bytes, long run and the offset of the rel16 field of a near call
; or 0. Every call target and every used return address is even.
%macro micro_tests 0
    micro_test "NOP", {0x90}, MICRO_LONG_FAST, 0
    micro_test "INC AX", {0x40}, MICRO_LONG_FAST, 0
    micro_test "MOV AX,[SI]", {0x8B, 0x04}, MICRO_LONG_FAST, 0
    micro_test "MOV AL,[SI]", {0x8A, 0x04}, MICRO_LONG_FAST, 0
    micro_test "MOV AX,[BX] odd", {0x8B, 0x07}, MICRO_LONG_FAST, 0
    micro_test "MOV [DI],AX", {0x89, 0x05}, MICRO_LONG_FAST, 0
    micro_test "ADD AX,[SI]", {0x03, 0x04}, MICRO_LONG_FAST, 0
    micro_test "ADD [SI],AX", {0x01, 0x04}, MICRO_LONG_FAST, 0
    micro_test "2x MOV AX,[abs]", {0xA1, MICRO_DATA & 0xFF, MICRO_DATA >> 8, 0xA1, MICRO_DATA & 0xFF, MICRO_DATA >> 8}, MICRO_LONG_FAST, 0
    micro_test "MOV [abs],imm", {0xC7, 0x06, MICRO_DATA & 0xFF, MICRO_DATA >> 8, 0x01, 0x00}, MICRO_LONG_FAST, 0
    micro_test "MUL word [SI]", {0xF7, 0x24}, MICRO_LONG_SLOW, 0
    micro_test "PUSH AX;POP AX", {0x50, 0x58}, MICRO_LONG_FAST, 0
    micro_test "MUL CX", {0xF7, 0xE1}, MICRO_LONG_SLOW, 0
    micro_test "MUL CX;MOV AX,[SI]", {0xF7, 0xE1, 0x8B, 0x04}, MICRO_LONG_SLOW, 0
    micro_test "MUL CX;MOV [DI],AX", {0xF7, 0xE1, 0x89, 0x05}, MICRO_LONG_SLOW, 0
    micro_test "MUL CX;MOV AX,[BX] odd", {0xF7, 0xE1, 0x8B, 0x07}, MICRO_LONG_SLOW, 0
    micro_test "2x MUL CX;NOP;MOV AX,[SI]", {0xF7, 0xE1, 0x90, 0x8B, 0x04, 0xF7, 0xE1, 0x90, 0x8B, 0x04}, MICRO_LONG_SLOWEST, 0
    micro_test "MUL CX;NOP;NOP;MOV AX,[SI]", {0xF7, 0xE1, 0x90, 0x90, 0x8B, 0x04}, MICRO_LONG_SLOW, 0
    micro_test "AAM", {0xD4, 0x0A}, MICRO_LONG_SLOW, 0
    micro_test "AAM;MOV AX,[SI]", {0xD4, 0x0A, 0x8B, 0x04}, MICRO_LONG_SLOW, 0
    micro_test "MUL CX;JMP $+2", {0xF7, 0xE1, 0xEB, 0x00}, MICRO_LONG_SLOW, 0
    micro_test "JMP $+2", {0xEB, 0x00}, MICRO_LONG_FAST, 0
    micro_test "CALL $+4;INC SP;INC SP", {0xE8, 0x01, 0x00, 0x90, 0x44, 0x44}, MICRO_LONG_FAST, 0
    micro_test "NOP;CALL near;RET", {0x90, 0xE8, 0x00, 0x00}, MICRO_LONG_SLOW, 2
%endmacro

; First expansion: the table entries.
%assign micro_index 0
%macro micro_test 4
    dw micro_label_ %+ micro_index, micro_pattern_ %+ micro_index, %3
    db micro_pattern_end_ %+ micro_index - micro_pattern_ %+ micro_index, %4
%assign micro_index micro_index + 1
%endmacro
align 16
micro_table:
    micro_tests
micro_table_end:
%unmacro micro_test 4

; Second expansion: the labels and the group bytes.
%assign micro_index 0
%macro micro_test 4
micro_label_ %+ micro_index: db %1, 0
micro_pattern_ %+ micro_index: db %2
micro_pattern_end_ %+ micro_index:
%assign micro_index micro_index + 1
%endmacro
    micro_tests
%unmacro micro_test 4

; Micro tests of the second page. They combine memory operands, NOPs, AAM
; and stack operations to show the V30 prefetch and operand timing.
%macro micro_second_tests 0
    micro_test "MOV AX,[SI];NOP;NOP", {0x8B, 0x04, 0x90, 0x90}, MICRO_LONG_FAST, 0
    micro_test "MOV AX,[SI];MOV [DI],AX", {0x8B, 0x04, 0x89, 0x05}, MICRO_LONG_FAST, 0
    micro_test "MOV AX,[SI];4x NOP", {0x8B, 0x04, 0x90, 0x90, 0x90, 0x90}, MICRO_LONG_FAST, 0
    micro_test "MOV [DI],AX;2x NOP;MOV AX,[SI]", {0x89, 0x05, 0x90, 0x90, 0x8B, 0x04}, MICRO_LONG_FAST, 0
    micro_test "NOP;MOV AX,[SI+0]", {0x90, 0x8B, 0x44, 0x00}, MICRO_LONG_FAST, 0
    micro_test "MOV AX,[SI+0];NOP", {0x8B, 0x44, 0x00, 0x90}, MICRO_LONG_FAST, 0
    micro_test "NOP;MOV AX,[BX+0] odd", {0x90, 0x8B, 0x47, 0x00}, MICRO_LONG_FAST, 0
    micro_test "NOP;ADD [SI+0],AX", {0x90, 0x01, 0x44, 0x00}, MICRO_LONG_FAST, 0
    micro_test "ADD [SI+0],AX;NOP", {0x01, 0x44, 0x00, 0x90}, MICRO_LONG_FAST, 0
    micro_test "AAM;NOP;MOV AX,[SI+0]", {0xD4, 0x0A, 0x90, 0x8B, 0x44, 0x00}, MICRO_LONG_SLOW, 0
    micro_test "MOV AX,[SI];ADD [DI],AX", {0x8B, 0x04, 0x01, 0x05}, MICRO_LONG_FAST, 0
    micro_test "AAM;MOV AX,[SI];MOV [DI],AX", {0xD4, 0x0A, 0x8B, 0x04, 0x89, 0x05}, MICRO_LONG_SLOW, 0
    micro_test "AAM;2x MOV AX,[SI]", {0xD4, 0x0A, 0x8B, 0x04, 0x8B, 0x04}, MICRO_LONG_SLOW, 0
    micro_test "AAM;PUSH AX;ADD SP,2", {0xD4, 0x0A, 0x50, 0x83, 0xC4, 0x02}, MICRO_LONG_SLOW, 0
    micro_test "AAM;MOV [DI],AX", {0xD4, 0x0A, 0x89, 0x05}, MICRO_LONG_SLOW, 0
    micro_test "AAM;PUSH AX;POP AX", {0xD4, 0x0A, 0x50, 0x58}, MICRO_LONG_SLOW, 0
    micro_test "PUSH AX;POP AX;NOP;NOP", {0x50, 0x58, 0x90, 0x90}, MICRO_LONG_FAST, 0
    micro_test "MOV AX,[abs] (8B 06)", {0x8B, 0x06, MICRO_DATA & 0xFF, MICRO_DATA >> 8}, MICRO_LONG_FAST, 0
    micro_test "PUSH AX;ADD SP,2", {0x50, 0x83, 0xC4, 0x02}, MICRO_LONG_FAST, 0
    micro_test "SUB SP,2;POP DX", {0x83, 0xEC, 0x02, 0x5A}, MICRO_LONG_FAST, 0
    micro_test "AAM;NOP;NOP", {0xD4, 0x0A, 0x90, 0x90}, MICRO_LONG_SLOW, 0
    micro_test "AAM;ADD [SI],AX", {0xD4, 0x0A, 0x01, 0x04}, MICRO_LONG_SLOW, 0
    micro_test "AAM;NOP;NOP;MOV AX,[SI]", {0xD4, 0x0A, 0x90, 0x90, 0x8B, 0x04}, MICRO_LONG_SLOW, 0
    micro_test "AAM;4x NOP;MOV AX,[SI]", {0xD4, 0x0A, 0x90, 0x90, 0x90, 0x90, 0x8B, 0x04}, MICRO_LONG_SLOW, 0
%endmacro

%assign micro_index 100
%macro micro_test 4
    dw micro_label_ %+ micro_index, micro_pattern_ %+ micro_index, %3
    db micro_pattern_end_ %+ micro_index - micro_pattern_ %+ micro_index, %4
%assign micro_index micro_index + 1
%endmacro
align 16
micro_second_table:
    micro_second_tests
micro_second_table_end:
%unmacro micro_test 4

%assign micro_index 100
%macro micro_test 4
micro_label_ %+ micro_index: db %1, 0
micro_pattern_ %+ micro_index: db %2
micro_pattern_end_ %+ micro_index:
%assign micro_index micro_index + 1
%endmacro
    micro_second_tests
%unmacro micro_test 4

; Result saving.
result_magic:           db "NEETAN BENCH 1  "
result_run_prefix:      db "NEETAN RUN ", 0
str_result_saved:       db "Results saved on the disk as run ", 0
str_result_failed:      db "Saving the results failed, INT 1Bh status ", 0
str_key_prompt:         db 0x0D, 0x0A, "Press any key to start the extended benchmark.", 0

; Standard 16-entry analog palette (3 bytes per entry: green, red, blue).
analog_palette_table:
    db 0x00, 0x00, 0x00         ; 0: black
    db 0x00, 0x00, 0x07         ; 1: dim blue
    db 0x00, 0x07, 0x00         ; 2: dim red
    db 0x00, 0x07, 0x07         ; 3: dim magenta
    db 0x07, 0x00, 0x00         ; 4: dim green
    db 0x07, 0x00, 0x07         ; 5: dim cyan
    db 0x07, 0x07, 0x00         ; 6: dim yellow
    db 0x07, 0x07, 0x07         ; 7: dim white
    db 0x04, 0x04, 0x04         ; 8: half-bright grey
    db 0x00, 0x00, 0x0F         ; 9: bright blue
    db 0x00, 0x0F, 0x00         ; 10: bright red
    db 0x00, 0x0F, 0x0F         ; 11: bright magenta
    db 0x0F, 0x00, 0x00         ; 12: bright green
    db 0x0F, 0x00, 0x0F         ; 13: bright cyan
    db 0x0F, 0x0F, 0x00         ; 14: bright yellow
    db 0x0F, 0x0F, 0x0F         ; 15: bright white

program_end:

; Every pass of the IPL reads at least one sector.
%ifidn FDD_TYPE, 2DD
%if ipl_load_bytes(0x0100, 0x0400) = 0 || ipl_load_bytes(0x0400, 0x2000) = 0
%error "an IPL pass reads no bytes"
%endif
%else
%if ipl_load_bytes(0x0400, 0x2000) = 0 || ipl_load_bytes(0x2000, 0x4000) = 0
%error "an IPL pass reads no bytes"
%endif
%endif

; Pad the first part to TOTAL_SECTORS * SECTOR_SIZE, the size of its disk
; area.
times TOTAL_SECTORS * SECTOR_SIZE - ($ - $$) db 0

; Second part: the timing pages from the third on, loaded to PART2_ADDRESS.

; Constants of the second part.
PRXCRT_ADDR          equ 0x054C         ; BDA byte: bit 0 DIP SW 1-8, bit 1 GRCG
PRXDUPD_ADDR         equ 0x054D         ; BDA byte: bit 3 flash drawing, bits 1-0 dot mode
PRXGCPTN_ADDR        equ 0x054E         ; BDA bytes: copy of RA 8-15 of the graphics GDC
PRXCRT_DIP_SWITCH_1_8 equ 0x01
PRXCRT_GRCG          equ 0x02
PRXCRT_E_VRAM        equ 0x04           ; the E plane VRAM of the 16-color board
PRXDUPD_EGC          equ 0x40
PRXDUPD_FLASH        equ 0x08
PRXDUPD_GDC_5MHZ     equ 0x04           ; the current clock of the graphics GDC
PRXDUPD_DOT_MODE     equ 0x03
CG_WINDOW_END_SEG    equ 0xA600
CG_WINDOW_PATTERN    equ 0x5A
VRAM_INTENSITY_END_SEG equ 0xE800
HARDWARE_ITEM_SIZE   equ 3
BUSY_ROUNDS          equ 8              ; rounds of 65536 loops of a busy wait
CRT_BIOS_DISPLAY_AREA equ 0x42
CRT_BIOS_DRAW_MODE   equ 0x4A
DRAW_MODE_FLASH      equ 0x06           ; SYNC F = 0
DRAW_MODE_FLASHLESS  equ 0x16           ; SYNC F = 1
LINE_MODE_400        equ 0xC0
LINE_MODE_200_LOWER  equ 0x80
LINE_MODE_200_UPPER  equ 0x40
TEXT_GDC_STATUS_PORT equ 0x60
TEXT_GDC_DATA_PORT   equ 0x62
VSYNC_INTERRUPT_PORT equ 0x64           ; a write arms one VSYNC interrupt
DISPLAY_ATTRIBUTE_SEG equ 0xA300        ; attributes past the 25 visible rows
GDC_STATUS_DATA_READY equ 0x01
GDC_STATUS_FIFO_FULL equ 0x02
GDC_STATUS_HBLANK    equ 0x40
GDC_READ_POLLS       equ 1024
GDC_CURD             equ 0xE0
GDC_CURSOR_BYTES     equ 5
GDC_CURSOR_DAD       equ 3
GDC_EAD_HIGH_MASK    equ 0x03
GDC_MASK             equ 0x4A
GDC_ZOOM             equ 0x46
GDC_TEXTW            equ 0x78           ; TEXTW from RA 8
GDC_WDAT             equ 0x20           ; word transfer, replace
GDC_WDAT_BYTE        equ 0x10           ; low or high byte transfer
GDC_WDAT_LOW         equ 0x30
GDC_WDAT_HIGH        equ 0x38
GDC_RDAT             equ 0xA0
GDC_GCHRD            equ 0x68
GDC_FIGURE_LINE      equ 0x08
GDC_FIGURE_CHARACTER equ 0x10
GDC_FIGURE_ARC       equ 0x20
GDC_FIGURE_RECTANGLE equ 0x40
GDC_DIR_RIGHT        equ 0x02
GDC_DIRECTIONS       equ 8
GDC_MODES            equ 4
GDC_PARAMETER_MASK   equ 0x3FFF
PIC_IRQ2             equ 0x04
PIC_IRQ0_IRQ2        equ 0xFA           ; IMR with every line but IRQ 0 and IRQ 2 masked
INT0A_VECTOR         equ 0x0A * 4
CALENDAR_SECOND      equ 5
CELL_PAGE1           equ 0x01           ; the cell runs with graphics page 1 selected
CELL_CX_FROM_DX      equ 0x04           ; CX is the DX value of the test
NO_VALUE             equ 0xFFFFFFFF
FIGS_LINE_BYTES      equ 9
FIGS_FULL_BYTES      equ 11
FIGS_CHARACTER_BYTES equ 5
FIGS_TRANSFER_BYTES  equ 3
WDAT_DATA            equ 0xA55A
PAGE0_MARKER         equ 0x5AA5
GDC_PLANE_B          equ 0x4000         ; GDC word address of plane B, 0000h is plane E
FIGURE_ADDRESS       equ GDC_PLANE_B + 200 * 40 + 20 ; plane B word of line 200, dot 320
FIGURE_OFFSET        equ (FIGURE_ADDRESS & 0x3FFF) * 2
CENTER_ADDRESS       equ FIGURE_ADDRESS
TEXT_LINE_ADDRESS    equ 0x0800         ; text RAM A1000h
TEXT_LINE_OFFSET     equ 2 * TEXT_LINE_ADDRESS
TEXT_SAVED_WORDS     equ 32
TEXT_MAX_DOTS        equ 256
PATTERN_BYTES        equ 8
MEAN_WIDTH           equ 9
WINDOW_WIDTH         equ 8
WINDOW_ROWS          equ 13
CHAIN_SHIFT          equ 9              ; the CL of the SHL AX,CL delay chain
CHAIN_LENGTH         equ 32
DISPLAY_DELAY        equ 30             ; 3 ms in 0.1 ms
DELAY_DIVISOR        equ 100
CSRW_REPEATS         equ 4
MASK_REPEATS         equ 5
GRCG_DOTS            equ 64
DIRECTION_DOTS       equ 64
DIRECTION_LABEL_WIDTH equ 4
CHARACTER_LABEL      equ 0
CHARACTER_PATTERN    equ 2
CHARACTER_WIDTH      equ 4
CHARACTER_LINES      equ 6
CHARACTER_SIZE       equ 8
CHARACTER_LABEL_WIDTH equ 12
SHAPE_LABEL          equ 0
SHAPE_SETTER         equ 2
SHAPE_DIRECTION      equ 4
SHAPE_FIRST          equ 6
SHAPE_SECOND         equ 8
SHAPE_THIRD          equ 10
SHAPE_SIZE           equ 12
SHAPE_LABEL_WIDTH    equ 18
LINE_COLUMN_DOT      equ 0
LINE_COLUMN_MODE     equ 1
LINE_COLUMN_MINOR    equ 2
LINE_COLUMN_SIZE     equ 3
WDAT_ROW_SIZE        equ 6
WDAT_LABEL_WIDTH     equ 7
WDAT_WIDTH           equ 8
E_PLANE_INDEX        equ 6
MEASURE_FRAMES       equ 4
POLL_UNROLL          equ 8
POLLED_LINES         equ 256
STATUS_SAMPLE_SEG    equ 0x5000         ; free on-board RAM 50000h for status samples
STATUS_SAMPLES       equ 32768
DUTY_POLLS           equ 4096
VSYNC_SAMPLES        equ 16
INT0A_WAITS          equ 4
INT0A_RUNS           equ 16
INT0A_TRIES          equ 64
PIC_ONLY_IRQ2        equ 0xFB           ; IMR with every line but IRQ 2 masked
RTC_SECONDS          equ 10
RTC_LIMIT_HIGH       equ 128            ; 8388608 PIT counts, more than 3 s
RASTER_LABEL_WIDTH   equ 16
GRID_SEG             equ 2
GRID_GRCG            equ 4
GRID_FLAGS           equ 5
GRID_TEST            equ 6
GRID_REGISTERS       equ 7
GRID_EGC             equ 8
GRID_COLUMN_SIZE     equ 10
GRID_LABEL_WIDTH     equ 18
REGISTERS_ZERO       equ 0
REGISTERS_MICRO      equ 1
GAP_ROW_SIZE         equ 2 * TEST_ENTRY_SIZE
GAP_ROWS_FIRST       equ 22
SHIFT_ROW_SIZE       equ 3 * TEST_ENTRY_SIZE
SHIFT_ROWS_FIRST     equ 22
ADDRESSING_ROW_SIZE  equ 5 * TEST_ENTRY_SIZE
MATRIX_LABEL_WIDTH   equ 22
CROSS_LABEL          equ 0
CROSS_DS             equ 2
CROSS_ES             equ 4
CROSS_GRCG           equ 6
CROSS_FLAGS          equ 7
CROSS_TEST           equ 8
CROSS_TESTS          equ 3
CROSS_EGC            equ 14
CROSS_SIZE           equ 16
CROSS_LABEL_WIDTH    equ 20
SCAN_WORD            equ 0xA55A
REFRESH_WORD         equ 0xABAB
REFRESH_RELOAD       equ 64000          ; a multiple of both refresh periods
REFRESH_PERIOD_10MHZ equ 40
REFRESH_PERIOD_8MHZ  equ 32
REFRESH_BIN_SHIFT    equ 2              ; bins of 4 PIT counts
REFRESH_MAX_BINS     equ 10
REFRESH_RUNS         equ 1024
REFRESH_KIND_TEST    equ 0
REFRESH_KIND_SEG     equ 2
REFRESH_KIND_SIZE    equ 4
REFRESH_LABEL_WIDTH  equ 10
REFRESH_MIN_WIDTH    equ 8
REFRESH_WIDTH        equ 6
IRQ_RELOAD           equ 8000
IRQ_GAPS             equ 5
IRQ_ROWS             equ 7
IRQ_TDW_ROW          equ 4
IRQ_EGC_ROW          equ 5
IRQ_LABEL_WIDTH      equ 12
IRQ_WIDTH            equ 8
MOVE_SOURCE          equ 0xE100
MOVE_DESTINATION     equ 0xE300
LINE_MODE_COLUMNS    equ 4
LINE_MODE_ROWS       equ 18
LINE_MODE_LABEL_WIDTH equ 24
LINE_MODE_WIDTH      equ 10
MAP_STEP             equ 2              ; instructions of the delay chain
MAP_ROWS             equ 13
MAP_WIDTH            equ 9
EGC_ACCESS_PORT      equ 0x04A0         ; register 1: plane write disable bits
EGC_FGBG_PORT        equ 0x04A2         ; register 2: pattern source, read plane
EGC_OPE_PORT         equ 0x04A4         ; register 3: read and write modes, ROP
EGC_FG_PORT          equ 0x04A6         ; register 4: foreground color
EGC_MASK_PORT        equ 0x04A8         ; register 5: bit write mask
EGC_BG_PORT          equ 0x04AA         ; register 6: background color
EGC_SHIFT_PORT       equ 0x04AC         ; register 7: direction, bit addresses
EGC_LENGTH_PORT      equ 0x04AE         ; register 8: bit length minus one
MODE2_EGC_COMPATIBLE equ 0x04           ; mode flip-flop 2: GRCG compatible mode
MODE2_EGC_EXTENDED   equ 0x05
MODE2_EGC_LOCK       equ 0x06           ; mode flip-flop 2: 04h and 05h ignored
MODE2_EGC_UNLOCK     equ 0x07
EGC_GRCG_MODE        equ 0x80           ; the GRCG enable bit of 7Ch
EGC_ALL_PLANES       equ 0xFFF0
EGC_PLANE_B          equ 0xFFFE
EGC_PATTERN_SOURCE   equ 0x00FF         ; P = pattern register, read plane B
EGC_FOREGROUND_SOURCE equ 0x40FF        ; P = foreground color, read plane B
EGC_MASK_ALL         equ 0xFFFF
EGC_WORD_LENGTH      equ 0x000F         ; 16 bits
EGC_COPY             equ 0x28F0         ; ROP S, the shifter takes VRAM reads
EGC_READ_BIT13_SET   equ 0x20F0         ; bit 13 set, the compare read bit, ROP S
EGC_READ_BIT13_CLEAR equ 0x00F0         ; bit 13 clear, ROP S
EGC_CPU_DATA         equ 0x2400         ; the CPU data is written
EGC_PATTERN          equ 0x3400         ; the pattern register is written
EGC_ROP_COLOR        equ 0x2CAC         ; ROP S&P|~S&D, shifter takes CPU data
EGC_LINE_COLOR       equ 0x0005         ; planes B and G
EGC_SET_ACCESS       equ 0
EGC_SET_FGBG         equ 2
EGC_SET_OPE          equ 4
EGC_SET_FG           equ 6
EGC_COPY_DESTINATION equ 0x40           ; COPY cells copy DS:0 to ES:40h
EGC_ROW_SIZE         equ 3 * TEST_ENTRY_SIZE
OPCODE_OUT_DX_AX     equ 0xEF
PART2_BSS_ADDRESS    equ PART2_ADDRESS + PART2_MAX_BYTES
PART2_BSS_LIMIT      equ 0xF000

section part2 follows=.text vstart=PART2_ADDRESS
part2_start:

; extended_benchmark - copy the Dhrystone page on the screen to the first
; result page and restore the IMR of the boot and PIT counter 0 in mode 0 with
; the count 65536, as the BIOS leaves it. Then wait for a key, measure the
; timing pages and save the run. Trashes all general registers.
extended_benchmark:
    call result_capture_first_page
    cli
    mov al, [boot_irq_mask]
    out PIC_MASK_PORT, al
    mov al, PIT_COUNTER0_MODE0
    out PIT_CONTROL_PORT, al
    jmp short $+2
    xor al, al
    out PIT_COUNTER0_PORT, al
    jmp short $+2
    out PIT_COUNTER0_PORT, al
    mov si, str_key_prompt
    call print_string
    call wait_key
    call clear_screen
    call measure_bus
    mov di, result_buffer + RESULT_HEADER_BYTES + RESULT_FIRST_TIMING_PAGE * RESULT_PAGE_BYTES
    call result_capture_page
    call clear_screen
    call measure_more_pages
    mov di, result_buffer + RESULT_HEADER_BYTES + (RESULT_PAGES - 1) * RESULT_PAGE_BYTES
    call result_capture_page
    call print_newline
    sti
    jmp save_results

; wait_key - discard the keys in the BIOS key buffer, then wait for a key
; with INT 18h AH=00h. Returns with interrupts disabled. Trashes AX, BX.
wait_key:
    sti
.discard:
    mov ah, KEYBOARD_BIOS_SENSE
    int 0x18
    or bh, bh
    jz .wait
    mov ah, KEYBOARD_BIOS_READ
    int 0x18
    jmp .discard
.wait:
    mov ah, KEYBOARD_BIOS_READ
    int 0x18
    cli
    ret

; measure_more_pages - measure and print the second to the last timing page.
; Every page but the last goes to the result buffer, the last stays on the
; screen. Trashes all general registers.
measure_more_pages:
    call measure_bus_second_page
    mov di, result_buffer + RESULT_HEADER_BYTES + (RESULT_FIRST_TIMING_PAGE + 1) * RESULT_PAGE_BYTES
    call result_capture_page
    call clear_screen
    call measure_part2_pages
    ret

; measure_part2_pages - measure and print the timing pages of the second part.
; Every page but the last goes to the result buffer from timing page
; RESULT_PART1_PAGES on, the last stays on the screen. Saves the gaiji glyph
; and the BIOS work area bytes of the graphics first, and restores the display
; state at the end. Keeps the number of the page with the largest timed run in
; max_page. Trashes all general registers.
measure_part2_pages:
    mov word [page_index], RESULT_PART1_PAGES
    mov word [max_page], 0
    mov word [cell_action], measure_cell
    mov word [cell_cx], 1
    test byte [hardware], HW_GAIJI
    jz .saved
    call gaiji_save
.saved:
    call save_state
    mov si, part2_page_list
.page:
    mov ax, [timing_max_counts]
    mov [page_start_max], ax
    push si
    call [si]
    pop si
    call note_max_page
    add si, 2
    cmp si, part2_page_list_end
    jae .done
    push si
    mov ax, [page_index]
    mov bx, RESULT_PAGE_BYTES
    mul bx
    add ax, result_buffer + RESULT_HEADER_BYTES + RESULT_FIRST_TIMING_PAGE * RESULT_PAGE_BYTES
    mov di, ax
    call result_capture_page
    inc word [page_index]
    call clear_screen
    pop si
    jmp .page
.done:
    call clear_page1
    call restore_display
    ret

; note_max_page - set max_page to the number of the current page in the saved
; result, with the Dhrystone page as page 1, when its runs raised
; timing_max_counts. Trashes AX.
note_max_page:
    mov ax, [timing_max_counts]
    cmp ax, [page_start_max]
    jbe .done
    mov [page_start_max], ax
    mov ax, [page_index]
    add ax, RESULT_FIRST_TIMING_PAGE + 1
    mov [max_page], ax
.done:
    ret

; save_state - read the graphics status bytes PRXCRT and PRXDUPD of the
; BIOS work area and the cursor of the graphics GDC. Trashes AX, CX, DI.
save_state:
    push ds
    xor ax, ax
    mov ds, ax
    mov al, [PRXCRT_ADDR]
    mov ah, [PRXDUPD_ADDR]
    pop ds
    mov [saved_prxcrt], al
    mov [saved_prxdupd], ah
    call use_graphics_gdc
    mov di, graphics_cursor
    jmp selected_gdc_cursor_read

; detect_hardware - detect the CPU, read port 42h into port_b_value and set
; the bits of hardware and use_status_samples. Checks the model bits of the
; BDA at 0500h and 0501h, the RAM size, bit 1 (GRCG) and bit 2 (E plane VRAM)
; of PRXCRT, and bit 6 (EGC) and bit 2 (5 MHz GDC clock) of PRXDUPD. A probe
; confirms the E plane, page 1, the gaiji RAM and the CG window. Trashes all
; general registers.
detect_hardware:
    call detect_cpu
    in al, SYSTEM_PORT_B
    mov [port_b_value], al
    push ds
    xor ax, ax
    mov ds, ax
    mov bl, [BIOS_FLAG0_ADDR]
    mov bh, [BIOS_FLAG1_ADDR]
    mov cl, [PRXCRT_ADDR]
    mov ch, [PRXDUPD_ADDR]
    pop ds
    mov byte [hardware], 0
    mov byte [use_status_samples], 0
    cmp word [cpu_entry], cpu_v30
    jne .model
    mov al, bh
    and al, BIOS_RAM_SIZE_MASK
    cmp al, BIOS_RAM_SIZE_384K
    jb .model
    mov byte [use_status_samples], 1
.model:
    test bl, BIOS_FLAG0_LATER
    jnz .later
    test bh, BIOS_FLAG1_NOT_FIRST
    jz .done
    mov byte [hardware], HW_DOT_ACCESS
    jmp .page1
.later:
    xor al, al
    test cl, PRXCRT_GRCG
    jz .egc
    or al, HW_GRCG
.egc:
    test ch, PRXDUPD_EGC
    jz .gdc_clock
    or al, HW_EGC
.gdc_clock:
    test ch, PRXDUPD_GDC_5MHZ
    jz .dot
    or al, HW_GDC_5MHZ
.dot:
    or al, HW_DOT_ACCESS
    mov [hardware], al
    test cl, PRXCRT_E_VRAM
    jz .u_model
    push bx
    call detect_e_plane
    pop bx
.u_model:
    test bh, BIOS_FLAG1_U
    jnz .gaiji
.page1:
    call detect_page1
.gaiji:
    call detect_gaiji
.done:
    ret

; detect_e_plane - set HW_E_PLANE when two words written to the E plane in
; 16-color mode read back and read zero after the clear. Trashes AX, ES.
detect_e_plane:
    mov al, MODE2_ANALOG
    out MODE_FLIP_FLOP_2_PORT, al
    mov ax, VRAM_INTENSITY_PLANE_SEG
    mov es, ax
    xor ah, ah
    mov word [es:E_PLANE_TEST_OFFSET], E_PLANE_TEST_PATTERN
    mov word [es:E_PLANE_TEST_OFFSET + 2], ~E_PLANE_TEST_PATTERN & 0xFFFF
    cmp word [es:E_PLANE_TEST_OFFSET], E_PLANE_TEST_PATTERN
    jne .clear
    cmp word [es:E_PLANE_TEST_OFFSET + 2], ~E_PLANE_TEST_PATTERN & 0xFFFF
    jne .clear
    mov ah, HW_E_PLANE
.clear:
    mov word [es:E_PLANE_TEST_OFFSET], 0
    mov word [es:E_PLANE_TEST_OFFSET + 2], 0
    cmp word [es:E_PLANE_TEST_OFFSET], 0
    jne .done
    cmp word [es:E_PLANE_TEST_OFFSET + 2], 0
    jne .done
    or [hardware], ah
.done:
    push cs
    pop es
    mov al, MODE2_DIGITAL
    out MODE_FLIP_FLOP_2_PORT, al
    ret

; detect_page1 - set HW_PAGE1 when a word of graphics page 0 and the word at
; the same address with page 1 selected through port A6h keep different
; values. Restores the word of page 1, then the word of page 0, which leaves
; both words intact also when port A6h selects nothing, and selects page 0.
; Trashes AX, BX, CX, DX, SI, DI, ES.
detect_page1:
    mov ax, GRAPHICS_VRAM_SEG
    mov es, ax
    mov di, FIGURE_OFFSET
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov bx, [es:di]
    mov word [es:di], PAGE0_MARKER
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov cx, [es:di]
    mov word [es:di], ~PAGE0_MARKER & 0xFFFF
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov dx, [es:di]
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov si, [es:di]
    mov [es:di], cx
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov [es:di], bx
    push cs
    pop es
    cmp dx, PAGE0_MARKER
    jne .done
    cmp si, ~PAGE0_MARKER & 0xFFFF
    jne .done
    or byte [hardware], HW_PAGE1
.done:
    ret

; detect_gaiji - set HW_GAIJI when line 0 of the gaiji 7621h takes the
; complement of its byte through port A9h in the dot access mode, then
; detect_cg_window. Restores the byte and the access mode of the BIOS.
; Trashes AX, BX.
detect_gaiji:
    call select_gaiji
    mov al, KANJI_DOT_ACCESS
    out MODE_FLIP_FLOP_1_PORT, al
    in al, KANJI_DATA_PORT
    mov bl, al
    not al
    out KANJI_DATA_PORT, al
    in al, KANJI_DATA_PORT
    mov bh, al
    mov al, bl
    out KANJI_DATA_PORT, al
    call kanji_mode_restore
    not bh
    cmp bh, bl
    jne .done
    or byte [hardware], HW_GAIJI
    call detect_cg_window
.done:
    ret

; detect_cg_window - set HW_CG_WINDOW when the byte of the gaiji 7621h at
; A4001h reads back two written patterns. Restores the byte. Trashes AX, BX.
detect_cg_window:
    call select_gaiji
    push es
    mov ax, CG_WINDOW_SEG
    mov es, ax
    mov bl, [es:1]
    mov byte [es:1], CG_WINDOW_PATTERN
    cmp byte [es:1], CG_WINDOW_PATTERN
    jne .restore
    mov byte [es:1], ~CG_WINDOW_PATTERN & 0xFF
    cmp byte [es:1], ~CG_WINDOW_PATTERN & 0xFF
    jne .restore
    or byte [hardware], HW_CG_WINDOW
.restore:
    mov [es:1], bl
    pop es
    ret

; print_hardware - print the CPU, y or n for every optional device and the
; GDC clock as one line and an empty line. Trashes all general registers.
print_hardware:
    mov si, str_bus_cpu
    call print_string
    mov bx, [cpu_entry]
    mov si, [bx + CPU_NAME]
    call print_string
    mov bx, hardware_items
.item:
    mov si, [bx]
    call print_string
    mov al, 'y'
    mov ah, [bx + 2]
    test [hardware], ah
    jnz .mark
    mov al, 'n'
.mark:
    call print_char
    add bx, HARDWARE_ITEM_SIZE
    cmp bx, hardware_items_end
    jb .item
    mov si, str_hw_gdc_25
    test byte [hardware], HW_GDC_5MHZ
    jz .gdc
    mov si, str_hw_gdc_5
.gdc:
    call print_string
    call print_newline
    jmp print_newline

; restore_display - turn the GRCG off, select drawing page 0, restore the
; gaiji glyph, the analog palette of main_entry, 8-color mode and the digital
; palette of the BIOS, each only with its device. Trashes AX, BX, CX, SI, DI.
restore_display:
    call display_ports_off
    test byte [hardware], HW_GAIJI
    jz .gaiji_done
    call gaiji_restore
.gaiji_done:
    test byte [hardware], HW_E_PLANE
    jz .digital
    mov al, MODE2_ANALOG
    out MODE_FLIP_FLOP_2_PORT, al
    mov si, analog_palette_table
    xor bl, bl
.entry:
    mov al, bl
    out PALETTE_PORT_0, al
    lodsb
    out PALETTE_PORT_1, al
    lodsb
    out PALETTE_PORT_2, al
    lodsb
    out PALETTE_PORT_3, al
    inc bl
    cmp bl, ANALOG_PALETTE_ENTRIES
    jb .entry
    mov al, MODE2_DIGITAL
    out MODE_FLIP_FLOP_2_PORT, al
.digital:
    mov al, DIGITAL_PALETTE_0
    out PALETTE_PORT_0, al
    mov al, DIGITAL_PALETTE_1
    out PALETTE_PORT_1, al
    mov al, DIGITAL_PALETTE_2
    out PALETTE_PORT_2, al
    mov al, DIGITAL_PALETTE_3
    out PALETTE_PORT_3, al
    ret

; display_ports_off - turn the GRCG off and select drawing page 0, each only
; with its device. Trashes AL.
display_ports_off:
    xor al, al
    test byte [hardware], HW_GRCG
    jz .page
    out GRCG_MODE_PORT, al
.page:
    test byte [hardware], HW_PAGE1
    jz .done
    out GRAPHICS_DRAW_PAGE_PORT, al
.done:
    ret

; select_gaiji - select line 0 of the left half of the gaiji code 7621h in
; the kanji CG. Trashes AL.
select_gaiji:
    mov al, GAIJI_CODE_SECOND
    out KANJI_CODE_SECOND_PORT, al
    mov al, GAIJI_CODE_FIRST
    out KANJI_CODE_FIRST_PORT, al
    mov al, KANJI_LINE_LEFT
    out KANJI_LINE_PORT, al
    ret

; gaiji_save - read the glyph of the gaiji code into gaiji_glyphs, once
; in the code access mode and once in the dot access mode.
; gaiji_restore - write gaiji_glyphs back in the same modes.
; Both end with the kanji CG access mode of the BIOS data area and line 0 of
; the left half selected. Trash AX, BX, DI.
gaiji_save:
    mov byte [gaiji_write], 0
    jmp gaiji_transfer
gaiji_restore:
    mov byte [gaiji_write], 1
gaiji_transfer:
    call select_gaiji
    mov di, gaiji_glyphs
    mov al, KANJI_CODE_ACCESS
    call .mode
    mov al, KANJI_DOT_ACCESS
    call .mode
    call kanji_mode_restore
    jmp select_gaiji
.mode:
    out MODE_FLIP_FLOP_1_PORT, al
    xor bl, bl
.line:
    mov al, bl
    out KANJI_LINE_PORT, al
    cmp byte [gaiji_write], 0
    jne .write
    in al, KANJI_DATA_PORT
    mov [di], al
    jmp .next
.write:
    mov al, [di]
    out KANJI_DATA_PORT, al
.next:
    inc di
    inc bl
    cmp bl, GAIJI_LINES
    jne .left
    mov bl, KANJI_LINE_LEFT
.left:
    cmp bl, KANJI_LINE_LEFT + GAIJI_LINES
    jb .line
    ret

; kanji_mode_restore - set the kanji CG access mode of the BIOS data area.
; Trashes AX.
kanji_mode_restore:
    push ds
    xor ax, ax
    mov ds, ax
    mov ah, [BIOS_CRT_STATUS_ADDR]
    pop ds
    mov al, KANJI_CODE_ACCESS
    test ah, BIOS_CRT_KANJI_DOT
    jz .write
    mov al, KANJI_DOT_ACCESS
.write:
    out MODE_FLIP_FLOP_1_PORT, al
    ret

; graphics_gdc_command - send the command AL to the graphics GDC through ports
; A0h and A2h once its FIFO is empty, after at most 65536 status reads. Keeps
; CX. Trashes AH.
graphics_gdc_command:
    push cx
    mov ah, al
    xor cx, cx
.wait:
    in al, GDC_STATUS_PORT
    test al, GDC_STATUS_FIFO_EMPTY
    jnz .send
    loop .wait
.send:
    mov al, ah
    out GRAPHICS_GDC_DATA_PORT, al
    pop cx
    ret

; run_list - measure and print the tests from the entry at BX up to DX in
; on-board RAM, two to a row with labels of MICRO_SECOND_LABEL_WIDTH
; columns. DS and ES hold the segment of the test blocks, SI an even word of
; 1, BX an odd word of 1 and DI a free word. Every row ends with a line feed.
; Trashes all general registers.
run_list:
    mov [test_stop], dx
    mov word [micro_column], 0
    mov word [cell_ds], ONBOARD_RAM_SEG
    mov word [cell_es], ONBOARD_RAM_SEG
    mov word [cell_si], MICRO_DATA
    mov word [cell_di], MICRO_DATA + MICRO_WRITE_OFFSET
    mov word [cell_bx], MICRO_ODD_DATA
    mov byte [cell_grcg], 0
    mov word [cell_egc], 0
    mov byte [column_flags], 0
.entry:
    push bx
    mov si, [bx + MICRO_LABEL]
    mov cx, MICRO_SECOND_LABEL_WIDTH
    call print_padded
    pop bx
    push bx
    call test_cell
    pop bx
    add bx, TEST_ENTRY_SIZE
    cmp bx, [test_stop]
    je .done
    inc word [micro_column]
    cmp word [micro_column], 2
    je .row_end
    mov cx, MICRO_COLUMN_GAP
.gap:
    mov al, ' '
    call print_char
    loop .gap
    jmp .entry
.row_end:
    mov word [micro_column], 0
    call print_newline
    jmp .entry
.done:
    jmp print_newline

; run_matrix - measure the tests from the entry at BX up to DX in every
; column from matrix_columns up to matrix_columns_end and print one row per test
; with labels of current_label_width columns. A column gives DS and ES, the GRCG
; mode and the flags of its cells. SI, DI and BX are 0 and the EGC stays off.
; Every row ends with a line feed. Trashes all general registers.
run_matrix:
    mov [test_stop], dx
.row:
    push bx
    mov si, [bx + MICRO_LABEL]
    mov cx, [current_label_width]
    call print_padded
    pop bx
    mov si, [matrix_columns]
.column:
    push si
    push bx
    mov ax, [si + COLUMN_SEG]
    mov [cell_ds], ax
    mov [cell_es], ax
    mov al, [si + COLUMN_GRCG]
    mov [cell_grcg], al
    mov word [cell_egc], 0
    mov al, [si + COLUMN_FLAGS]
    mov [column_flags], al
    xor ax, ax
    mov [cell_si], ax
    mov [cell_di], ax
    mov [cell_bx], ax
    call test_cell
    pop bx
    pop si
    add si, COLUMN_SIZE
    cmp si, [matrix_columns_end]
    jb .column
    call print_newline
    add bx, TEST_ENTRY_SIZE
    cmp bx, [test_stop]
    jb .row
    ret

; run_grid - measure the rows of tests from BX up to DX, grid_stride bytes a
; row, in every grid column from matrix_columns up to matrix_columns_end, and
; print one row per test row with the label of its first test in
; current_label_width columns. A grid column gives the test of the row, DS and
; ES, the GRCG mode, the flags, the register set and the EGC registers of its
; cells. Trashes all general registers.
run_grid:
    mov [test_stop], dx
.row:
    push bx
    mov si, [bx + MICRO_LABEL]
    mov cx, [current_label_width]
    call print_padded
    pop bx
    mov si, [matrix_columns]
.column:
    push si
    push bx
    mov ax, [si + GRID_SEG]
    mov [cell_ds], ax
    mov [cell_es], ax
    mov al, [si + GRID_GRCG]
    mov [cell_grcg], al
    mov ax, [si + GRID_EGC]
    mov [cell_egc], ax
    mov al, [si + GRID_FLAGS]
    mov [column_flags], al
    xor ax, ax
    mov [cell_si], ax
    mov [cell_di], ax
    mov [cell_bx], ax
    cmp byte [si + GRID_REGISTERS], REGISTERS_MICRO
    jne .test
    mov word [cell_si], MICRO_DATA
    mov word [cell_di], MICRO_DATA + MICRO_WRITE_OFFSET
    mov word [cell_bx], MICRO_ODD_DATA
.test:
    mov al, [si + GRID_TEST]
    mov ah, TEST_ENTRY_SIZE
    mul ah
    add bx, ax
    call test_cell
    pop bx
    pop si
    add si, GRID_COLUMN_SIZE
    cmp si, [matrix_columns_end]
    jb .column
    call print_newline
    add bx, [grid_stride]
    cmp bx, [test_stop]
    jb .row
    ret

; run_cross - measure the cross rows from BX up to DX and print one row per
; cross row with labels of current_label_width columns. A cross row gives DS,
; ES, the GRCG mode, the flags, CROSS_TESTS tests and the EGC registers.
; Trashes all general registers.
run_cross:
    mov [test_stop], dx
.row:
    push bx
    mov si, [bx + CROSS_LABEL]
    mov cx, [current_label_width]
    call print_padded
    pop bx
    xor si, si
.column:
    push si
    push bx
    mov ax, [bx + CROSS_DS]
    mov [cell_ds], ax
    mov ax, [bx + CROSS_ES]
    mov [cell_es], ax
    mov al, [bx + CROSS_GRCG]
    mov [cell_grcg], al
    mov ax, [bx + CROSS_EGC]
    mov [cell_egc], ax
    mov al, [bx + CROSS_FLAGS]
    mov [column_flags], al
    xor ax, ax
    mov [cell_si], ax
    mov [cell_di], ax
    mov [cell_bx], ax
    mov bx, [bx + si + CROSS_TEST]
    call test_cell
    pop bx
    pop si
    add si, 2
    cmp si, CROSS_TESTS * 2
    jb .column
    call print_newline
    add bx, CROSS_SIZE
    cmp bx, [test_stop]
    jb .row
    ret

; test_cell - measure the test entry at BX with the registers of cell_ds to
; cell_egc and the flags of the entry and of column_flags, then hand the
; result to cell_action: measure_cell prints the clocks per group,
; measure_cell_value keeps them in cell_value. A cell whose device is missing
; prints a dash or keeps NO_VALUE, see cell_needs. The cell switches to
; 16-color mode, to the dot access mode of the kanji CG and to graphics page 1
; before it reads AX and sets the GRCG and the EGC, and back after the
; measurement. Trashes all general registers.
test_cell:
    mov ah, [bx + TEST_FLAGS]
    or ah, [column_flags]
    mov [cell_flags], ah
    call cell_needs
    mov ah, [hardware]
    not ah
    and al, ah
    jnz .skip
.registers:
    mov ax, [bx + TEST_DX]
    mov [cell_dx], ax
    mov word [cell_cx], 1
    test byte [cell_flags], CELL_CX_FROM_DX
    jz .ax
    mov [cell_cx], ax
.ax:
    mov ax, [bx + TEST_AX]
    mov [cell_ax], ax
    mov word [timing_seg], ONBOARD_RAM_SEG
    call micro_generate_entry
    mov word [timing_prepare], micro_prepare
    test byte [cell_flags], CELL_AT_VSYNC
    jz .display_phase
    mov word [timing_prepare], prepare_vsync
.display_phase:
    test byte [cell_flags], CELL_AT_DISPLAY
    jz .analog
    mov word [timing_prepare], prepare_display
.analog:
    test byte [cell_flags], CELL_ANALOG
    jz .kanji
    mov al, MODE2_ANALOG
    out MODE_FLIP_FLOP_2_PORT, al
.kanji:
    test byte [cell_flags], CELL_KANJI_DOT
    jz .page
    mov al, KANJI_DOT_ACCESS
    out MODE_FLIP_FLOP_1_PORT, al
.page:
    test byte [cell_flags], CELL_PAGE1
    jz .port
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
.port:
    test byte [cell_flags], CELL_AX_FROM_PORT
    jz .memory
    mov dx, [cell_dx]
    in al, dx
    xor ah, ah
    mov [cell_ax], ax
.memory:
    test byte [cell_flags], CELL_AX_FROM_MEMORY
    jz .grcg
    push es
    mov es, [cell_es]
    mov ax, [es:0]
    pop es
    mov [cell_ax], ax
.grcg:
    mov al, [cell_grcg]
    or al, al
    jz .measure
    mov si, grcg_tiles
    call grcg_on
.measure:
    mov si, [cell_egc]
    or si, si
    jz .run
    call egc_on
.run:
    mov word [timing_routine], test_exec
    call [cell_action]
    cmp word [cell_egc], 0
    je .ports
    call egc_off
.ports:
    call display_ports_off
    test byte [cell_flags], CELL_KANJI_DOT
    jz .digital
    call kanji_mode_restore
.digital:
    test byte [cell_flags], CELL_ANALOG
    jz .done
    mov al, MODE2_DIGITAL
    out MODE_FLIP_FLOP_2_PORT, al
.done:
    ret
.skip:
    cmp word [cell_action], measure_cell
    jne .no_value
    jmp print_dash
.no_value:
    mov word [cell_value], NO_VALUE & 0xFFFF
    mov word [cell_value + 2], NO_VALUE >> 16
    ret

; cell_needs - the HW_* bits of the devices that the test entry at BX needs in
; AL: the bits of the entry, the GRCG for a GRCG mode in cell_grcg, the GRCG
; and the EGC for EGC registers in cell_egc, page 1
; for CELL_PAGE1, the E plane for CELL_ANALOG, the dot access mode for
; CELL_KANJI_DOT, the CG window for cell_ds or cell_es in A4000h to A5FFFh and
; the E plane for E0000h to E7FFFh. Expects cell_flags. Keeps BX.
cell_needs:
    mov al, [bx + TEST_NEEDS]
    cmp byte [cell_grcg], 0
    je .egc
    or al, HW_GRCG
.egc:
    cmp word [cell_egc], 0
    je .page1
    or al, HW_GRCG | HW_EGC
.page1:
    mov ah, [cell_flags]
    test ah, CELL_PAGE1
    jz .analog
    or al, HW_PAGE1
.analog:
    test ah, CELL_ANALOG
    jz .kanji
    or al, HW_E_PLANE
.kanji:
    test ah, CELL_KANJI_DOT
    jz .segments
    or al, HW_DOT_ACCESS
.segments:
    mov dx, [cell_ds]
    call .segment
    mov dx, [cell_es]
.segment:
    cmp dx, CG_WINDOW_SEG
    jb .done
    cmp dx, CG_WINDOW_END_SEG
    jae .e_plane
    or al, HW_CG_WINDOW
    ret
.e_plane:
    cmp dx, VRAM_INTENSITY_PLANE_SEG
    jb .done
    cmp dx, VRAM_INTENSITY_END_SEG
    jae .done
    or al, HW_E_PLANE
.done:
    ret

; measure_cell_value - measure_counts, then keep the CPU clocks per iteration
; x 100 in cell_value, the value measure_cell prints.
measure_cell_value:
    call measure_counts
    mov ax, [timing_sum]
    mov [div_num], ax
    mov ax, [timing_sum + 2]
    mov [div_num + 2], ax
    mov bx, [cpu_per_pit_x1000]
    call mul32_16
    mov ax, [timing_long]
    sub ax, [timing_short]
    mov bx, TIMING_REPS * 10
    mul bx
    mov [div_den], ax
    mov [div_den + 2], dx
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov [cell_value], ax
    mov ax, [div_quot + 2]
    mov [cell_value + 2], ax
    ret

; grcg_on - write the GRCG mode AL and the GRCG_TILE_COUNT tiles at CS:SI.
; Trashes AL, CX, SI.
grcg_on:
    out GRCG_MODE_PORT, al
    mov cx, GRCG_TILE_COUNT
.tile:
    cs lodsb
    out GRCG_TILE_PORT, al
    loop .tile
    ret

; egc_on - wait until the graphics GDC is idle, set the GRCG enable bit of
; 7Ch, switch the EGC to the extended mode and write its registers: the
; access, pattern source, operation and foreground color words at CS:SI, the
; full bit mask, background color 0, shift 0 and a bit length of 16. Trashes
; AX, DX, SI.
egc_on:
    call graphics_gdc_wait_idle
    mov al, EGC_GRCG_MODE
    out GRCG_MODE_PORT, al
    mov al, MODE2_EGC_UNLOCK
    out MODE_FLIP_FLOP_2_PORT, al
    mov al, MODE2_EGC_EXTENDED
    out MODE_FLIP_FLOP_2_PORT, al
    mov al, MODE2_EGC_LOCK
    out MODE_FLIP_FLOP_2_PORT, al
    mov dx, EGC_ACCESS_PORT
    cs lodsw
    out dx, ax
    mov dx, EGC_FGBG_PORT
    mov ax, EGC_PATTERN_SOURCE
    out dx, ax
    mov dx, EGC_MASK_PORT
    mov ax, EGC_MASK_ALL
    out dx, ax
    mov dx, EGC_FGBG_PORT
    cs lodsw
    out dx, ax
    mov dx, EGC_OPE_PORT
    cs lodsw
    out dx, ax
    mov dx, EGC_FG_PORT
    cs lodsw
    out dx, ax
    xor ax, ax
    mov dx, EGC_BG_PORT
    out dx, ax
    mov dx, EGC_SHIFT_PORT
    out dx, ax
    mov dx, EGC_LENGTH_PORT
    mov ax, EGC_WORD_LENGTH
    out dx, ax
    ret

; egc_off - wait until the graphics GDC is idle, enable all planes, switch the
; EGC back to the GRCG compatible mode and turn the GRCG off. Trashes AX, DX.
egc_off:
    call graphics_gdc_wait_idle
    mov dx, EGC_ACCESS_PORT
    mov ax, EGC_ALL_PLANES
    out dx, ax
    mov al, MODE2_EGC_UNLOCK
    out MODE_FLIP_FLOP_2_PORT, al
    mov al, MODE2_EGC_COMPATIBLE
    out MODE_FLIP_FLOP_2_PORT, al
    mov al, MODE2_EGC_LOCK
    out MODE_FLIP_FLOP_2_PORT, al
    xor al, al
    out GRCG_MODE_PORT, al
    ret

; prepare_vsync - micro_prepare, then wait for the rising edge of VSYNC.
; wait_vsync - wait for the rising edge of VSYNC, at most 65536 status
; reads for each level. Both keep CX and trash AL, DX.
prepare_vsync:
    call micro_prepare
wait_vsync:
    mov dx, GDC_STATUS_PORT

; wait_vsync_port - wait_vsync on the status port DX.
wait_vsync_port:
    push cx
    xor cx, cx
.low:
    in al, dx
    test al, GDC_STATUS_VSYNC
    jz .rise
    loop .low
.rise:
    in al, dx
    test al, GDC_STATUS_VSYNC
    jnz .done
    loop .rise
.done:
    pop cx
    ret

; prepare_display - micro_prepare, then wait for the rising edge of VSYNC
; and 10 ms more, the middle of the displayed lines. Keeps CX.
prepare_display:
    call micro_prepare
    call wait_vsync
    call pit_read
    mov dx, ax
.wait:
    call pit_read
    mov bx, dx
    sub bx, ax
    cmp bx, [pit_hz_div100]
    jb .wait
    ret

; test_exec - far call timing_far with DS, ES, SI, DI, BX, AX, CX and DX from
; cell_ds to cell_cx and BP pointing to a word of 1 in SS. Sets the words of
; micro_exec in on-board RAM first.
test_exec:
    push ds
    push es
    push bp
    mov word [micro_stack_data], 1
    mov bp, micro_stack_data
    mov ax, ONBOARD_RAM_SEG
    mov ds, ax
    mov word [MICRO_DATA], 1
    mov word [MICRO_ODD_DATA - 1], 0x0100
    mov word [MICRO_ODD_DATA + 1], 0
    mov es, [cs:cell_es]
    mov si, [cs:cell_si]
    mov di, [cs:cell_di]
    mov bx, [cs:cell_bx]
    mov dx, [cs:cell_dx]
    mov ax, [cs:cell_ax]
    mov cx, [cs:cell_cx]
    mov ds, [cs:cell_ds]
    call far [cs:timing_far]
    pop bp
    pop es
    pop ds
    ret

; matrix_header - print the title at SI and the column header of the
; columns AX..CX of BX bytes each after a label of DI columns.
matrix_header:
    mov [matrix_columns], ax
    mov [matrix_columns_end], cx
    mov [current_label_width], di
    mov [matrix_column_size], bx
    call print_string
    mov cx, [current_label_width]
    mov si, str_group
    call print_padded
    mov si, [matrix_columns]
.header:
    push si
    mov si, [si + COLUMN_LABEL]
    call print_string
    pop si
    add si, [matrix_column_size]
    cmp si, [matrix_columns_end]
    jb .header
    jmp print_newline

; use_graphics_gdc, use_text_gdc - set selected_gdc_status_port and
; selected_gdc_data_port to the ports of the graphics GDC (A0h, A2h) or of the
; text GDC (60h, 62h). Every selected_gdc_* routine uses these ports.
use_graphics_gdc:
    mov word [selected_gdc_status_port], GDC_STATUS_PORT
    mov word [selected_gdc_data_port], GRAPHICS_GDC_DATA_PORT
    ret

use_text_gdc:
    mov word [selected_gdc_status_port], TEXT_GDC_STATUS_PORT
    mov word [selected_gdc_data_port], TEXT_GDC_DATA_PORT
    ret

; selected_gdc_wait_room - wait until the FIFO of the selected GDC is not
; full, at most 65536 reads of selected_gdc_status_port. Trashes AL.
selected_gdc_wait_room:
    push cx
    push dx
    mov dx, [selected_gdc_status_port]
    xor cx, cx
.poll:
    in al, dx
    test al, GDC_STATUS_FIFO_FULL
    jz .done
    loop .poll
.done:
    pop dx
    pop cx
    ret

; selected_gdc_command - send the command AL to selected_gdc_data_port once
; the FIFO of the selected GDC has room. Keeps all registers.
selected_gdc_command:
    push ax
    call selected_gdc_wait_room
    pop ax
    push dx
    mov dx, [selected_gdc_data_port]
    out dx, al
    pop dx
    ret

; selected_gdc_parameter - send the parameter AL to selected_gdc_status_port
; once the FIFO of the selected GDC has room. Keeps all registers.
selected_gdc_parameter:
    push ax
    call selected_gdc_wait_room
    pop ax
    push dx
    mov dx, [selected_gdc_status_port]
    out dx, al
    pop dx
    ret

; selected_gdc_parameter_word - send AX as two parameters to the selected GDC,
; low byte first, each after a wait for room in the FIFO. Keeps all registers.
selected_gdc_parameter_word:
    call selected_gdc_parameter
    xchg al, ah
    call selected_gdc_parameter
    xchg al, ah
    ret

; selected_gdc_idle - wait for an empty FIFO and the drawing flag clear on
; selected_gdc_status_port, at most 65536 status reads. Trashes AL.
selected_gdc_idle:
    push cx
    push dx
    mov dx, [selected_gdc_status_port]
    xor cx, cx
.poll:
    in al, dx
    and al, GDC_STATUS_IDLE_MASK
    cmp al, GDC_STATUS_FIFO_EMPTY
    je .done
    loop .poll
.done:
    pop dx
    pop cx
    ret

; selected_gdc_read - read one FIFO byte of the selected GDC into AL once DATA
; READY is set, at most GDC_READ_POLLS reads of selected_gdc_status_port. AL
; is 0 and carry set after a timeout. Keeps the other registers.
selected_gdc_read:
    push cx
    push dx
    mov dx, [selected_gdc_status_port]
    mov cx, GDC_READ_POLLS
.poll:
    in al, dx
    test al, GDC_STATUS_DATA_READY
    jnz .read
    loop .poll
    xor al, al
    stc
    jmp .done
.read:
    mov dx, [selected_gdc_data_port]
    in al, dx
    clc
.done:
    pop dx
    pop cx
    ret

; selected_gdc_csrw - CSRW to the word address AX with the dot BL on the
; selected GDC. Keeps all registers.
selected_gdc_csrw:
    push ax
    push cx
    mov al, GDC_CSRW
    call selected_gdc_command
    pop cx
    pop ax
    call selected_gdc_parameter_word
    push ax
    push cx
    mov al, bl
    mov cl, 4
    shl al, cl
    call selected_gdc_parameter
    pop cx
    pop ax
    ret

; selected_gdc_figs - send FIGS with the first figs_bytes bytes of
; figs_parameters to the selected GDC. Keeps all registers but AL.
selected_gdc_figs:
    push cx
    push si
    mov al, GDC_FIGS
    call selected_gdc_command
    mov si, figs_parameters
    mov cl, [figs_bytes]
    xor ch, ch
.byte:
    lodsb
    call selected_gdc_parameter
    loop .byte
    pop si
    pop cx
    ret

; selected_gdc_cursor_read - CURD of the selected GDC into the 5 bytes at DI:
; EAD low, middle and high, dAD low and high. Trashes AL, CX, DI.
selected_gdc_cursor_read:
    call selected_gdc_idle
    mov al, GDC_CURD
    call selected_gdc_command
    mov cx, GDC_CURSOR_BYTES
.byte:
    call selected_gdc_read
    mov [di], al
    inc di
    loop .byte
    ret

; selected_gdc_cursor_write - CSRW on the selected GDC to the cursor of the 5
; CURD bytes at SI. The dot is the lowest set bit of dAD. Trashes AX, BX, CX.
selected_gdc_cursor_write:
    mov ax, [si + GDC_CURSOR_DAD]
    xor bl, bl
    mov cx, 16
.dot:
    shr ax, 1
    jc .found
    inc bl
    loop .dot
    xor bl, bl
.found:
    mov al, GDC_CSRW
    call selected_gdc_command
    mov al, [si]
    call selected_gdc_parameter
    mov al, [si + 1]
    call selected_gdc_parameter
    mov al, [si + 2]
    and al, GDC_EAD_HIGH_MASK
    mov cl, 4
    shl bl, cl
    or al, bl
    call selected_gdc_parameter
    jmp selected_gdc_idle

; selected_gdc_figs_reset - FIGS with the values after a GDC reset to the
; selected GDC. Trashes AL.
selected_gdc_figs_reset:
    push si
    push cx
    mov si, figs_reset_bytes
    mov al, GDC_FIGS
    call selected_gdc_command
    mov cx, FIGS_FULL_BYTES
.byte:
    lodsb
    call selected_gdc_parameter
    loop .byte
    pop cx
    pop si
    ret

; Figure parameters in figs_parameters. Each routine sets P1 from AL (the
; direction) and the parameters after it, and the byte count. Trash AX, BX,
; CX.
; set_line - CX dots, BX of them along the minor axis: DC = CX - 1,
; D = 2 BX - DC, D2 = 2 (BX - DC), D1 = 2 BX.
set_line:
    or al, GDC_FIGURE_LINE
    mov [figs_parameters], al
    dec cx
    mov [figs_parameters + 1], cx
    shl bx, 1
    mov ax, bx
    sub ax, cx
    and ax, GDC_PARAMETER_MASK
    mov [figs_parameters + 3], ax
    mov ax, bx
    sub ax, cx
    sub ax, cx
    and ax, GDC_PARAMETER_MASK
    mov [figs_parameters + 5], ax
    and bx, GDC_PARAMETER_MASK
    mov [figs_parameters + 7], bx
    mov byte [figs_bytes], FIGS_LINE_BYTES
    ret

; set_rectangle - a rectangle of BX dots along the first side and CX dots
; along the second: DC = 3, D = BX - 1, D2 = CX - 1, D1 = -1, DM = BX - 1.
set_rectangle:
    or al, GDC_FIGURE_RECTANGLE
    mov [figs_parameters], al
    mov word [figs_parameters + 1], 3
    dec bx
    mov [figs_parameters + 3], bx
    dec cx
    mov [figs_parameters + 5], cx
    mov word [figs_parameters + 7], GDC_PARAMETER_MASK
    mov [figs_parameters + 9], bx
    mov byte [figs_bytes], FIGS_FULL_BYTES
    ret

; set_arc - an arc of radius BX, DC = CX and DM = DX: D = BX - 1,
; D2 = 2 (BX - 1), D1 = -1.
set_arc:
    or al, GDC_FIGURE_ARC
    mov [figs_parameters], al
    mov [figs_parameters + 1], cx
    dec bx
    mov [figs_parameters + 3], bx
    shl bx, 1
    mov [figs_parameters + 5], bx
    mov word [figs_parameters + 7], GDC_PARAMETER_MASK
    mov [figs_parameters + 9], dx
    mov byte [figs_bytes], FIGS_FULL_BYTES
    ret

; set_character - a graphics character of CX lines of BX dots: DC = CX - 1,
; D = BX.
set_character:
    or al, GDC_FIGURE_CHARACTER
    mov [figs_parameters], al
    dec cx
    mov [figs_parameters + 1], cx
    mov [figs_parameters + 3], bx
    mov byte [figs_bytes], FIGS_CHARACTER_BYTES
    ret

; set_transfer - a WDAT or RDAT of CX words: DC = CX - 1.
set_transfer:
    mov [figs_parameters], al
    dec cx
    mov [figs_parameters + 1], cx
    mov byte [figs_bytes], FIGS_TRANSFER_BYTES
    ret

; selected_gdc_sample - one timed run of the selected GDC. Calls
; gdc_run_setup, waits for idle, calls gdc_run_sync, reads the PIT, calls
; gdc_run_start and polls selected_gdc_status_port for the end: with
; gdc_run_flag_mode set the run counts only after the drawing flag shows
; within GDC_START_POLLS status reads, then the run ends with an empty FIFO
; and the drawing flag clear. With gdc_run_flag_time set the PIT is read again
; at the flag. With gdc_run_count_gaps set the falls of the drawing flag
; before the end add to gdc_run_gaps. Adds a counted run to gdc_run_sum,
; gdc_run_minimum, gdc_run_maximum and gdc_run_count. Trashes all general
; registers.
selected_gdc_sample:
    call [gdc_run_setup]
    call selected_gdc_idle
    call [gdc_run_sync]
    call pit_read
    mov [pit_t0], ax
    call [gdc_run_start]
    mov dx, [selected_gdc_status_port]
    cmp byte [gdc_run_flag_mode], 0
    je .end
    mov cx, GDC_START_POLLS
.start:
    in al, dx
    test al, GDC_STATUS_DRAWING
    jnz .flag
    loop .start
    ret
.flag:
    inc word [gdc_run_seen]
    cmp byte [gdc_run_flag_time], 0
    je .end
    call pit_read
    mov [gdc_run_t_flag], ax
.end:
    xor cx, cx
    cmp byte [gdc_run_count_gaps], 0
    jne .gaps
.poll:
    in al, dx
    and al, GDC_STATUS_IDLE_MASK
    cmp al, GDC_STATUS_FIFO_EMPTY
    je .done
    loop .poll
    mov byte [gdc_run_timeout], 1
    ret
.gaps:
    mov bl, GDC_STATUS_DRAWING
.gap_poll:
    in al, dx
    mov ah, al
    and al, GDC_STATUS_IDLE_MASK
    cmp al, GDC_STATUS_FIFO_EMPTY
    je .done
    and ah, GDC_STATUS_DRAWING
    cmp ah, bl
    je .gap_next
    or ah, ah
    jnz .gap_store
    inc word [gdc_run_gaps]
.gap_store:
    mov bl, ah
.gap_next:
    loop .gap_poll
    mov byte [gdc_run_timeout], 1
    ret
.done:
    call pit_read
    mov dx, [pit_t0]
    sub dx, ax
    cmp dx, [timing_max_counts]
    jbe .minimum
    mov [timing_max_counts], dx
.minimum:
    cmp dx, [gdc_run_minimum]
    jae .maximum
    mov [gdc_run_minimum], dx
.maximum:
    cmp dx, [gdc_run_maximum]
    jbe .add
    mov [gdc_run_maximum], dx
.add:
    add [gdc_run_sum], dx
    adc word [gdc_run_sum + 2], 0
    inc word [gdc_run_count]
    cmp byte [gdc_run_flag_time], 0
    je .return
    mov ax, [pit_t0]
    sub ax, [gdc_run_t_flag]
    add [gdc_run_flag_sum], ax
    adc word [gdc_run_flag_sum + 2], 0
.return:
    ret

; gdc_run_no_sync, gdc_run_no_setup - an empty step of selected_gdc_sample.
gdc_run_no_sync:
gdc_run_no_setup:
    ret

; selected_gdc_cell - clear the gdc_run_* statistics and run
; selected_gdc_sample gdc_run_reps times. Runs without gdc_run_sync start
; after a random delay. Trashes all general registers.
selected_gdc_cell:
    xor ax, ax
    mov [gdc_run_sum], ax
    mov [gdc_run_sum + 2], ax
    mov [gdc_run_flag_sum], ax
    mov [gdc_run_flag_sum + 2], ax
    mov [gdc_run_maximum], ax
    mov [gdc_run_count], ax
    mov [gdc_run_seen], ax
    mov [gdc_run_gaps], ax
    mov [gdc_run_timeout], al
    mov word [gdc_run_minimum], 0xFFFF
    mov ax, [gdc_run_reps]
    mov [gdc_run_rep], ax
.rep:
    cmp word [gdc_run_sync], gdc_run_no_sync
    jne .sample
    call random_delay
.sample:
    call selected_gdc_sample
    dec word [gdc_run_rep]
    jnz .rep
    ret

; gdc_run_defaults - select the graphics GDC and set the run values: flag
; mode, no flag time, no gap count, no setup, no sync and GDC_DRAW_REPS runs.
gdc_run_defaults:
    call use_graphics_gdc
    mov byte [gdc_run_flag_mode], 1
    mov byte [gdc_run_flag_time], 0
    mov byte [gdc_run_count_gaps], 0
    mov word [gdc_run_setup], gdc_run_no_setup
    mov word [gdc_run_sync], gdc_run_no_sync
    mov word [gdc_run_reps], GDC_DRAW_REPS
    ret

; Printing the statistics of selected_gdc_cell. A field of CX columns, then the
; marker: T after a timeout, ! when no run counted, ? when some runs did not
; show the drawing flag, a space otherwise.
; print_mean - the mean CPU clocks of the counted runs and the marker.
; print_flag_mean - the mean CPU clocks from the start to the flag.
; print_minimum, print_maximum - the smallest and largest CPU clocks.
; All trash all general registers.
print_mean:
    cmp word [gdc_run_count], 0
    je .empty
    mov ax, [gdc_run_sum]
    mov dx, [gdc_run_sum + 2]
    mov bx, [gdc_run_count]
    call print_counts
    jmp print_marker
.empty:
    call print_dash_field
print_marker:
    mov al, 'T'
    cmp byte [gdc_run_timeout], 0
    jne .print
    mov al, '!'
    cmp word [gdc_run_count], 0
    je .print
    mov al, '?'
    mov bx, [gdc_run_count]
    cmp bx, [gdc_run_reps]
    jb .print
    mov al, ' '
.print:
    jmp print_char

print_flag_mean:
    cmp word [gdc_run_count], 0
    je print_dash_field
    mov ax, [gdc_run_flag_sum]
    mov dx, [gdc_run_flag_sum + 2]
    mov bx, [gdc_run_count]
    jmp print_counts

print_minimum:
    mov ax, [gdc_run_minimum]
    jmp print_extreme
print_maximum:
    mov ax, [gdc_run_maximum]
print_extreme:
    cmp word [gdc_run_count], 0
    je print_dash_field
    xor dx, dx
    mov bx, 1
    jmp print_counts

; print_dash_field - print CX - 1 spaces and a dash. Trashes AX, CX.
print_dash_field:
    dec cx
    jz .dash
.space:
    mov al, ' '
    call print_char
    loop .space
.dash:
    mov al, '-'
    jmp print_char

; gdc_run_mean_value - the mean CPU clocks x 100 of the counted runs of
; selected_gdc_cell in cell_value, NO_VALUE without a counted run or after a
; timeout. Trashes all general registers.
gdc_run_mean_value:
    mov word [cell_value], NO_VALUE & 0xFFFF
    mov word [cell_value + 2], NO_VALUE >> 16
    cmp word [gdc_run_count], 0
    je .done
    cmp byte [gdc_run_timeout], 0
    jne .done
    mov ax, [gdc_run_sum]
    mov dx, [gdc_run_sum + 2]
    mov bx, [gdc_run_count]
    call counts_value
    mov [cell_value], ax
    mov [cell_value + 2], dx
.done:
    ret

; print_value - print the value x 100 DX:AX in a field of CX columns, a
; dash for NO_VALUE. Trashes all general registers.
print_value:
    cmp dx, NO_VALUE >> 16
    jne .print
    cmp ax, NO_VALUE & 0xFFFF
    je print_dash_field
.print:
    mov bx, cx
    jmp print_fixed2

; print_hex_word - print AX as four hex digits and h. Trashes AX.
print_hex_word:
    push ax
    mov al, ah
    call print_hex_byte
    pop ax
    call print_hex_byte
    mov al, 'h'
    jmp print_char

; Setup, sync and start steps of selected_gdc_sample.
; selected_gdc_setup_figure - on the selected GDC: CSRW to gdc_run_address
; with the dot gdc_run_dot, the WDAT mode command gdc_run_mode when it is not
; 0, MASK FFFFh when gdc_run_full_mask is set, and FIGS of figs_parameters.
selected_gdc_setup_figure:
    mov ax, [gdc_run_address]
    mov bl, [gdc_run_dot]
    call selected_gdc_csrw
    mov al, [gdc_run_mode]
    or al, al
    jz .mask
    call selected_gdc_command
.mask:
    cmp byte [gdc_run_full_mask], 0
    je .figs
    mov al, GDC_MASK
    call selected_gdc_command
    mov ax, 0xFFFF
    call selected_gdc_parameter_word
.figs:
    jmp selected_gdc_figs

; selected_gdc_start_command - send the command gdc_run_command to
; selected_gdc_data_port with no wait.
selected_gdc_start_command:
    mov dx, [selected_gdc_data_port]
    mov al, [gdc_run_command]
    out dx, al
    ret

; selected_gdc_start_wdat - send WDAT gdc_run_command and its parameter bytes
; to the selected GDC with no wait: the word WDAT_DATA for a word transfer,
; its low byte for a byte transfer.
selected_gdc_start_wdat:
    mov dx, [selected_gdc_data_port]
    mov al, [gdc_run_command]
    out dx, al
    mov dx, [selected_gdc_status_port]
    mov al, WDAT_DATA & 0xFF
    out dx, al
    test byte [gdc_run_command], GDC_WDAT_BYTE
    jnz .done
    mov al, WDAT_DATA >> 8
    out dx, al
.done:
    ret

; selected_gdc_start_rdat - send RDAT to the selected GDC and read the 2
; gdc_run_words bytes of its FIFO. A byte that does not come in time ends the
; reads and adds to gdc_run_gaps.
selected_gdc_start_rdat:
    mov dx, [selected_gdc_data_port]
    mov al, GDC_RDAT
    out dx, al
    mov cx, [gdc_run_words]
    shl cx, 1
.byte:
    call selected_gdc_read
    jc .missing
    loop .byte
    ret
.missing:
    inc word [gdc_run_gaps]
    ret

; selected_gdc_start_figure - selected_gdc_setup_figure and FIGD on the
; selected GDC, all without the idle wait.
selected_gdc_start_figure:
    call selected_gdc_setup_figure
    mov al, GDC_FIGD
    jmp selected_gdc_command

; selected_gdc_start_two_figures - FIGD, then CSRW, FIGS and FIGD of the same
; figure on the selected GDC.
selected_gdc_start_two_figures:
    mov al, GDC_FIGD
    call selected_gdc_command
    jmp selected_gdc_start_figure

; graphics_gdc_start_csrw_repeat - gdc_run_repeat CSRW commands to
; gdc_run_address, dot 0, through ports A0h and A2h of the graphics GDC with
; no wait.
graphics_gdc_start_csrw_repeat:
    mov cx, [gdc_run_repeat]
    mov bx, [gdc_run_address]
.command:
    mov al, GDC_CSRW
    out GRAPHICS_GDC_DATA_PORT, al
    mov al, bl
    out GRAPHICS_GDC_PARAMETER_PORT, al
    mov al, bh
    out GRAPHICS_GDC_PARAMETER_PORT, al
    xor al, al
    out GRAPHICS_GDC_PARAMETER_PORT, al
    loop .command
    ret

; graphics_gdc_start_mask_repeat - gdc_run_repeat MASK FFFFh commands through
; ports A0h and A2h of the graphics GDC with no wait.
graphics_gdc_start_mask_repeat:
    mov cx, [gdc_run_repeat]
.command:
    mov al, GDC_MASK
    out GRAPHICS_GDC_DATA_PORT, al
    mov al, 0xFF
    out GRAPHICS_GDC_PARAMETER_PORT, al
    out GRAPHICS_GDC_PARAMETER_PORT, al
    loop .command
    ret

; graphics_gdc_sync_vsync_delay - wait for the rising edge of VSYNC on port
; A0h of the graphics GDC and delay_counts PIT counts more.
graphics_gdc_sync_vsync_delay:
    call wait_vsync
    call pit_read
    mov bx, ax
.wait:
    call pit_read
    mov dx, bx
    sub dx, ax
    cmp dx, [delay_counts]
    jb .wait
    ret

; graphics_gdc_sync_hblank - wait for the rising edge of VSYNC on port A0h of
; the graphics GDC, display_counts PIT counts into the displayed lines, then
; the rising edge of HBLANK on the same port, at most 65536 status reads, then
; the delay chain from chain_entry.
graphics_gdc_sync_hblank:
    mov ax, [display_counts]
    mov [delay_counts], ax
    call graphics_gdc_sync_vsync_delay
    mov dx, GDC_STATUS_PORT
    xor cx, cx
.high:
    in al, dx
    test al, GDC_STATUS_HBLANK
    jz .low
    loop .high
.low:
    in al, dx
    test al, GDC_STATUS_HBLANK
    jnz .edge
    loop .low
.edge:
    mov cl, CHAIN_SHIFT
    call [chain_entry]
    ret

; shl_chain - CHAIN_LENGTH SHL AX,CL, the delay chain of the 8086, the V30
; and the 286 with CL = CHAIN_SHIFT.
shl_chain:
    times CHAIN_LENGTH shl ax, cl
shl_chain_end:
    ret

; aam_chain - CHAIN_LENGTH AAM, the delay chain of the 386 and the 486. An
; AAM has the size of a SHL AX,CL.
aam_chain:
    times CHAIN_LENGTH aam
aam_chain_end:
    ret

; set_chain - set chain_entry for a delay of AX instructions of the delay
; chain of the CPU. Trashes AX.
set_chain:
    push bx
    shl ax, 1
    neg ax
    mov bx, [cpu_entry]
    add ax, [bx + CPU_CHAIN_END]
    mov [chain_entry], ax
    pop bx
    ret

; chain_clocks - AX := AX x the clocks of one instruction of the delay chain
; of the CPU. Trashes DX.
chain_clocks:
    push bx
    mov bx, [cpu_entry]
    mul word [bx + CPU_CHAIN_CLOCKS]
    pop bx
    ret

; line_cell - time a line of CX dots to the right from gdc_run_address on the
; graphics GDC with the current setup values. Trashes all general registers.
line_cell:
    mov al, GDC_DIR_RIGHT
    xor bx, bx
    call set_line
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov byte [gdc_run_command], GDC_FIGD
    mov word [gdc_run_start], selected_gdc_start_command
    jmp selected_gdc_cell

; page_draw_mode - print PRXCRT, PRXDUPD and the page 1 check, then the GDC
; lines of graphics_draw_cell and lines from VSYNC + D with the SYNC F bit set
; through INT 18h AH=4Ah to flash (F=0) and to flashless (F=1) drawing.
; Restores the drawing mode of PRXDUPD bit 3. Skips the cells of the F bit
; when PRXCRT bit 0 (DIP SW 1-8) is set, the BIOS call does nothing then.
; Trashes all general registers.
page_draw_mode:
    mov si, str_draw_mode_title
    call print_string
    mov si, str_prxcrt
    call print_string
    mov al, [saved_prxcrt]
    call print_hex_byte
    mov si, str_prxdupd
    call print_string
    mov al, [saved_prxdupd]
    call print_hex_byte
    mov si, str_page1_check
    call print_string
    call page1_check
    call print_newline
    test byte [saved_prxcrt], PRXCRT_DIP_SWITCH_1_8
    jz .cells
    mov si, str_draw_mode_skipped
    jmp print_string
.cells:
    mov si, str_draw_mode_header
    call print_string
    mov byte [draw_mode], DRAW_MODE_FLASH
    mov si, str_draw_mode_flash
    call draw_mode_block
    mov byte [draw_mode], DRAW_MODE_FLASHLESS
    mov si, str_draw_mode_flashless
    call draw_mode_block
    mov ch, DRAW_MODE_FLASHLESS
    test byte [saved_prxdupd], PRXDUPD_FLASH
    jz .restore
    mov ch, DRAW_MODE_FLASH
.restore:
    jmp set_draw_mode

; set_draw_mode - INT 18h AH=4Ah with CH, then wait for two frames and
; blank the graphics display. Trashes all general registers.
set_draw_mode:
    push ds
    push es
    push bp
    mov ah, CRT_BIOS_DRAW_MODE
    int 0x18
    cli
    pop bp
    pop es
    pop ds
    call wait_vsync
    call wait_vsync
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; draw_mode_block - print the label at SI, set the drawing mode
; draw_mode, then the graphics_draw_cell rows and the rows of 256 and 1024 dots
; from VSYNC + D.
draw_mode_block:
    call print_string
    mov ch, [draw_mode]
    call set_draw_mode
    mov si, gdc_lengths
.length:
    push si
    mov ax, [si]
    mov [graphics_draw_dots], ax
    mov bx, 5
    call print_word_field
    mov si, str_gdc_dots
    call print_string
    call graphics_draw_cell
    mov al, GDC_DISPLAY
    call graphics_gdc_command
    call graphics_draw_cell
    mov al, GDC_BLANK
    call graphics_gdc_command
    call print_newline
    pop si
    add si, 2
    cmp si, gdc_lengths_end
    jb .length
    mov word [gdc_run_dots], 256
    call vsync_row
    mov word [gdc_run_dots], 1024

; vsync_row - lines of gdc_run_dots dots from VSYNC + each delay of
; vsync_delays with the graphics display on.
vsync_row:
    mov ax, [gdc_run_dots]
    mov bx, 5
    call print_word_field
    mov si, str_vsync_dots
    call print_string
    call gdc_run_defaults
    mov word [gdc_run_address], GDC_LINE_ADDRESS
    mov byte [gdc_run_dot], 0
    mov byte [gdc_run_mode], 0
    mov byte [gdc_run_full_mask], 0
    mov word [gdc_run_sync], graphics_gdc_sync_vsync_delay
    mov al, GDC_DISPLAY
    call graphics_gdc_command
    mov si, vsync_delays
.delay:
    push si
    mov ax, [pit_hz_div100]
    mul word [si]
    mov bx, DELAY_DIVISOR
    div bx
    mov [delay_counts], ax
    mov cx, [gdc_run_dots]
    call line_cell
    mov cx, MEAN_WIDTH
    call print_mean
    pop si
    add si, 2
    cmp si, vsync_delays_end
    jb .delay
    mov al, GDC_BLANK
    call graphics_gdc_command
    jmp print_newline

; page1_check - without graphics page 1 print " -". With page 1 selected
; through port A6h, write FFFFh by GDC WDAT to the word of FIGURE_ADDRESS
; that holds 0 on page 1 and PAGE0_MARKER on page 0. Sets page1_ok when page
; 1 reads FFFFh and page 0 keeps the marker, and prints both words. Restores
; the word of page 0 and clears the word of page 1. Trashes all general
; registers.
page1_check:
    mov byte [page1_ok], 0
    test byte [hardware], HW_PAGE1
    jnz .check
    mov si, str_not_present
    jmp print_string
.check:
    call use_graphics_gdc
    mov ax, GRAPHICS_VRAM_SEG
    mov es, ax
    mov di, FIGURE_OFFSET
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov word [es:di], 0
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov ax, [es:di]
    mov [page0_saved], ax
    mov word [es:di], PAGE0_MARKER
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    call selected_gdc_idle
    mov ax, FIGURE_ADDRESS
    xor bl, bl
    call selected_gdc_csrw
    mov al, GDC_MASK
    call selected_gdc_command
    mov ax, 0xFFFF
    call selected_gdc_parameter_word
    mov al, GDC_DIR_RIGHT
    mov cx, 1
    call set_transfer
    call selected_gdc_figs
    mov al, GDC_WDAT
    call selected_gdc_command
    mov ax, 0xFFFF
    call selected_gdc_parameter_word
    call selected_gdc_idle
    call wait_vsync
    call wait_vsync
    call selected_gdc_idle
    mov ax, [es:di]
    mov [page1_word], ax
    mov word [es:di], 0
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov ax, [es:di]
    mov [page0_word], ax
    mov ax, [page0_saved]
    mov [es:di], ax
    push cs
    pop es
    call graphics_gdc_bios_mode
    mov si, str_page1_word
    call print_string
    mov ax, [page1_word]
    call print_hex_word
    mov si, str_page0_word
    call print_string
    mov ax, [page0_word]
    call print_hex_word
    mov si, str_failed
    cmp word [page1_word], 0xFFFF
    jne .print
    cmp word [page0_word], PAGE0_MARKER
    jne .print
    mov byte [page1_ok], 1
    mov si, str_ok
.print:
    jmp print_string

; page_window - the window of the GDC inside a line: a figure of 1 and of
; 4 dots from the rising edge of HBLANK + d CPU clocks in the displayed
; lines, with the graphics display on and the SYNC F bit of the BIOS. Two
; blocks of WINDOW_ROWS rows side by side. Trashes all general registers.
page_window:
    mov si, str_window_title
    call print_string
    call set_display_counts
    mov al, GDC_DISPLAY
    call graphics_gdc_command
    xor bx, bx
.row:
    push bx
    mov ax, bx
    call window_block
    mov al, ' '
    call print_char
    mov al, ' '
    call print_char
    pop bx
    push bx
    lea ax, [bx + WINDOW_ROWS]
    call window_block
    call print_newline
    pop bx
    inc bx
    cmp bx, WINDOW_ROWS
    jb .row
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; set_display_counts - set display_counts to DISPLAY_DELAY in PIT
; counts. Trashes AX, BX, DX.
set_display_counts:
    mov ax, [pit_hz_div100]
    mov bx, DISPLAY_DELAY
    mul bx
    mov bx, DELAY_DIVISOR
    div bx
    mov [display_counts], ax
    ret

; window_block - for a delay d of AX instructions of the delay chain print d
; in clocks and the mean, smallest and largest clocks of a 1-dot figure and
; the mean of a 4-dot figure.
window_block:
    push ax
    call set_chain
    pop ax
    call chain_clocks
    mov bx, 4
    call print_word_field
    call gdc_run_defaults
    mov word [gdc_run_address], GDC_LINE_ADDRESS
    mov byte [gdc_run_dot], 0
    mov byte [gdc_run_mode], 0
    mov byte [gdc_run_full_mask], 0
    mov word [gdc_run_sync], graphics_gdc_sync_hblank
    mov cx, 1
    call line_cell
    mov cx, WINDOW_WIDTH
    call print_mean
    mov cx, WINDOW_WIDTH
    call print_minimum
    mov cx, WINDOW_WIDTH
    call print_maximum
    mov cx, 4
    call line_cell
    mov cx, WINDOW_WIDTH
    jmp print_mean

; line_setup - the setup values of a line at GDC_LINE_ADDRESS, dot 0, the
; WDAT mode and the mask of the BIOS. Trashes AX.
line_setup:
    call gdc_run_defaults
    mov word [gdc_run_address], GDC_LINE_ADDRESS
    mov byte [gdc_run_dot], 0
    mov byte [gdc_run_mode], 0
    mov byte [gdc_run_full_mask], 0
    ret

; page_gdc_timing - with the graphics display blanked unless a column says
; otherwise: the start of a line (FIGD to the drawing flag, FIGD to idle, the
; runs that showed the flag, CSRW, FIGS and FIGD sent without the idle wait),
; two lines back to back against one line of twice the length, the FIFO
; drain of CSRW and MASK commands, and RDAT. Trashes all general registers.
page_gdc_timing:
    mov si, str_gdc_timing_title
    call print_string
    mov si, start_lengths
.start_row:
    push si
    mov ax, [si]
    mov [gdc_run_dots], ax
    mov bx, 5
    call print_word_field
    mov si, str_gdc_dots
    call print_string
    call line_setup
    mov byte [gdc_run_flag_time], 1
    mov cx, [gdc_run_dots]
    call line_cell
    mov cx, MEAN_WIDTH
    call print_flag_mean
    mov cx, MEAN_WIDTH
    call print_mean
    mov ax, [gdc_run_seen]
    mov bx, 6
    call print_word_field
    call line_setup
    mov al, GDC_DIR_RIGHT
    mov cx, [gdc_run_dots]
    xor bx, bx
    call set_line
    mov word [gdc_run_start], selected_gdc_start_figure
    call selected_gdc_cell
    mov cx, MEAN_WIDTH
    call print_mean
    call print_newline
    pop si
    add si, 2
    cmp si, start_lengths_end
    jb .start_row

    mov si, str_queue_header
    call print_string
    mov si, queue_lengths
.queue_row:
    push si
    mov ax, [si]
    mov [gdc_run_dots], ax
    mov si, str_two_lines
    call print_string
    mov ax, [gdc_run_dots]
    mov bx, 4
    call print_word_field
    mov byte [display_on], 0
    call queue_pair
    mov ax, [gdc_run_gaps]
    mov bx, 6
    call print_word_field
    mov byte [display_on], 1
    call queue_pair
    call print_newline
    pop si
    add si, 2
    cmp si, queue_lengths_end
    jb .queue_row

    mov si, str_fifo_header
    call print_string
    mov word [gdc_run_repeat], 1
.fifo_row:
    mov ax, [gdc_run_repeat]
    shl ax, 1
    shl ax, 1
    mov bx, 3
    call print_word_field
    cmp word [gdc_run_repeat], CSRW_REPEATS
    ja .no_csrw
    mov word [gdc_run_start], graphics_gdc_start_csrw_repeat
    call fifo_pair
    jmp .mask
.no_csrw:
    mov cx, MEAN_WIDTH + 1
    call print_dash_field
    mov cx, MEAN_WIDTH + 1
    call print_dash_field
.mask:
    mov ax, [gdc_run_repeat]
    mov bx, ax
    shl ax, 1
    add ax, bx
    mov bx, 7
    call print_word_field
    mov word [gdc_run_start], graphics_gdc_start_mask_repeat
    call fifo_pair
    call print_newline
    inc word [gdc_run_repeat]
    cmp word [gdc_run_repeat], MASK_REPEATS
    jbe .fifo_row

    mov si, str_rdat_header
    call print_string
    mov si, rdat_lengths
.rdat_row:
    push si
    mov ax, [si]
    mov [gdc_run_words], ax
    mov bx, 5
    call print_word_field
    mov si, str_words
    call print_string
    call line_setup
    mov byte [gdc_run_flag_mode], 0
    mov al, GDC_DIR_RIGHT
    mov cx, [gdc_run_words]
    call set_transfer
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov word [gdc_run_start], selected_gdc_start_rdat
    call blank_display_pair
    mov ax, [gdc_run_gaps]
    mov bx, 8
    call print_word_field
    call print_newline
    pop si
    add si, 2
    cmp si, rdat_lengths_end
    jb .rdat_row
    mov word [gdc_run_address], GDC_LINE_ADDRESS
    ret

; queue_pair - with the display of display_on: two lines of gdc_run_dots
; dots back to back and one line of twice the length. Prints both means.
queue_pair:
    call set_display
    call line_setup
    mov byte [gdc_run_count_gaps], 1
    mov al, GDC_DIR_RIGHT
    mov cx, [gdc_run_dots]
    xor bx, bx
    call set_line
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov word [gdc_run_start], selected_gdc_start_two_figures
    call selected_gdc_cell
    mov cx, MEAN_WIDTH
    call print_mean
    mov ax, [gdc_run_gaps]
    mov [pair_gaps], ax
    call line_setup
    mov cx, [gdc_run_dots]
    shl cx, 1
    call line_cell
    mov cx, MEAN_WIDTH
    call print_mean
    mov ax, [pair_gaps]
    mov [gdc_run_gaps], ax
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; fifo_pair - the FIFO drain of gdc_run_start with the display blanked and on.
fifo_pair:
    call line_setup
    mov byte [gdc_run_flag_mode], 0
    mov word [gdc_run_address], GDC_LINE_ADDRESS

; blank_display_pair - selected_gdc_cell and print_mean with the graphics
; display blanked, then on. Ends with the display blanked.
blank_display_pair:
    call selected_gdc_cell
    mov cx, MEAN_WIDTH
    call print_mean
    mov al, GDC_DISPLAY
    call graphics_gdc_command
    call selected_gdc_cell
    mov cx, MEAN_WIDTH
    call print_mean
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; set_display - turn the graphics display on when display_on is set,
; else blank it.
set_display:
    mov al, GDC_BLANK
    cmp byte [display_on], 0
    je .send
    mov al, GDC_DISPLAY
.send:
    jmp graphics_gdc_command

; page_character - on graphics page 1 with the display blanked: GCHRD of
; 8x8, 16x8 and 8x16 dots with the patterns 00h, FFh and 55h/AAh at the zoom
; factors 0, 1 and 3 in the directions 0 and 2, then rectangles and arcs
; with the display blanked and on. Every cell prints a dash when the page 1
; check failed. Trashes all general registers.
page_character:
    mov si, str_character_title
    call print_string
    mov si, gdc_characters
.character:
    push si
    mov si, [si + CHARACTER_LABEL]
    mov cx, CHARACTER_LABEL_WIDTH
    call print_padded
    pop si
    push si
    mov di, character_columns
.column:
    push si
    push di
    cmp byte [page1_ok], 0
    jne .measure
    mov cx, MEAN_WIDTH + 1
    call print_dash_field
    jmp .next
.measure:
    call line_setup
    mov word [gdc_run_address], FIGURE_ADDRESS
    mov [character_entry], si
    mov [character_column], di
    mov word [gdc_run_setup], selected_gdc_setup_character
    mov byte [gdc_run_command], GDC_GCHRD
    mov word [gdc_run_start], selected_gdc_start_command
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    call selected_gdc_cell
    call selected_gdc_idle
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov cx, MEAN_WIDTH
    call print_mean
.next:
    pop di
    pop si
    add di, 2
    cmp di, character_columns_end
    jb .column
    call print_newline
    pop si
    add si, CHARACTER_SIZE
    cmp si, gdc_characters_end
    jb .character

    mov si, str_shape_header
    call print_string
    mov si, gdc_shapes
.shape:
    push si
    mov si, [si + SHAPE_LABEL]
    mov cx, SHAPE_LABEL_WIDTH
    call print_padded
    pop si
    push si
    cmp byte [page1_ok], 0
    jne .shape_measure
    mov cx, MEAN_WIDTH + 1
    call print_dash_field
    mov cx, MEAN_WIDTH + 1
    call print_dash_field
    jmp .shape_next
.shape_measure:
    call line_setup
    mov word [gdc_run_address], FIGURE_ADDRESS
    mov al, [si + SHAPE_DIRECTION]
    mov bx, [si + SHAPE_FIRST]
    mov cx, [si + SHAPE_SECOND]
    mov dx, [si + SHAPE_THIRD]
    call [si + SHAPE_SETTER]
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov byte [gdc_run_command], GDC_FIGD
    mov word [gdc_run_start], selected_gdc_start_command
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    call blank_display_pair
    call selected_gdc_idle
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
.shape_next:
    call print_newline
    pop si
    add si, SHAPE_SIZE
    cmp si, gdc_shapes_end
    jb .shape
    ret

; selected_gdc_setup_character - on the selected GDC: TEXTW of the 8 pattern
; bytes of the character entry character_entry, ZOOM and FIGS of the size and
; the zoom and direction of the column character_column, CSRW to
; gdc_run_address.
selected_gdc_setup_character:
    mov si, [character_entry]
    mov di, [character_column]
    mov al, GDC_TEXTW
    call selected_gdc_command
    mov bx, [si + CHARACTER_PATTERN]
    mov cx, PATTERN_BYTES
.pattern:
    mov al, [bx]
    call selected_gdc_parameter
    inc bx
    loop .pattern
    mov al, GDC_ZOOM
    call selected_gdc_command
    mov al, [di]
    call selected_gdc_parameter
    mov ax, [gdc_run_address]
    xor bl, bl
    call selected_gdc_csrw
    mov al, [di + 1]
    mov bx, [si + CHARACTER_WIDTH]
    mov cx, [si + CHARACTER_LINES]
    call set_character
    jmp selected_gdc_figs

; page_wdat - WDAT of 1, 16, 64 and 256 words, low bytes and high bytes in
; the four modes with the display blanked and on, then a line on page 1
; through the GRCG and one through the EGC, see charger_line. Trashes all
; general registers.
page_wdat:
    mov si, str_wdat_title
    call print_string
    mov si, wdat_rows
.row:
    push si
    mov si, [si]
    mov cx, WDAT_LABEL_WIDTH
    call print_padded
    pop si
    push si
    mov byte [display_on], 0
.half:
    call set_display
    xor bl, bl
.mode:
    pop si
    push si
    push bx
    call line_setup
    mov byte [gdc_run_full_mask], 1
    mov al, GDC_DIR_RIGHT
    mov cx, [si + 4]
    call set_transfer
    pop bx
    push bx
    mov al, [si + 2]
    or al, bl
    mov [gdc_run_command], al
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov word [gdc_run_start], selected_gdc_start_wdat
    call selected_gdc_cell
    mov cx, WDAT_WIDTH
    call print_mean
    pop bx
    inc bl
    cmp bl, GDC_MODES
    jb .mode
    cmp byte [display_on], 0
    jne .row_done
    mov byte [display_on], 1
    jmp .half
.row_done:
    mov al, GDC_BLANK
    call graphics_gdc_command
    call print_newline
    pop si
    add si, WDAT_ROW_SIZE
    cmp si, wdat_rows_end
    jb .row

    mov si, str_grcg_gdc
    mov byte [charger_needs], HW_GRCG
    call charger_line
    mov si, str_egc_gdc
    mov byte [charger_needs], HW_EGC

; charger_line - print the title at SI, then the CPU clocks of a GDC line of
; GRCG_DOTS dots on page 1 with the display blanked and on, and the words it
; left on the planes of page 1. The line runs through the GRCG in TDW mode on
; all planes, or through the EGC in ROP mode with the foreground color
; EGC_LINE_COLOR when charger_needs is HW_EGC. Without page 1 or the device the
; line shows a dash. Trashes all general registers.
charger_line:
    call print_string
    cmp byte [page1_ok], 0
    je .missing
    mov al, [charger_needs]
    test [hardware], al
    jnz .present
.missing:
    mov si, str_not_present
    call print_string
    jmp print_newline
.present:
    call graphics_gdc_pattern_replace
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    cmp byte [charger_needs], HW_EGC
    je .egc_on
    mov al, GRCG_TDW
    mov si, grcg_tiles
    call grcg_on
    jmp .draw
.egc_on:
    mov si, egc_rop_4
    call egc_on
.draw:
    call line_setup
    mov word [gdc_run_address], FIGURE_ADDRESS
    mov al, GDC_DIR_RIGHT
    mov cx, GRCG_DOTS
    xor bx, bx
    call set_line
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov byte [gdc_run_command], GDC_FIGD
    mov word [gdc_run_start], selected_gdc_start_command
    call blank_display_pair
    call selected_gdc_idle
    cmp byte [charger_needs], HW_EGC
    je .egc_off
    xor al, al
    out GRCG_MODE_PORT, al
    jmp .words
.egc_off:
    call egc_off
.words:
    call print_newline
    xor bx, bx
.plane:
    push bx
    mov si, [plane_labels + bx]
    call print_string
    pop bx
    push bx
    cmp bx, E_PLANE_INDEX
    jne .read
    test byte [hardware], HW_E_PLANE
    jnz .analog
    mov al, '-'
    call print_char
    jmp .plane_next
.analog:
    mov al, MODE2_ANALOG
    out MODE_FLIP_FLOP_2_PORT, al
.read:
    mov es, [graphics_plane_segments + bx]
    mov ax, [es:FIGURE_OFFSET]
    push cs
    pop es
    call print_hex_word
    pop bx
    push bx
    cmp bx, E_PLANE_INDEX
    jne .plane_next
    mov al, MODE2_DIGITAL
    out MODE_FLIP_FLOP_2_PORT, al
.plane_next:
    pop bx
    add bx, 2
    cmp bx, graphics_plane_segments_end - graphics_plane_segments
    jb .plane
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    jmp print_newline

; page_lines - on graphics page 1 with the display blanked: lines of 64
; dots in the directions 0 to 7 from dot 0 and dot 8 in the four modes and a
; diagonal line, then lines of the text GDC into text RAM A1000h with the
; text display on and blanked. Ends with the restore of both GDCs and the
; clear of page 1. Trashes all general registers.
page_lines:
    mov si, str_lines_title
    call print_string
    call graphics_gdc_pattern_replace
    xor bx, bx
.direction:
    push bx
    mov al, bl
    add al, '0'
    call print_char
    mov cx, DIRECTION_LABEL_WIDTH - 1
    mov si, str_empty
    call print_padded
    mov si, line_columns
.column:
    push si
    cmp byte [page1_ok], 0
    jne .measure
    mov cx, MEAN_WIDTH + 1
    call print_dash_field
    jmp .next
.measure:
    call line_setup
    mov word [gdc_run_address], CENTER_ADDRESS
    mov al, [si + LINE_COLUMN_DOT]
    mov [gdc_run_dot], al
    mov al, [si + LINE_COLUMN_MODE]
    mov [gdc_run_mode], al
    pop si
    pop bx
    push bx
    push si
    mov al, bl
    mov cx, DIRECTION_DOTS
    mov bl, [si + LINE_COLUMN_MINOR]
    xor bh, bh
    call set_line
    mov word [gdc_run_setup], selected_gdc_setup_figure
    mov byte [gdc_run_command], GDC_FIGD
    mov word [gdc_run_start], selected_gdc_start_command
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    call selected_gdc_cell
    call selected_gdc_idle
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
    mov cx, MEAN_WIDTH
    call print_mean
.next:
    pop si
    add si, LINE_COLUMN_SIZE
    cmp si, line_columns_end
    jb .column
    call print_newline
    pop bx
    inc bx
    cmp bx, GDC_DIRECTIONS
    jb .direction
    call text_gdc_rows
    call graphics_gdc_restore_all
    jmp clear_page1

; text_gdc_rows - lines of 1, 16, 64 and 256 dots of the text GDC from
; word 800h (A1000h) with the text display on and briefly blanked. Saves the
; cursor with CURD and the code and attribute words under the lines first,
; and restores them, the figure parameters and the cursor afterwards.
; Trashes all general registers.
text_gdc_rows:
    mov si, str_text_gdc_header
    call print_string
    call use_text_gdc
    mov di, text_cursor
    call selected_gdc_cursor_read
    mov ax, TEXT_VRAM_SEG
    mov ds, ax
    push cs
    pop es
    mov si, TEXT_LINE_OFFSET
    mov di, text_saved
    mov cx, TEXT_SAVED_WORDS
    cld
    rep movsw
    mov si, TEXT_LINE_OFFSET + TEXT_ATTR_OFFSET
    mov cx, TEXT_SAVED_WORDS
    rep movsw
    push cs
    pop ds
    mov si, gdc_lengths
.length:
    push si
    mov ax, [si]
    mov [gdc_run_dots], ax
    cmp ax, TEXT_MAX_DOTS
    ja .skip
    mov bx, 5
    call print_word_field
    mov si, str_gdc_dots
    call print_string
    call text_cell
    mov al, GDC_BLANK
    call selected_gdc_command
    call text_cell
    mov al, GDC_DISPLAY
    call selected_gdc_command
    call print_newline
.skip:
    pop si
    add si, 2
    cmp si, gdc_lengths_end
    jb .length
    call use_text_gdc
    call selected_gdc_idle
    call selected_gdc_figs_reset
    mov si, text_cursor
    call selected_gdc_cursor_write
    mov ax, TEXT_VRAM_SEG
    mov es, ax
    mov si, text_saved
    mov di, TEXT_LINE_OFFSET
    mov cx, TEXT_SAVED_WORDS
    cld
    rep movsw
    mov di, TEXT_LINE_OFFSET + TEXT_ATTR_OFFSET
    mov cx, TEXT_SAVED_WORDS
    rep movsw
    push cs
    pop es
    jmp use_graphics_gdc

; text_cell - time a line of gdc_run_dots dots on the text GDC and print the
; mean.
text_cell:
    call line_setup
    call use_text_gdc
    mov word [gdc_run_address], TEXT_LINE_ADDRESS
    mov cx, [gdc_run_dots]
    call line_cell
    mov cx, MEAN_WIDTH
    jmp print_mean

; graphics_gdc_restore_all - select the graphics GDC and restore the figure
; parameters after a reset, RA 8-15 from PRXGCPTN, ZOOM 00h, the WDAT mode of
; PRXDUPD bits 1-0 and the cursor that page_draw_mode read. Trashes all
; general registers.
graphics_gdc_restore_all:
    call use_graphics_gdc
    call selected_gdc_idle
    call selected_gdc_figs_reset
    call selected_gdc_pattern
    mov al, GDC_ZOOM
    call selected_gdc_command
    xor al, al
    call selected_gdc_parameter
    call graphics_gdc_bios_mode
    mov si, graphics_cursor
    jmp selected_gdc_cursor_write

; graphics_gdc_pattern_replace - select the graphics GDC, wait for idle,
; restore RA 8-15 from PRXGCPTN and set the replace mode with a WDAT command
; without parameters through port A2h. Trashes AX, CX, SI.
graphics_gdc_pattern_replace:
    call use_graphics_gdc
    call selected_gdc_idle
    call selected_gdc_pattern
    mov al, GDC_WDAT
    out GRAPHICS_GDC_DATA_PORT, al
    ret

; selected_gdc_pattern - TEXTW of the 8 bytes of PRXGCPTN to RA 8-15 of the
; selected GDC. Trashes AX, CX, SI.
selected_gdc_pattern:
    mov al, GDC_TEXTW
    call selected_gdc_command
    mov si, PRXGCPTN_ADDR
    mov cx, PATTERN_BYTES
.byte:
    push ds
    xor ax, ax
    mov ds, ax
    mov al, [si]
    pop ds
    call selected_gdc_parameter
    inc si
    loop .byte
    ret

; graphics_gdc_bios_mode - a WDAT command without parameters through port A2h
; of the graphics GDC, which sets the drawing mode of PRXDUPD bits 1-0.
; Trashes AX.
graphics_gdc_bios_mode:
    push ds
    xor ax, ax
    mov ds, ax
    mov al, [PRXDUPD_ADDR]
    pop ds
    and al, PRXDUPD_DOT_MODE
    or al, GDC_WDAT
    out GRAPHICS_GDC_DATA_PORT, al
    ret

; clear_page1 - with graphics page 1, zero its planes, the E plane in
; 16-color mode with the E plane, and select page 0. Trashes AX, CX, DX, SI,
; DI.
clear_page1:
    test byte [hardware], HW_PAGE1
    jz .done
    mov al, 1
    out GRAPHICS_DRAW_PAGE_PORT, al
    call clear_planes
    xor al, al
    out GRAPHICS_DRAW_PAGE_PORT, al
.done:
    ret

; clear_planes - zero the B, R and G planes of the selected graphics page,
; and the E plane in 16-color mode with the E plane. Trashes AX, CX, DX, SI,
; DI.
clear_planes:
    mov si, graphics_plane_segments
    mov dx, graphics_plane_segments_end - 2
    test byte [hardware], HW_E_PLANE
    jz .plane
    mov al, MODE2_ANALOG
    out MODE_FLIP_FLOP_2_PORT, al
    add dx, 2
.plane:
    mov es, [si]
    xor di, di
    xor ax, ax
    mov cx, GRAPHICS_PLANE_WORDS
    cld
    rep stosw
    add si, 2
    cmp si, dx
    jb .plane
    push cs
    pop es
    test byte [hardware], HW_E_PLANE
    jz .done
    mov al, MODE2_DIGITAL
    out MODE_FLIP_FLOP_2_PORT, al
.done:
    ret

; page_frame - the frame of the graphics GDC: PIT counts and HBLANK rises
; per frame, PIT counts per 1024 lines, the HBLANK duty and phases, the
; VSYNC status width of both GDCs, the INT 0Ah entry after the VSYNC rise,
; the RTC against the PIT and display memory at two raster phases with the
; graphics display on. Trashes all general registers.
page_frame:
    mov si, str_frame_title
    call print_string
    mov si, str_frame_counts
    call print_string
    call frame_value
    mov [frame_counts100], ax
    mov [frame_counts100 + 2], dx
    mov cx, 10
    call print_value
    mov si, str_frame_lines
    call print_string
    mov ax, [frame_lines100]
    xor dx, dx
    mov cx, 7
    call print_value
    call print_newline
    call line_value
    mov si, str_line_counts
    cmp byte [use_status_samples], 0
    je .line_label
    mov si, str_line_samples
.line_label:
    call print_string
    mov ax, [line_counts]
    mov bx, 1
    call print_word_field
    mov si, str_line_clocks
    call print_string
    mov ax, [line_clocks100]
    mov dx, [line_clocks100 + 2]
    mov cx, 7
    call print_value
    call print_newline
    mov si, str_hblank_duty
    call print_string
    call hblank_value
    mov cx, 6
    call print_value
    mov si, str_hblank_high
    call print_string
    mov ax, [hblank_high100]
    mov dx, [hblank_high100 + 2]
    mov cx, 7
    call print_value
    call print_newline
    mov si, str_vsync_graphics
    call print_string
    mov dx, GDC_STATUS_PORT
    call vsync_width_value
    mov cx, 8
    call print_value
    mov si, str_vsync_text
    call print_string
    mov dx, TEXT_GDC_STATUS_PORT
    call vsync_width_value
    mov cx, 8
    call print_value
    call print_newline
    call measure_int0a
    call measure_rtc
    mov al, GDC_DISPLAY
    call graphics_gdc_command
    mov si, str_raster_title
    mov ax, raster_columns
    mov cx, raster_columns_end
    mov bx, COLUMN_SIZE
    mov di, RASTER_LABEL_WIDTH
    call matrix_header
    mov bx, raster_tests
    mov dx, raster_tests_end
    call run_matrix
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; frame_value - over MEASURE_FRAMES frames, the PIT counts from a rising edge
; of VSYNC to the next and the rising edges of HBLANK between them on the
; graphics GDC. Returns the counts per frame x 100 in DX:AX and keeps the
; HBLANK rises per frame x 100 in frame_lines100. Trashes all general
; registers.
frame_value:
    xor ax, ax
    mov [count_accumulator], ax
    mov [count_accumulator + 2], ax
    mov [frame_lines100], ax
    mov word [frame_rep], MEASURE_FRAMES
.frame:
    call wait_vsync
    call pit_read
    mov [pit_t0], ax
    mov dx, GDC_STATUS_PORT
    xor bx, bx
    mov ah, GDC_STATUS_HBLANK
.rise:
    call next_hblank_rise
    jc .end
    test ah, GDC_STATUS_VSYNC
    jz .during_vsync
    test al, GDC_STATUS_VSYNC
    jnz .end
    inc bx
    jmp .rise
.during_vsync:
    inc bx
    test al, GDC_STATUS_VSYNC
    jnz .rise
    mov ah, GDC_STATUS_HBLANK | GDC_STATUS_VSYNC
    jmp .rise
.end:
    call pit_read
    mov dx, [pit_t0]
    sub dx, ax
    add [count_accumulator], dx
    adc word [count_accumulator + 2], 0
    add [frame_lines100], bx
    dec word [frame_rep]
    jnz .frame
    mov ax, [frame_lines100]
    mov bx, 100 / MEASURE_FRAMES
    mul bx
    mov [frame_lines100], ax
    mov ax, [count_accumulator]
    mov [div_num], ax
    mov ax, [count_accumulator + 2]
    mov [div_num + 2], ax
    mov bx, 100 / MEASURE_FRAMES
    call mul32_16
    mov ax, [div_num]
    mov [frame_counts100], ax
    mov ax, [div_num + 2]
    mov [frame_counts100 + 2], ax
    call status_frame
    jc .done
    mov ax, [sample_rises]
    mov bx, 100
    mul bx
    mov [frame_lines100], ax
.done:
    mov ax, [frame_counts100]
    mov dx, [frame_counts100 + 2]
    ret

; status_frame - with use_status_samples set, sample the status of the
; graphics GDC with REP INSB into STATUS_SAMPLE_SEG from a polled rising edge
; of VSYNC on. Sets sample_frame to the samples up to the next rising edge of
; VSYNC, sample_rises to the rising edges of HBLANK and sample_high to the
; samples with HBLANK set in that frame. The samples have a fixed spacing and
; catch every HBLANK pulse wider than the spacing. Carry set without
; use_status_samples or without a second VSYNC rise. Trashes all general
; registers.
status_frame:
    cmp byte [use_status_samples], 0
    je .failed
    push es
    mov ax, STATUS_SAMPLE_SEG
    mov es, ax
    call wait_vsync
    mov dx, GDC_STATUS_PORT
    xor di, di
    mov cx, STATUS_SAMPLES
    cld
    db 0xF3, 0x6C                       ; REP INSB, V30 only
    xor si, si
    xor bx, bx
    xor dx, dx
    mov ah, GDC_STATUS_HBLANK
    mov cx, STATUS_SAMPLES
.during_vsync:
    mov al, [es:si]
    test al, GDC_STATUS_VSYNC
    jz .frame
    call .count
    loop .during_vsync
    jmp .missing
.frame:
    mov al, [es:si]
    test al, GDC_STATUS_VSYNC
    jnz .found
    call .count
    loop .frame
.missing:
    pop es
.failed:
    mov word [sample_rises], 0
    stc
    ret
.found:
    mov [sample_frame], si
    mov [sample_rises], bx
    mov [sample_high], dx
    pop es
    clc
    ret
; .count - add the sample AL at SI to the counts and advance SI. AH holds
; the HBLANK bit of the sample before.
.count:
    and al, GDC_STATUS_HBLANK
    jz .low
    inc dx
    cmp ah, al
    je .next
    inc bx
.low:
.next:
    mov ah, al
    inc si
    ret

; next_hblank_rise - on the status port DX, wait for HBLANK clear and
; then for a set bit of AH. With VSYNC in AH a rise of VSYNC also ends the
; wait for HBLANK clear. Each wait polls at most POLL_UNROLL x 65536
; times. Returns the status in AL, carry set after a timeout. Trashes CX.
next_hblank_rise:
    xor cx, cx
.low:
%rep POLL_UNROLL
    in al, dx
    xor al, GDC_STATUS_HBLANK
    test al, ah
    jnz .low_done
%endrep
    loop .low
    stc
    ret
.low_done:
    xor cx, cx
.high:
%rep POLL_UNROLL
    in al, dx
    test al, ah
    jnz .done
%endrep
    loop .high
    stc
    ret
.done:
    clc
    ret

; line_value - the CPU clocks per line x 100 in DX:AX and in line_clocks100.
; With use_status_samples set the MEASURE_FRAMES frames of frame_value in
; count_accumulator divided by MEASURE_FRAMES x the HBLANK rises of
; status_frame, with the samples per frame in line_counts. Without it the PIT
; counts of POLLED_LINES polled rising edges of HBLANK, kept in line_counts.
; The value is NO_VALUE without edges. Trashes all general registers.
line_value:
    cmp byte [use_status_samples], 0
    je .polled
    cmp word [sample_rises], 0
    je .failed
    mov ax, [sample_frame]
    mov [line_counts], ax
    mov ax, [sample_rises]
    mov bx, MEASURE_FRAMES
    mul bx
    mov bx, ax
    mov ax, [count_accumulator]
    mov dx, [count_accumulator + 2]
    call counts_value
    jmp .store
.polled:
    mov dx, GDC_STATUS_PORT
    mov ah, GDC_STATUS_HBLANK
    call next_hblank_rise
    jc .failed
    call pit_read
    mov [pit_t0], ax
    mov dx, GDC_STATUS_PORT
    mov ah, GDC_STATUS_HBLANK
    mov bx, POLLED_LINES
.rise:
    call next_hblank_rise
    jc .failed
    dec bx
    jnz .rise
    call pit_read
    mov dx, [pit_t0]
    sub dx, ax
    mov [line_counts], dx
    mov ax, dx
    xor dx, dx
    mov bx, POLLED_LINES
    call counts_value
    jmp .store
.failed:
    mov word [line_counts], 0
    mov ax, NO_VALUE & 0xFFFF
    mov dx, NO_VALUE >> 16
.store:
    mov [line_clocks100], ax
    mov [line_clocks100 + 2], dx
    ret

; hblank_value - the share of the samples of status_frame with HBLANK set
; with use_status_samples set and HBLANK rises, else of DUTY_POLLS status
; reads, returned as percent x 100 in DX:AX. Keeps the share of the clocks
; per line of line_clocks100 in hblank_high100. Trashes all general
; registers.
hblank_value:
    cmp byte [use_status_samples], 0
    je .polled
    cmp word [sample_rises], 0
    je .polled
    mov ax, [sample_high]
    mov bx, 10000
    mul bx
    mov bx, [sample_frame]
    div bx
    jmp .share
.polled:
    mov dx, GDC_STATUS_PORT
    mov cx, DUTY_POLLS
    xor bx, bx
.duty:
    in al, dx
    shl al, 1
    shl al, 1
    adc bx, 0
    loop .duty
    mov ax, bx
    mov bx, 10000
    mul bx
    mov bx, DUTY_POLLS
    div bx
.share:
    mov [hblank_duty], ax
    mov word [hblank_high100], NO_VALUE & 0xFFFF
    mov word [hblank_high100 + 2], NO_VALUE >> 16
    cmp word [line_clocks100 + 2], NO_VALUE >> 16
    je .done
    mov ax, [line_clocks100]
    mov [div_num], ax
    mov ax, [line_clocks100 + 2]
    mov [div_num + 2], ax
    mov bx, [hblank_duty]
    call mul32_16
    mov word [div_den], 10000
    mov word [div_den + 2], 0
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov [hblank_high100], ax
    mov ax, [div_quot + 2]
    mov [hblank_high100 + 2], ax
.done:
    mov ax, [hblank_duty]
    xor dx, dx
    ret

; vsync_width_value - the mean CPU clocks x 100 of VSYNC_SAMPLES phases
; with VSYNC set on the status port DX, returned in DX:AX. NO_VALUE after
; a timeout. Trashes all general registers.
vsync_width_value:
    mov [vsync_status_port], dx
    xor ax, ax
    mov [count_accumulator], ax
    mov [count_accumulator + 2], ax
    mov word [frame_rep], VSYNC_SAMPLES
.sample:
    mov dx, [vsync_status_port]
    call wait_vsync_port
    call pit_read
    mov [pit_t0], ax
    mov dx, [vsync_status_port]
    xor cx, cx
.fall:
    in al, dx
    test al, GDC_STATUS_VSYNC
    jz .fell
    loop .fall
    mov ax, NO_VALUE & 0xFFFF
    mov dx, NO_VALUE >> 16
    ret
.fell:
    call pit_read
    mov bx, [pit_t0]
    sub bx, ax
    add [count_accumulator], bx
    adc word [count_accumulator + 2], 0
    dec word [frame_rep]
    jnz .sample
    mov ax, [count_accumulator]
    mov dx, [count_accumulator + 2]
    mov bx, VSYNC_SAMPLES
    jmp counts_value

; measure_int0a - time the entry of INT 0Ah after the rising edge of VSYNC. A
; run polls the rising edge, reads the PIT, arms the VSYNC interrupt through
; port 64h and waits with HLT, or in a loop, for the interrupt of the next
; VSYNC. The interrupt routine reads the PIT. The entry is the difference
; minus the frame of int0a_frame. The HLT runs unmask IRQ 0 and IRQ 2, IRQ 0
; ends a HLT without the VSYNC interrupt. A pending IRQ 0 is taken right after
; the polled edge, a run with an IRQ 0 tick during the wait counts as ticked.
; The loop runs unmask IRQ 2 only. Prints the mean CPU clocks of both waits
; and the counted, missed and ticked runs. Restores the vector, the IMR, and
; arms the VSYNC interrupt again when the IMR had IRQ 2 unmasked. Trashes all
; general registers.
measure_int0a:
    call int0a_frame
    mov al, PIC_IRQ0_IRQ2
    call hook_int0a
    mov si, str_int0a_hlt
    call print_string
    mov byte [int0a_busy], 0
    call int0a_cell
    mov al, PIC_ONLY_IRQ2
    out PIC_MASK_PORT, al
    mov si, str_int0a_busy
    call print_string
    mov byte [int0a_busy], 1
    call int0a_cell
    call print_newline
    jmp unhook_int0a

; hook_int0a - save the IMR and the INT 0Ah vector, point the vector to
; vsync_isr and set the IMR to AL. Trashes AX, BX.
hook_int0a:
    cli
    mov ah, al
    in al, PIC_MASK_PORT
    mov [int0a_mask], al
    mov [int0a_new_mask], ah
    push ds
    xor ax, ax
    mov ds, ax
    mov ax, [INT0A_VECTOR]
    mov bx, [INT0A_VECTOR + 2]
    mov word [INT0A_VECTOR], vsync_isr
    mov [INT0A_VECTOR + 2], cs
    pop ds
    mov [int0a_vector], ax
    mov [int0a_vector + 2], bx
    mov al, [int0a_new_mask]
    out PIC_MASK_PORT, al
    ret

; unhook_int0a - restore the IMR and the INT 0Ah vector of hook_int0a
; and arm the VSYNC interrupt when the IMR had IRQ 2 unmasked. Trashes AX, BX.
unhook_int0a:
    cli
    mov al, [int0a_mask]
    out PIC_MASK_PORT, al
    mov ax, [int0a_vector]
    mov bx, [int0a_vector + 2]
    push ds
    push ax
    xor ax, ax
    mov ds, ax
    pop ax
    mov [INT0A_VECTOR], ax
    mov [INT0A_VECTOR + 2], bx
    pop ds
    test byte [int0a_mask], PIC_IRQ2
    jnz .done
    out VSYNC_INTERRUPT_PORT, al
.done:
    ret

; vsync_isr - read the PIT into vsync_isr_time, mark the entry and send a
; non-specific EOI.
vsync_isr:
    push ax
    call pit_read
    mov [cs:vsync_isr_time], ax
    mov byte [cs:vsync_isr_entered], 1
    mov al, PIC_EOI
    out PIC_COMMAND_PORT, al
    pop ax
    iret

; int0a_wait - arm the VSYNC interrupt and wait for its entry with
; interrupts enabled, with HLT or with int0a_busy set in a loop, at most
; INT0A_WAITS IRQ 0 ticks or BUSY_ROUNDS x 65536 loops. Carry set when it did
; not come.
; Trashes AX, CX.
int0a_wait:
    mov byte [vsync_isr_entered], 0
    out VSYNC_INTERRUPT_PORT, al
    mov cx, INT0A_WAITS
    cmp byte [int0a_busy], 0
    jne .busy
    sti
.halt:
    hlt
    cmp byte [vsync_isr_entered], 0
    jne .entered
    loop .halt
    jmp .missed
.busy:
    mov ah, BUSY_ROUNDS
    xor cx, cx
    sti
.loop:
    cmp byte [vsync_isr_entered], 0
    jne .entered
    loop .loop
    dec ah
    jnz .loop
.missed:
    cli
    stc
    ret
.entered:
    cli
    clc
    ret

; int0a_frame - the PIT counts x 100 of a frame in int0a_frame100, the
; mean of MEASURE_FRAMES frames between the wait_vsync and pit_read pairs of
; the entry runs. Trashes all general registers.
int0a_frame:
    pushf
    cli
    xor ax, ax
    mov [div_num], ax
    mov [div_num + 2], ax
    call wait_vsync
    call pit_read
    mov [pit_t0], ax
    mov word [frame_rep], MEASURE_FRAMES
.frame:
    call wait_vsync
    call pit_read
    mov bx, [pit_t0]
    mov [pit_t0], ax
    sub bx, ax
    add [div_num], bx
    adc word [div_num + 2], 0
    dec word [frame_rep]
    jnz .frame
    mov bx, 100 / MEASURE_FRAMES
    call mul32_16
    mov ax, [div_num]
    mov [int0a_frame100], ax
    mov ax, [div_num + 2]
    mov [int0a_frame100 + 2], ax
    popf
    ret

; int0a_cell - INT0A_RUNS counted runs of int0a_wait from the polled
; edge, at most INT0A_TRIES tries. Prints the mean CPU clocks from the edge
; to the entry less one frame.
int0a_cell:
    xor ax, ax
    mov [count_accumulator], ax
    mov [count_accumulator + 2], ax
    mov [int0a_runs], ax
    mov [int0a_missed], ax
    mov [int0a_ticked], ax
    mov word [frame_rep], INT0A_TRIES
    call int0a_wait
.run:
    call wait_vsync
    call pit_read
    mov [pit_t0], ax
    sti
    nop
    nop
    cli
    mov ax, [tick_count]
    mov [int0a_ticks], ax
    call int0a_wait
    jnc .entered
    inc word [int0a_missed]
    jmp .next
.entered:
    mov ax, [tick_count]
    cmp ax, [int0a_ticks]
    je .count
    inc word [int0a_ticked]
    jmp .next
.count:
    mov ax, [pit_t0]
    sub ax, [vsync_isr_time]
    add [count_accumulator], ax
    adc word [count_accumulator + 2], 0
    inc word [int0a_runs]
    cmp word [int0a_runs], INT0A_RUNS
    je .print
.next:
    dec word [frame_rep]
    jnz .run
.print:
    cmp word [int0a_runs], 0
    jne .value
    mov cx, 8
    call print_dash_field
    jmp print_int0a_runs
.value:
    ; mean x 100 of the counts minus the frame x 100, as CPU clocks x 100
    mov ax, [count_accumulator]
    mov [div_num], ax
    mov ax, [count_accumulator + 2]
    mov [div_num + 2], ax
    mov bx, 100
    call mul32_16
    mov ax, [int0a_runs]
    mov [div_den], ax
    mov word [div_den + 2], 0
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    sub ax, [int0a_frame100]
    sbb dx, [int0a_frame100 + 2]
    call print_signed_counts

; print_int0a_runs - print the counted runs, the runs without the entry
; and the runs with an IRQ 0 tick as n/m/t.
print_int0a_runs:
    mov al, ' '
    call print_char
    mov ax, [int0a_runs]
    mov bx, 1
    call print_word_field
    mov al, '/'
    call print_char
    mov ax, [int0a_missed]
    mov bx, 1
    call print_word_field
    mov al, '/'
    call print_char
    mov ax, [int0a_ticked]
    mov bx, 1
    jmp print_word_field

; print_signed_counts - print the signed PIT counts x 100 DX:AX as CPU
; clocks with two decimals in 8 columns.
print_signed_counts:
    mov byte [negative_sign], 0
    or dx, dx
    jns .positive
    mov byte [negative_sign], 1
    not ax
    not dx
    add ax, 1
    adc dx, 0
.positive:
    mov [div_num], ax
    mov [div_num + 2], dx
    mov bx, [cpu_per_pit_x1000]
    call mul32_16
    mov word [div_den], 1000
    mov word [div_den + 2], 0
    call udiv32_32_rounded
    mov al, ' '
    cmp byte [negative_sign], 0
    je .sign
    mov al, '-'
.sign:
    call print_char
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    mov bx, 7
    jmp print_fixed2

; measure_rtc - count PIT counts over RTC_SECONDS seconds of the calendar
; clock. INT 1Ch AH=00h reads the clock again and again, the PIT counts
; between the reads add up. The count runs from the read that first shows a
; new second to the read that shows the second RTC_SECONDS later. Prints the
; counts, the nominal counts of the lineage and the difference in ppm. A
; second that does not change within RTC_LIMIT_HIGH x 65536 PIT counts ends
; the count. Trashes all general registers.
measure_rtc:
    mov si, str_rtc
    call print_string
    xor ax, ax
    mov [count_accumulator], ax
    mov [count_accumulator + 2], ax
    mov [rtc_edges], ax
    call pit_read
    mov [rtc_previous], ax
    call rtc_read
    mov [rtc_second], al
    call rtc_mark
.read:
    call rtc_read
    cmp al, [rtc_second]
    je .same
    mov [rtc_second], al
    call rtc_mark
    inc word [rtc_edges]
    cmp word [rtc_edges], 1
    jne .last
    mov ax, [count_accumulator]
    mov [rtc_start], ax
    mov ax, [count_accumulator + 2]
    mov [rtc_start + 2], ax
.last:
    cmp word [rtc_edges], RTC_SECONDS + 1
    jb .read
    jmp .result
.same:
    mov ax, [count_accumulator + 2]
    sub ax, [rtc_mark_high]
    cmp ax, RTC_LIMIT_HIGH
    jb .read
    mov si, str_rtc_stuck
    call print_string
    jmp print_newline
.result:
    mov ax, [count_accumulator]
    mov dx, [count_accumulator + 2]
    sub ax, [rtc_start]
    sbb dx, [rtc_start + 2]
    mov [rtc_counts], ax
    mov [rtc_counts + 2], dx
    mov bx, 1
    push bx
    push dx
    push ax
    call print_int32_field
    mov si, str_rtc_nominal
    call print_string
    mov ax, [pit_hz_div100]
    mov bx, RTC_SECONDS * 100
    mul bx
    mov [rtc_nominal], ax
    mov [rtc_nominal + 2], dx
    mov bx, 1
    push bx
    push dx
    push ax
    call print_int32_field
    mov si, str_rtc_difference
    call print_string
    ; ppm = (counts - nominal) x 10^4 / (pit_hz_div100 x RTC_SECONDS)
    mov ax, [rtc_counts]
    mov dx, [rtc_counts + 2]
    sub ax, [rtc_nominal]
    sbb dx, [rtc_nominal + 2]
    mov byte [negative_sign], 0
    or dx, dx
    jns .positive
    mov byte [negative_sign], 1
    not ax
    not dx
    add ax, 1
    adc dx, 0
.positive:
    mov [div_num], ax
    mov [div_num + 2], dx
    mov bx, 10000 / RTC_SECONDS
    call mul32_16
    mov ax, [pit_hz_div100]
    mov [div_den], ax
    mov word [div_den + 2], 0
    call udiv32_32_rounded
    mov al, '+'
    cmp byte [negative_sign], 0
    je .sign
    mov al, '-'
.sign:
    call print_char
    mov ax, [div_quot]
    mov bx, 1
    call print_word_field
    mov si, str_ppm
    call print_string
    jmp print_newline

; rtc_read - INT 1Ch AH=00h into rtc_calendar, then add the PIT counts
; since the last read to count_accumulator. Returns the seconds byte in AL.
; Trashes all general registers.
rtc_read:
    push ds
    push es
    push bp
    push cs
    pop es
    mov bx, rtc_calendar
    mov ah, TIMER_BIOS_READ_CLOCK
    int 0x1C
    cli
    pop bp
    pop es
    pop ds
    call pit_read
    mov bx, [rtc_previous]
    mov [rtc_previous], ax
    sub bx, ax
    add [count_accumulator], bx
    adc word [count_accumulator + 2], 0
    mov al, [rtc_calendar + CALENDAR_SECOND]
    ret

; rtc_mark - keep the high word of count_accumulator at the last new second.
rtc_mark:
    mov ax, [count_accumulator + 2]
    mov [rtc_mark_high], ax
    ret

; Grid pages. grid_page - print the title at SI and the header of the grid
; columns AX..CX, then measure the rows BX..DX of grid_stride bytes.
grid_page:
    push bx
    push dx
    mov bx, GRID_COLUMN_SIZE
    mov di, GRID_LABEL_WIDTH
    call matrix_header
    pop dx
    pop bx
    jmp run_grid

; page_gaps - writes and reads of text RAM, VRAM and RAM with 0 to 16
; NOPs and 1 to 5 INC CX after each access.
page_gaps:
    mov word [grid_stride], GAP_ROW_SIZE
    mov si, str_gaps_title
    mov ax, gap_columns
    mov cx, gap_columns_end
    mov bx, gap_tests
    mov dx, gap_tests + GAP_ROWS_FIRST * GAP_ROW_SIZE
    jmp grid_page

; page_shifts - the same accesses with SHL BX,CL of 0 to 21 bits after
; each access, and two SHL alone.
page_shifts:
    mov word [grid_stride], SHIFT_ROW_SIZE
    mov si, str_shifts_title
    mov ax, shift_columns
    mov cx, shift_columns_end
    mov bx, shift_tests
    mov dx, shift_tests + SHIFT_ROWS_FIRST * SHIFT_ROW_SIZE
    jmp grid_page

; page_shifts_gaps - SHL BX,CL of 22 to 31 bits and 6 to 16 INC CX.
page_shifts_gaps:
    mov word [grid_stride], SHIFT_ROW_SIZE
    mov si, str_shifts_more_title
    mov ax, shift_columns
    mov cx, shift_columns_end
    mov bx, shift_tests + SHIFT_ROWS_FIRST * SHIFT_ROW_SIZE
    mov dx, shift_tests_end
    call grid_page
    mov word [grid_stride], GAP_ROW_SIZE
    mov si, str_empty
    mov ax, gap_columns
    mov cx, gap_columns_end
    mov bx, gap_tests + GAP_ROWS_FIRST * GAP_ROW_SIZE
    mov dx, gap_tests_end
    jmp grid_page

; page_reads - string reads and loops in display memory, the CG window,
; open bus and RAM, and TCR reads through the GRCG.
page_reads:
    mov si, str_reads_title
    mov ax, read_columns
    mov cx, read_columns_end
    mov bx, read_tests
    mov dx, read_tests_end
    jmp matrix_page

; page_writes - string writes and moves in display memory, the CG window
; and RAM, and TDW and RMW writes through the GRCG. The CG cells write the
; gaiji glyph, which restore_display restores.
page_writes:
    test byte [hardware], HW_GAIJI
    jz .title
    call select_gaiji
.title:
    mov si, str_writes_title
    mov ax, write_columns
    mov cx, write_columns_end
    mov bx, write_tests
    mov dx, write_tests_end

; matrix_page - print the title at SI and the header of the columns
; AX..CX, then measure the tests BX..DX in them.
matrix_page:
    push bx
    push dx
    mov bx, COLUMN_SIZE
    mov di, MATRIX_LABEL_WIDTH
    call matrix_header
    pop dx
    pop bx
    jmp run_matrix

; page_egc - string reads in three EGC modes, string writes in four and
; copies in one, then word OUTs to EGC registers.
page_egc:
    mov word [grid_stride], EGC_ROW_SIZE
    mov si, str_egc_title
    mov ax, egc_columns
    mov cx, egc_columns_end
    mov bx, egc_tests
    mov dx, egc_tests_end
    call grid_page
    mov si, str_egc_out_title
    call print_string
    mov bx, egc_out_rows
    mov dx, egc_out_rows_end
    jmp run_cross

; page_cross - two accesses to different memories with 0, 4 and 8 NOPs
; after each, a VRAM write through the EGC before a text RAM read, OUT 7Ch,
; OUT 4A0h with the EGC on and OUT A6h before a VRAM write, then small regions:
; the attributes, VRAM of page 1 and the E plane in 8-color mode.
; Trashes all general registers.
page_cross:
    mov si, str_cross_title
    call print_string
    mov word [current_label_width], CROSS_LABEL_WIDTH
    mov bx, cross_rows
    mov dx, cross_rows_end
    call run_cross
    mov si, str_regions_title
    mov ax, region_columns
    mov cx, region_columns_end
    mov bx, region_tests
    mov dx, region_tests_end
    jmp matrix_page

; page_refresh - REFRESH_RUNS single runs of every kind of refresh_kinds at
; random PIT phases with PIT counter 0 reloaded with REFRESH_RELOAD. The phase
; of a run is its start count modulo the refresh period of 40 PIT counts at
; 2.4576 MHz and 32 at 1.9968 MHz, in bins of 2^REFRESH_BIN_SHIFT counts.
; Prints the smallest mean CPU clocks of a bin and the excess of every bin
; over it. Restores the reload 0 (65536). Trashes all general registers.
page_refresh:
    mov si, str_refresh_title
    call print_string
    mov word [refresh_period], REFRESH_PERIOD_10MHZ
    cmp word [pit_hz_div100], PIT_HZ_DIV100_10MHZ
    je .period
    mov word [refresh_period], REFRESH_PERIOD_8MHZ
.period:
    mov ax, [refresh_period]
    mov cl, REFRESH_BIN_SHIFT
    shr ax, cl
    mov [refresh_bins], ax
    mov cx, REFRESH_LABEL_WIDTH + REFRESH_MIN_WIDTH
    mov si, str_refresh_minimum
    call print_padded
    xor bx, bx
.bin_header:
    push bx
    mov ax, bx
    mov cl, REFRESH_BIN_SHIFT
    shl ax, cl
    mov bx, REFRESH_WIDTH
    call print_word_field
    pop bx
    inc bx
    cmp bx, [refresh_bins]
    jb .bin_header
    call print_newline
    mov ax, REFRESH_RELOAD
    call pit_reload
    mov word [histogram_lfsr], HISTOGRAM_LFSR_SEED
    mov si, refresh_kinds
.kind:
    push si
    call measure_refresh_kind
    call print_newline
    pop si
    add si, REFRESH_KIND_SIZE
    cmp si, refresh_kinds_end
    jb .kind
    xor ax, ax
    jmp pit_reload

; pit_reload - PIT counter 0 in mode 2 with the reload AX. Trashes AL.
pit_reload:
    push ax
    mov al, PIT_COUNTER0_MODE2
    out PIT_CONTROL_PORT, al
    jmp short $+2
    pop ax
    out PIT_COUNTER0_PORT, al
    jmp short $+2
    mov al, ah
    out PIT_COUNTER0_PORT, al
    ret

; measure_refresh_kind - measure and print the kind at SI: the test entry and
; the segment of DS and ES.
measure_refresh_kind:
    mov bx, [si + REFRESH_KIND_TEST]
    mov ax, [si + REFRESH_KIND_SEG]
    mov [cell_ds], ax
    mov [cell_es], ax
    xor ax, ax
    mov [cell_si], ax
    mov [cell_di], ax
    mov [cell_bx], ax
    mov word [cell_cx], 1
    mov ax, [bx + TEST_AX]
    mov [cell_ax], ax
    mov ax, [bx + TEST_DX]
    mov [cell_dx], ax
    push bx
    mov si, [bx + MICRO_LABEL]
    mov cx, REFRESH_LABEL_WIDTH
    call print_padded
    pop bx
    mov word [timing_seg], ONBOARD_RAM_SEG
    call micro_generate_entry
    mov cx, [timing_long]
    call micro_prepare
    mov di, bin_sums
    mov cx, REFRESH_MAX_BINS * 3
    xor ax, ax
    push cs
    pop es
    cld
    rep stosw
    mov word [frame_rep], REFRESH_RUNS
.run:
    call random_delay
    call pit_read
    mov [pit_t0], ax
    call test_exec
    call pit_read
    mov dx, [pit_t0]
    sub dx, ax
    jae .elapsed
    add dx, REFRESH_RELOAD
.elapsed:
    push dx
    mov ax, [pit_t0]
    xor dx, dx
    div word [refresh_period]
    mov ax, dx
    mov cl, REFRESH_BIN_SHIFT
    shr ax, cl
    mov bx, ax
    shl bx, 1
    shl bx, 1
    pop dx
    add [bin_sums + bx], dx
    adc word [bin_sums + bx + 2], 0
    shr bx, 1
    inc word [bin_counts + bx]
    dec word [frame_rep]
    jnz .run
    xor bx, bx
    mov word [bin_minimum], 0xFFFF
    mov word [bin_minimum + 2], 0xFFFF
.mean:
    push bx
    mov si, bx
    shl si, 1
    mov ax, NO_VALUE & 0xFFFF
    mov dx, NO_VALUE >> 16
    mov cx, [bin_counts + si]
    jcxz .store
    shl si, 1
    mov ax, [bin_sums + si]
    mov dx, [bin_sums + si + 2]
    mov bx, cx
    call counts_value
    cmp dx, [bin_minimum + 2]
    ja .store
    jb .new_minimum
    cmp ax, [bin_minimum]
    jae .store
.new_minimum:
    mov [bin_minimum], ax
    mov [bin_minimum + 2], dx
.store:
    pop bx
    mov si, bx
    shl si, 1
    shl si, 1
    mov [bin_means + si], ax
    mov [bin_means + si + 2], dx
    inc bx
    cmp bx, [refresh_bins]
    jb .mean
    mov ax, [bin_minimum]
    mov dx, [bin_minimum + 2]
    mov cx, REFRESH_MIN_WIDTH
    call print_value
    xor si, si
.excess:
    push si
    mov ax, [bin_means + si]
    mov dx, [bin_means + si + 2]
    cmp dx, NO_VALUE >> 16
    je .print
    sub ax, [bin_minimum]
    sbb dx, [bin_minimum + 2]
.print:
    mov cx, REFRESH_WIDTH
    call print_value
    pop si
    add si, 4
    mov ax, [refresh_bins]
    shl ax, 1
    shl ax, 1
    cmp si, ax
    jb .excess
    ret

; page_irq - the entry of IRQ 0 after NOP, OUT A6h, OUT 7Ch, a VRAM
; write, a VRAM write through the GRCG in TDW mode, OUT 4A0h with the EGC on
; and HLT, each followed by 0 to 4 NOPs, with PIT counter 0 reloaded with
; IRQ_RELOAD. Then reads of the ports without a read side effect and OUT 64h.
; Restores the INT 08h vector, the IMR and the reload 0 (65536). Trashes all
; general registers.
page_irq:
    mov si, str_irq_title
    call print_string
    cli
    in al, PIC_MASK_PORT
    mov [saved_irq_mask], al
    push ds
    xor ax, ax
    mov ds, ax
    mov ax, [INT08_VECTOR]
    mov bx, [INT08_VECTOR + 2]
    mov word [INT08_VECTOR], irq0_isr
    mov [INT08_VECTOR + 2], cs
    pop ds
    mov [saved_int08_vector], ax
    mov [saved_int08_vector + 2], bx
    mov al, PIC_ONLY_IRQ0
    out PIC_MASK_PORT, al
    mov al, PIC_OCW3_READ_IRR
    out PIC_COMMAND_PORT, al
    mov ax, IRQ_RELOAD
    call pit_reload
    mov word [histogram_lfsr], HISTOGRAM_LFSR_SEED
    mov word [inta_taken], 0
    mov word [irq_missing], 0
    mov word [timed_window_routine], irq_call
    xor bx, bx
.row:
    push bx
    mov si, [irq_labels + bx]
    mov cx, IRQ_LABEL_WIDTH
    call print_padded
    pop bx
    push bx
    shr bx, 1
    mov al, [irq_needs + bx]
    mov ah, [hardware]
    not ah
    and al, ah
    jz .present
    mov cx, IRQ_GAPS
.missing:
    push cx
    mov cx, IRQ_WIDTH
    call print_dash_field
    pop cx
    loop .missing
    jmp .row_end
.present:
    pop bx
    push bx
    mov word [irq_call_ax], 0
    cmp bx, IRQ_TDW_ROW * 2
    jne .egc
    mov al, GRCG_TDW
    mov si, grcg_tiles
    call grcg_on
.egc:
    cmp bx, IRQ_EGC_ROW * 2
    jne .columns
    mov si, egc_cpu_4
    call egc_on
    mov word [irq_call_ax], EGC_ALL_PLANES
.columns:
    pop bx
    push bx
    mov ax, bx
    mov cx, IRQ_GAPS
    mul cx
    mov si, ax
    xor cx, cx
.column:
    push cx
    push si
    mov ax, [irq_pending_windows + si]
    mov [irq_pending_window], ax
    mov ax, [irq_idle_windows + si]
    mov [irq_idle_window], ax
    call irq_cell
    pop si
    pop cx
    add si, 2
    inc cx
    cmp cx, IRQ_GAPS
    jb .column
    pop bx
    push bx
    cmp bx, IRQ_EGC_ROW * 2
    jne .ports
    call egc_off
.ports:
    call display_ports_off
.row_end:
    call print_newline
    pop bx
    add bx, 2
    cmp bx, IRQ_ROWS * 2
    jb .row
    xor ax, ax
    call pit_reload
    mov al, [saved_irq_mask]
    out PIC_MASK_PORT, al
    mov ax, [saved_int08_vector]
    mov bx, [saved_int08_vector + 2]
    push ds
    xor cx, cx
    mov ds, cx
    mov [INT08_VECTOR], ax
    mov [INT08_VECTOR + 2], bx
    pop ds
    mov si, str_inta_taken
    call print_string
    mov ax, [inta_taken]
    mov bx, 1
    call print_word_field
    mov si, str_irq_missing
    call print_string
    mov ax, [irq_missing]
    mov bx, 1
    call print_word_field
    mov si, str_ports_title
    call print_string
    mov bx, port_tests
    mov dx, port_tests_end
    call run_list
    call consume_vsync
    mov si, str_dropped_ports
    jmp print_string

; irq_cell - INTA_SAMPLES runs of irq_pending_window with IRQ 0 pending and of
; irq_idle_window without, at random delays. A run whose IRQ 0 does not
; become pending within 65536 IRR reads counts as missing. Prints the mean
; CPU clocks of the difference.
irq_cell:
    xor ax, ax
    mov [inta_hardware], ax
    mov [inta_none], ax
    mov word [frame_rep], INTA_SAMPLES
.sample:
    xor cx, cx
.pending:
    in al, PIC_COMMAND_PORT
    test al, PIC_IRQ0
    jnz .run
    loop .pending
    inc word [irq_missing]
    jmp .next
.run:
    call random_delay
    mov byte [irq0_isr_entered], 0
    mov ax, [irq_pending_window]
    mov [irq_call_window], ax
    call timed_window_counts
    add [inta_hardware], ax
    mov al, [irq0_isr_entered]
    xor ah, ah
    add [inta_taken], ax
    call random_delay
    mov ax, [irq_idle_window]
    mov [irq_call_window], ax
    call timed_window_counts
    add [inta_none], ax
.next:
    dec word [frame_rep]
    jnz .sample
    mov ax, [inta_hardware]
    sub ax, [inta_none]
    jmp print_sample_clocks

; irq_call - call the window irq_call_window with ES = DISPLAY_VRAM_SEG,
; AX = irq_call_ax and DX = EGC_ACCESS_PORT.
irq_call:
    push es
    mov ax, DISPLAY_VRAM_SEG
    mov es, ax
    mov ax, [irq_call_ax]
    mov dx, EGC_ACCESS_PORT
    call [irq_call_window]
    pop es
    ret

; print_sample_clocks - print the signed PIT count sum AX of INTA_SAMPLES
; runs as CPU clocks per run with two decimals in IRQ_WIDTH columns.
print_sample_clocks:
    mov bx, IRQ_WIDTH
    or ax, ax
    jns .positive
    push ax
    mov al, ' '
    call print_char
    mov al, '-'
    call print_char
    pop ax
    neg ax
    mov bx, IRQ_WIDTH - 2
.positive:
    push bx
    mov [div_num], ax
    mov word [div_num + 2], 0
    mov bx, [cpu_per_pit_x1000]
    call mul32_16
    mov word [div_den], INTA_SAMPLES * 10
    mov word [div_den + 2], 0
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    pop bx
    jmp print_fixed2

; consume_vsync - take the VSYNC interrupt that the OUT 64h cells armed:
; wait for two rising edges of VSYNC, unmask IRQ 2 through hook_int0a and
; enable interrupts until vsync_isr runs, at most BUSY_ROUNDS x 65536 loops.
consume_vsync:
    call wait_vsync
    call wait_vsync
    mov al, PIC_ONLY_IRQ2
    call hook_int0a
    mov byte [vsync_isr_entered], 0
    mov ah, BUSY_ROUNDS
    xor cx, cx
    sti
.wait:
    cmp byte [vsync_isr_entered], 0
    jne .done
    loop .wait
    dec ah
    jnz .wait
.done:
    cli
    jmp unhook_int0a

; page_addressing - reads, writes and ADD of RAM through [SI], [SI+d8]
; and [SI+d16] with 0 to 4 NOPs after each, then INT with an odd stack,
; jumps to even and odd targets, PUSH, POP and CALL with an odd stack, word
; reads of odd ports and REP MOVSW at odd addresses. INT 80h enters an IRET
; while it runs. Trashes all general registers.
page_addressing:
    mov word [grid_stride], ADDRESSING_ROW_SIZE
    mov si, str_addressing_title
    mov ax, addressing_columns
    mov cx, addressing_columns_end
    mov bx, addressing_tests
    mov dx, addressing_tests_end
    call grid_page
    push ds
    xor ax, ax
    mov ds, ax
    mov ax, [EMPTY_INTERRUPT_VECTOR]
    mov bx, [EMPTY_INTERRUPT_VECTOR + 2]
    mov word [EMPTY_INTERRUPT_VECTOR], empty_isr
    mov [EMPTY_INTERRUPT_VECTOR + 2], cs
    pop ds
    mov [empty_vector], ax
    mov [empty_vector + 2], bx
    mov si, str_stack_title
    call print_string
    mov bx, stack_tests
    mov dx, stack_tests_end
    call run_list
    mov ax, [empty_vector]
    mov bx, [empty_vector + 2]
    push ds
    xor cx, cx
    mov ds, cx
    mov [EMPTY_INTERRUPT_VECTOR], ax
    mov [EMPTY_INTERRUPT_VECTOR + 2], bx
    pop ds
    ret

; page_line_modes - measure the GDC lines, the frame, the line, HBLANK,
; VSYNC and display memory at two raster phases in the line mode of the boot
; and after INT 18h AH=42h with CH = C0h (400 lines), 80h (200 lines, lower
; half) and 40h (200 lines, upper half). The BIOS of the PC-9801VM2 keeps no
; copy of the mode, the page restores 400 lines. Keeps the window map of every
; mode for page_map. Trashes all general registers.
page_line_modes:
    mov si, str_line_modes_title
    call print_string
    mov word [cell_action], measure_cell_value
    xor bx, bx
.mode:
    mov [line_mode_column], bx
    or bx, bx
    jz .measure
    mov ch, [line_mode_codes + bx]
    call set_line_mode
.measure:
    call line_mode_measure
    mov bx, [line_mode_column]
    inc bx
    cmp bx, LINE_MODE_COLUMNS
    jb .mode
    mov ch, LINE_MODE_400
    call set_line_mode
    call graphics_gdc_restore_all
    mov word [cell_action], measure_cell
    mov si, str_line_modes_header
    call print_string
    xor bx, bx
.row:
    push bx
    shl bx, 1
    mov si, [line_mode_labels + bx]
    mov cx, LINE_MODE_LABEL_WIDTH
    call print_padded
    pop bx
    push bx
    mov cl, 4
    shl bx, cl
    lea si, [line_mode_values + bx]
    mov cx, LINE_MODE_COLUMNS
.column:
    push cx
    push si
    mov ax, [si]
    mov dx, [si + 2]
    mov cx, LINE_MODE_WIDTH
    call print_value
    pop si
    pop cx
    add si, 4
    loop .column
    call print_newline
    pop bx
    inc bx
    cmp bx, LINE_MODE_ROWS
    jb .row
    ret

; set_line_mode - INT 18h AH=42h with CH, then wait for two frames and
; blank the graphics display. Trashes all general registers.
set_line_mode:
    push ds
    push es
    push bp
    mov ah, CRT_BIOS_DISPLAY_AREA
    int 0x18
    cli
    pop bp
    pop es
    pop ds
    call wait_vsync
    call wait_vsync
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; store_value - store DX:AX at store_pointer and advance it by one row of
; line_mode_values. Trashes BX.
store_value:
    mov bx, [store_pointer]
    mov [bx], ax
    mov [bx + 2], dx
    add word [store_pointer], LINE_MODE_COLUMNS * 4
    ret

; line_mode_measure - measure the column line_mode_column of line_mode_values
; and of map_values.
line_mode_measure:
    mov ax, [line_mode_column]
    shl ax, 1
    shl ax, 1
    add ax, line_mode_values
    mov [store_pointer], ax
    mov byte [display_on], 0
.display:
    call set_display
    mov si, line_mode_lengths
.length:
    push si
    call line_setup
    mov cx, [si]
    call line_cell
    call gdc_run_mean_value
    mov ax, [cell_value]
    mov dx, [cell_value + 2]
    call store_value
    pop si
    add si, 2
    cmp si, line_mode_lengths_end
    jb .length
    cmp byte [display_on], 0
    jne .frame
    mov byte [display_on], 1
    jmp .display
.frame:
    mov al, GDC_BLANK
    call graphics_gdc_command
    call frame_value
    call store_value
    mov ax, [frame_lines100]
    xor dx, dx
    call store_value
    call line_value
    call store_value
    call hblank_value
    call store_value
    mov ax, [hblank_high100]
    mov dx, [hblank_high100 + 2]
    call store_value
    mov dx, GDC_STATUS_PORT
    call vsync_width_value
    call store_value
    mov al, GDC_DISPLAY
    call graphics_gdc_command
    mov ax, DISPLAY_VRAM_SEG
    mov [cell_ds], ax
    mov [cell_es], ax
    mov byte [cell_grcg], 0
    mov word [cell_egc], 0
    mov byte [column_flags], 0
    mov bx, raster_tests
.raster:
    push bx
    xor ax, ax
    mov [cell_si], ax
    mov [cell_di], ax
    mov [cell_bx], ax
    call test_cell
    mov ax, [cell_value]
    mov dx, [cell_value + 2]
    call store_value
    pop bx
    add bx, TEST_ENTRY_SIZE
    cmp bx, raster_tests_end
    jb .raster
    mov ax, [line_mode_column]
    shl ax, 1
    shl ax, 1
    add ax, map_values
    mov [store_pointer], ax
    call set_display_counts
    xor ax, ax
.map:
    push ax
    call set_chain
    call line_setup
    mov word [gdc_run_sync], graphics_gdc_sync_hblank
    mov cx, 1
    call line_cell
    call gdc_run_mean_value
    mov ax, [cell_value]
    mov dx, [cell_value + 2]
    call store_value
    call line_setup
    mov word [gdc_run_sync], graphics_gdc_sync_hblank
    mov cx, 4
    call line_cell
    call gdc_run_mean_value
    mov ax, [cell_value]
    mov dx, [cell_value + 2]
    call store_value
    pop ax
    add ax, MAP_STEP
    cmp ax, MAP_STEP * MAP_ROWS
    jb .map
    mov al, GDC_BLANK
    jmp graphics_gdc_command

; page_map - print the window map of every line mode, then the summary.
; Trashes all general registers.
page_map:
    mov si, str_map_title
    call print_string
    xor bx, bx
.row:
    push bx
    mov ax, bx
    mov cx, MAP_STEP
    mul cx
    call chain_clocks
    mov bx, 5
    call print_word_field
    pop bx
    push bx
    mov si, bx
    mov cl, 5
    shl si, cl
    add si, map_values
    mov cx, LINE_MODE_COLUMNS
.value:
    push cx
    push si
    mov ax, [si]
    mov dx, [si + 2]
    mov cx, MAP_WIDTH
    call print_value
    pop si
    push si
    mov ax, [si + LINE_MODE_COLUMNS * 4]
    mov dx, [si + LINE_MODE_COLUMNS * 4 + 2]
    mov cx, MAP_WIDTH
    call print_value
    pop si
    pop cx
    add si, 4
    loop .value
    call print_newline
    pop bx
    inc bx
    cmp bx, MAP_ROWS
    jb .row
    jmp print_summary

; timed_window_counts - call timed_window_routine and return its PIT counts in
; AX.
timed_window_counts:
    call pit_read
    push ax
    call [timed_window_routine]
    call pit_read
    pop dx
    sub dx, ax
    mov ax, dx
    ret

; irq0_isr - send a non-specific EOI, mark the entry and return.
irq0_isr:
    push ax
    mov al, PIC_EOI
    out PIC_COMMAND_PORT, al
    pop ax
    mov byte [cs:irq0_isr_entered], 1
    iret

; random_delay - LOOP 1 to 256 times by the next value of the LFSR.
; Trashes AX, CX.
random_delay:
    mov ax, [histogram_lfsr]
    shr ax, 1
    jnc .store
    xor ax, HISTOGRAM_LFSR_TAPS
.store:
    mov [histogram_lfsr], ax
    mov cx, ax
    xor ch, ch
    inc cx
.delay:
    loop .delay
    ret

; graphics_draw_cell - draw GDC_DRAW_REPS lines of graphics_draw_dots dots to
; the right from GDC_LINE_ADDRESS through ports A0h and A2h of the graphics
; GDC and print the mean, the minimum and the maximum CPU clocks from the FIGD
; command over the set drawing flag to the end of the drawing: an empty FIFO
; and the drawing flag clear. Then print the number of runs that showed the
; drawing flag, only these runs count. A run that does not end within 65536
; status reads makes the cell print a timeout marker. Trashes all general
; registers.
graphics_draw_cell:
    xor ax, ax
    mov [graphics_draw_sum], ax
    mov [graphics_draw_sum + 2], ax
    mov [graphics_draw_maximum], ax
    mov [graphics_draw_seen], ax
    mov [graphics_draw_timeout], al
    mov word [graphics_draw_minimum], 0xFFFF
    mov word [graphics_draw_rep], GDC_DRAW_REPS
.rep:
    call random_delay
    call graphics_gdc_wait_idle
    call graphics_draw_line_setup
    call graphics_gdc_wait_idle
    call pit_read
    push ax
    mov al, GDC_FIGD
    out GRAPHICS_GDC_DATA_PORT, al
    mov cx, GDC_START_POLLS
.start:
    in al, GDC_STATUS_PORT
    test al, GDC_STATUS_DRAWING
    jnz .drawing
    loop .start
    pop ax
    jmp .next
.drawing:
    xor cx, cx
.poll:
    in al, GDC_STATUS_PORT
    and al, GDC_STATUS_IDLE_MASK
    cmp al, GDC_STATUS_FIFO_EMPTY
    je .done
    loop .poll
    pop ax
    mov byte [graphics_draw_timeout], 1
    jmp .next
.done:
    call pit_read
    pop dx
    sub dx, ax
    inc word [graphics_draw_seen]
    cmp dx, [timing_max_counts]
    jbe .minimum
    mov [timing_max_counts], dx
.minimum:
    cmp dx, [graphics_draw_minimum]
    jae .maximum
    mov [graphics_draw_minimum], dx
.maximum:
    cmp dx, [graphics_draw_maximum]
    jbe .add
    mov [graphics_draw_maximum], dx
.add:
    add [graphics_draw_sum], dx
    adc word [graphics_draw_sum + 2], 0
.next:
    dec word [graphics_draw_rep]
    jnz .rep
    mov si, str_gdc_timeout
    cmp byte [graphics_draw_timeout], 0
    jne .marker
    mov si, str_gdc_no_flag
    cmp word [graphics_draw_seen], 0
    jne .print
.marker:
    call print_string
    jmp .seen
.print:
    mov ax, [graphics_draw_sum]
    mov dx, [graphics_draw_sum + 2]
    mov bx, [graphics_draw_seen]
    mov cx, GDC_COUNT_WIDTH
    call print_counts
    mov ax, [graphics_draw_minimum]
    xor dx, dx
    mov bx, 1
    mov cx, GDC_COUNT_WIDTH
    call print_counts
    mov ax, [graphics_draw_maximum]
    xor dx, dx
    mov bx, 1
    mov cx, GDC_COUNT_WIDTH
    call print_counts
.seen:
    mov ax, [graphics_draw_seen]
    mov bx, GDC_SEEN_WIDTH
    jmp print_word_field

; graphics_gdc_wait_idle - wait for an empty FIFO and the drawing flag clear
; on port A0h of the graphics GDC, at most 65536 status reads. Keeps CX.
; Trashes AL.
graphics_gdc_wait_idle:
    push cx
    xor cx, cx
.poll:
    in al, GDC_STATUS_PORT
    and al, GDC_STATUS_IDLE_MASK
    cmp al, GDC_STATUS_FIFO_EMPTY
    je .idle
    loop .poll
.idle:
    pop cx
    ret

; graphics_draw_line_setup - set the cursor of the graphics GDC to
; GDC_LINE_ADDRESS, dot 0, and the figure to a line of graphics_draw_dots dots
; to the right: DC = dots - 1, D = -DC, D2 = -2 DC and D1 = 0. Uses ports A0h
; and A2h. Trashes AX, BX.
graphics_draw_line_setup:
    mov al, GDC_CSRW
    call graphics_gdc_command
    mov ax, GDC_LINE_ADDRESS
    call graphics_gdc_parameter_word
    xor al, al
    out GRAPHICS_GDC_PARAMETER_PORT, al
    mov al, GDC_FIGS
    call graphics_gdc_command
    mov al, GDC_FIGS_LINE_RIGHT
    out GRAPHICS_GDC_PARAMETER_PORT, al
    mov bx, [graphics_draw_dots]
    dec bx
    mov ax, bx
    call graphics_gdc_parameter_word
    mov ax, bx
    neg ax
    and ax, GDC_PARAMETER_MASK
    call graphics_gdc_parameter_word
    mov ax, bx
    shl ax, 1
    neg ax
    and ax, GDC_PARAMETER_MASK
    call graphics_gdc_parameter_word
    xor ax, ax
    jmp graphics_gdc_parameter_word

; graphics_gdc_parameter_word - send AX as two parameter bytes to port A0h of
; the graphics GDC, low byte first, with no FIFO wait. Trashes AX.
graphics_gdc_parameter_word:
    out GRAPHICS_GDC_PARAMETER_PORT, al
    mov al, ah
    out GRAPHICS_GDC_PARAMETER_PORT, al
    ret

; print_counts - print the PIT counts DX:AX divided by BX as CPU clocks in a
; field of CX columns.
print_counts:
    push cx
    call counts_value
    pop bx
    jmp print_fixed2

; counts_value - the PIT counts DX:AX divided by BX as CPU clocks x 100 in
; DX:AX.
counts_value:
    mov [div_num], ax
    mov [div_num + 2], dx
    push bx
    mov bx, [cpu_per_pit_x1000]
    call mul32_16
    pop ax
    mov bx, 10
    mul bx
    mov [div_den], ax
    mov [div_den + 2], dx
    call udiv32_32_rounded
    mov ax, [div_quot]
    mov dx, [div_quot + 2]
    ret

empty_isr:
    iret

; print_summary - print port 42h, the E plane check, the largest PIT count of a
; timed run and the page of that run. The page ends without a line feed.
; Trashes all general registers.
print_summary:
    mov si, str_port_b
    call print_string
    mov al, [port_b_value]
    call print_hex_byte
    mov si, str_e_plane
    call print_string
    mov si, str_no
    test byte [hardware], HW_E_PLANE
    jz .e_plane
    mov si, str_yes
.e_plane:
    call print_string
    mov si, str_max_counts
    call print_string
    mov ax, [timing_max_counts]
    mov bx, 1
    call print_word_field
    mov si, str_max_page
    call print_string
    mov ax, [max_page]
    or ax, ax
    jnz .page
    mov si, str_first_pages
    jmp print_string
.page:
    mov bx, 1
    jmp print_word_field

; Test entries: the layout of a micro test entry, followed by the flags, the
; HW_* bits of the devices that the test needs and the AX and DX values of the
; test. The first expansion of a list gives the entries, the second the labels
; and the group bytes. The seventh parameter is the offset of the rel16 field
; of a near call in the group, the eighth the HW_* bits.
%macro test_entry 3-8 0, 1, 0, 0, 0
%if table_pass = 0
    dw table_label_ %+ table_index, table_pattern_ %+ table_index, %3
    db table_pattern_end_ %+ table_index - table_pattern_ %+ table_index, %7
    db %4, %8
    dw %5, %6
%else
table_label_ %+ table_index: db %1, 0
table_pattern_ %+ table_index: db %2
table_pattern_end_ %+ table_index:
%if (table_pattern_end_ %+ table_index - table_pattern_ %+ table_index) % 2
%error "a group has an odd length"
%endif
%endif
%assign table_index table_index + 1
%endmacro

; test_entry_pair - a test of an operation twice back to back and a test of the
; operation twice with four NOPs after each.
%macro test_entry_pair 3-7 0, 1, 0, 0
%strcat pair_back "2x ", %1
%strcat pair_gap "2x(", %1, ";4N)"
    test_entry pair_back, {%2, %2}, %3, %4, %5, %6, 0, %7
    test_entry pair_gap, {%2, N4, %2, N4}, %3, %4, %5, %6, 0, %7
%endmacro

; test_table_body - emit the entries of the list macro %2 at the label %1 and
; %1_end, then the labels and group bytes.
%macro test_table_body 2
%assign table_pass 0
%assign table_index table_base
%1:
    %2
%1 %+ _end:
%assign table_pass 1
%assign table_index table_base
    %2
%assign table_base table_base + 1000
%endmacro
%assign table_base 10000

; Group bytes.
%define N1 0x90
%define N2 0x90, 0x90
%define N4 0x90, 0x90, 0x90, 0x90
%define N8 N4, N4
%define DISP_W 0x26, 0x89, 0x06, 0x00, 0x00   ; mov es:[0], ax
%define DISP_R 0x26, 0x8B, 0x16, 0x00, 0x00   ; mov dx, es:[0]
%define DS_W 0x3E, 0x89, 0x06, 0x00, 0x00     ; mov ds:[0], ax
%define DS_R 0x3E, 0x8B, 0x16, 0x00, 0x00     ; mov dx, ds:[0]
%define SHL_BX_CL 0xD3, 0xE3
%define INC_CX 0x41
%define MOV_DI(n) 0xBF, (n) & 0xFF, (n) >> 8
%define MOV_SI(n) 0xBE, (n) & 0xFF, (n) >> 8
%define MOV_CX(n) 0xB9, (n) & 0xFF, (n) >> 8
%define XOR_SI 0x31, 0xF6
%define REP_STOSW 0xF3, 0xAB
%define REP_STOSB 0xF3, 0xAA
%define REP_LODSW 0xF3, 0xAD
%define REP_LODSB 0xF3, 0xAC
%define REP_MOVSW 0xF3, 0xA5
%define REP_SS_MOVSW 0xF3, 0x36, 0xA5
%define REP_ES_LODSW 0xF3, 0x26, 0xAD
%define REPNE_SCASW 0xF2, 0xAF
%define REPE_CMPSW 0xF3, 0xA7
%define LODSW_ 0xAD
%define ES_LODSB 0x26, 0xAC
%define STOSW_ 0xAB
%define IN_AL(p) 0xE4, (p)
%define IN_AX(p) 0xE5, (p)
%define OUT_AL(p) 0xE6, (p)
%define OUT_DX_AX OPCODE_OUT_DX_AX
%define REP_MOVSB 0xF3, 0xA4

; NOPS1 to NOPS16 and INCS1 to INCS16: 1 to 16 NOPs and INC CX.
%assign list_count 1
%xdefine nops_list 0x90
%xdefine incs_list INC_CX
%rep 16
%xdefine NOPS%[list_count] nops_list
%xdefine INCS%[list_count] incs_list
%xdefine nops_list nops_list, 0x90
%xdefine incs_list incs_list, INC_CX
%assign list_count list_count + 1
%endrep

; Raster cells: display memory from the rising edge of VSYNC and 10 ms later,
; in the middle of the displayed lines.
%macro raster_list 0
    test_entry "2x W at VSYNC", {DISP_W, DISP_W}, MICRO_LONG_RASTER, CELL_AT_VSYNC
    test_entry "2x R at VSYNC", {DISP_R, DISP_R}, MICRO_LONG_RASTER, CELL_AT_VSYNC
    test_entry "2x W in display", {DISP_W, DISP_W}, MICRO_LONG_RASTER, CELL_AT_DISPLAY
    test_entry "2x R in display", {DISP_R, DISP_R}, MICRO_LONG_RASTER, CELL_AT_DISPLAY
%endmacro
test_table_body raster_tests, raster_list

; Gap rows: the write and the read of a row with the gap %2 after each
; access, labelled %1.
%macro gap_row 2
    test_entry %1, {DISP_W, %2, DISP_W, %2}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_R, %2, DISP_R, %2}, MICRO_LONG_SLOWEST
%endmacro
%macro gap_list 0
    test_entry "2x m", {DISP_W, DISP_W}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_R, DISP_R}, MICRO_LONG_SLOWEST
%assign list_count 1
%rep 16
%defstr list_count_string list_count
%strcat list_label "2x(m;", list_count_string, "N)"
    gap_row list_label, {NOPS%[list_count]}
%assign list_count list_count + 1
%endrep
%assign list_count 1
%rep 16
%defstr list_count_string list_count
%strcat list_label "2x(m;", list_count_string, " INC CX)"
    gap_row list_label, {INCS%[list_count]}
%assign list_count list_count + 1
%endrep
%endmacro
test_table_body gap_tests, gap_list

; Shift rows: the write, the read and SHL alone of a row with SHL BX,CL of
; CL = 0 to 31 after each access.
%macro shift_list 0
%assign list_count 0
%rep 32
%defstr list_count_string list_count
%strcat list_label "2x(m;SHL ", list_count_string, ")"
    test_entry list_label, {DISP_W, SHL_BX_CL, DISP_W, SHL_BX_CL}, MICRO_LONG_HEAVY, CELL_CX_FROM_DX, 1, list_count
    test_entry "", {DISP_R, SHL_BX_CL, DISP_R, SHL_BX_CL}, MICRO_LONG_HEAVY, CELL_CX_FROM_DX, 1, list_count
    test_entry "", {SHL_BX_CL, SHL_BX_CL}, MICRO_LONG_HEAVY, CELL_CX_FROM_DX, 1, list_count
%assign list_count list_count + 1
%endrep
%endmacro
test_table_body shift_tests, shift_list

; String reads from DS:0. CG reads read the glyph of the selected code.
%macro read_list 0
    test_entry "REP LODSW 1", {MOV_SI(0), MOV_CX(1), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 2", {MOV_SI(0), MOV_CX(2), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 3", {MOV_SI(0), MOV_CX(3), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 4", {MOV_SI(0), MOV_CX(4), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 5", {MOV_SI(0), MOV_CX(5), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 6", {MOV_SI(0), MOV_CX(6), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 7", {MOV_SI(0), MOV_CX(7), REP_LODSW}, MICRO_LONG_SLOWEST
    test_entry "REP LODSW 8", {MOV_SI(0), MOV_CX(8), REP_LODSW}, MICRO_LONG_HEAVY
    test_entry "REP LODSW 12", {MOV_SI(0), MOV_CX(12), REP_LODSW}, MICRO_LONG_HEAVY
    test_entry "REP LODSW 16", {MOV_SI(0), MOV_CX(16), REP_LODSW}, MICRO_LONG_HEAVY
    test_entry "REP LODSB 1", {MOV_SI(0), MOV_CX(1), REP_LODSB}, MICRO_LONG_SLOWEST
    test_entry "REP LODSB 2", {MOV_SI(0), MOV_CX(2), REP_LODSB}, MICRO_LONG_SLOWEST
    test_entry "REP LODSB 4", {MOV_SI(0), MOV_CX(4), REP_LODSB}, MICRO_LONG_SLOWEST
    test_entry "REP LODSB 16", {MOV_SI(0), MOV_CX(16), REP_LODSB}, MICRO_LONG_HEAVY
    test_entry "XOR SI;2x LODSW", {XOR_SI, LODSW_, LODSW_}, MICRO_LONG_SLOWEST
    test_entry "XOR SI;4x LODSW", {XOR_SI, LODSW_, LODSW_, LODSW_, LODSW_}, MICRO_LONG_SLOWEST
    test_entry "XOR SI;8x LODSW", {XOR_SI, LODSW_, LODSW_, LODSW_, LODSW_, LODSW_, LODSW_, LODSW_, LODSW_}, MICRO_LONG_HEAVY
    test_entry "XOR SI;4x(LODSW;LOOP)", {XOR_SI, MOV_CX(4), LODSW_, 0xE2, 0xFD}, MICRO_LONG_SLOWEST
    test_entry "XOR SI;REP ES:LODSW 8", {XOR_SI, MOV_CX(8), REP_ES_LODSW}, MICRO_LONG_HEAVY
    test_entry "REPNE SCASW 8", {MOV_DI(0), MOV_CX(8), REPNE_SCASW}, MICRO_LONG_HEAVY, 0, SCAN_WORD
    test_entry "REPE CMPSW 8", {XOR_SI, MOV_DI(0), MOV_CX(8), REPE_CMPSW}, MICRO_LONG_HEAVY
%endmacro
test_table_body read_tests, read_list

; String writes to ES:0 and moves. RAM>m reads SS:0. The CG cells stay below
; offset 20h, the glyph of the gaiji.
%macro write_list 0
    test_entry "REP STOSW 1", {MOV_DI(0), MOV_CX(1), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 2", {MOV_DI(0), MOV_CX(2), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 3", {MOV_DI(0), MOV_CX(3), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 4", {MOV_DI(0), MOV_CX(4), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 5", {MOV_DI(0), MOV_CX(5), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 6", {MOV_DI(0), MOV_CX(6), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 7", {MOV_DI(0), MOV_CX(7), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSW 8", {MOV_DI(0), MOV_CX(8), REP_STOSW}, MICRO_LONG_HEAVY
    test_entry "REP STOSW 12", {MOV_DI(0), MOV_CX(12), REP_STOSW}, MICRO_LONG_HEAVY
    test_entry "REP STOSW 16", {MOV_DI(0), MOV_CX(16), REP_STOSW}, MICRO_LONG_HEAVY
    test_entry "REP STOSW 4 odd", {MOV_DI(1), MOV_CX(4), REP_STOSW}, MICRO_LONG_SLOWEST
    test_entry "REP STOSB 1", {MOV_DI(0), MOV_CX(1), REP_STOSB}, MICRO_LONG_SLOWEST
    test_entry "REP STOSB 2", {MOV_DI(0), MOV_CX(2), REP_STOSB}, MICRO_LONG_SLOWEST
    test_entry "REP STOSB 4", {MOV_DI(0), MOV_CX(4), REP_STOSB}, MICRO_LONG_SLOWEST
    test_entry "REP STOSB 16", {MOV_DI(0), MOV_CX(16), REP_STOSB}, MICRO_LONG_HEAVY
    test_entry "REP MOVSW RAM>m 1", {MOV_SI(0), MOV_DI(0), MOV_CX(1), REP_SS_MOVSW}, MICRO_LONG_SLOWEST
    test_entry "REP MOVSW RAM>m 4", {MOV_SI(0), MOV_DI(0), MOV_CX(4), REP_SS_MOVSW}, MICRO_LONG_SLOWEST
    test_entry "REP MOVSW RAM>m 16", {MOV_SI(0), MOV_DI(0), MOV_CX(16), REP_SS_MOVSW}, MICRO_LONG_HEAVY
    test_entry "REP MOVSW RAM>m 4 odd", {MOV_SI(0), MOV_DI(1), MOV_CX(4), REP_SS_MOVSW}, MICRO_LONG_SLOWEST
    test_entry "REP MOVSW m>m 4;N", {MOV_SI(0), MOV_DI(0x10), MOV_CX(4), REP_MOVSW, N1}, MICRO_LONG_SLOWEST
    test_entry "REP MOVSW m>m 8;N", {MOV_SI(0), MOV_DI(0x10), MOV_CX(8), REP_MOVSW, N1}, MICRO_LONG_HEAVY
    test_entry "REP MOVSW m>m 4 odd;N", {MOV_SI(0), MOV_DI(0x11), MOV_CX(4), REP_MOVSW, N1}, MICRO_LONG_SLOWEST
%endmacro
test_table_body write_tests, write_list

; Cross tests: two accesses with 0, 4 and 8 NOPs after each. The pairs are a
; write through ES and an access through DS, an OUT and a VRAM write, or two
; word OUTs to an EGC register. OUT 7Ch and OUT A6h write AL = 0, OUT 4A0h
; writes FFF0h (all planes) and OUT 4AEh writes 000Fh (16 bits).
%macro cross_list 0
    test_entry "", {DISP_W, DS_R}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_W, N4, DS_R, N4}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_W, N8, DS_R, N8}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_W, DS_W}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_W, N4, DS_W, N4}, MICRO_LONG_SLOWEST
    test_entry "", {DISP_W, N8, DS_W, N8}, MICRO_LONG_SLOWEST
    test_entry "", {OUT_AL(GRCG_MODE_PORT), DISP_W, OUT_AL(GRCG_MODE_PORT), DISP_W}, MICRO_LONG_SLOWEST, 0, 0, 0, 0, HW_GRCG
    test_entry "", {OUT_AL(GRCG_MODE_PORT), N2, DISP_W, N2, OUT_AL(GRCG_MODE_PORT), N2, DISP_W, N2}, MICRO_LONG_SLOWEST, 0, 0, 0, 0, HW_GRCG
    test_entry "", {OUT_AL(GRCG_MODE_PORT), N4, DISP_W, N4, OUT_AL(GRCG_MODE_PORT), N4, DISP_W, N4}, MICRO_LONG_SLOWEST, 0, 0, 0, 0, HW_GRCG
    test_entry "", {OUT_AL(GRAPHICS_DRAW_PAGE_PORT), DISP_W, OUT_AL(GRAPHICS_DRAW_PAGE_PORT), DISP_W}, MICRO_LONG_SLOWEST, 0, 0, 0, 0, HW_PAGE1
    test_entry "", {OUT_AL(GRAPHICS_DRAW_PAGE_PORT), N2, DISP_W, N2, OUT_AL(GRAPHICS_DRAW_PAGE_PORT), N2, DISP_W, N2}, MICRO_LONG_SLOWEST, 0, 0, 0, 0, HW_PAGE1
    test_entry "", {OUT_AL(GRAPHICS_DRAW_PAGE_PORT), N4, DISP_W, N4, OUT_AL(GRAPHICS_DRAW_PAGE_PORT), N4, DISP_W, N4}, MICRO_LONG_SLOWEST, 0, 0, 0, 0, HW_PAGE1
    test_entry "", {OUT_DX_AX, DISP_W, OUT_DX_AX, DISP_W}, MICRO_LONG_SLOWEST, 0, EGC_ALL_PLANES, EGC_ACCESS_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, N2, DISP_W, N2, OUT_DX_AX, N2, DISP_W, N2}, MICRO_LONG_SLOWEST, 0, EGC_ALL_PLANES, EGC_ACCESS_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, N4, DISP_W, N4, OUT_DX_AX, N4, DISP_W, N4}, MICRO_LONG_SLOWEST, 0, EGC_ALL_PLANES, EGC_ACCESS_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, OUT_DX_AX}, MICRO_LONG_SLOWEST, 0, EGC_ALL_PLANES, EGC_ACCESS_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, N4, OUT_DX_AX, N4}, MICRO_LONG_SLOWEST, 0, EGC_ALL_PLANES, EGC_ACCESS_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, N8, OUT_DX_AX, N8}, MICRO_LONG_SLOWEST, 0, EGC_ALL_PLANES, EGC_ACCESS_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, OUT_DX_AX}, MICRO_LONG_SLOWEST, 0, EGC_WORD_LENGTH, EGC_LENGTH_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, N4, OUT_DX_AX, N4}, MICRO_LONG_SLOWEST, 0, EGC_WORD_LENGTH, EGC_LENGTH_PORT, 0, HW_EGC
    test_entry "", {OUT_DX_AX, N8, OUT_DX_AX, N8}, MICRO_LONG_SLOWEST, 0, EGC_WORD_LENGTH, EGC_LENGTH_PORT, 0, HW_EGC
%endmacro
test_table_body cross_tests, cross_list
cross_wr_0 equ cross_tests + 0 * TEST_ENTRY_SIZE
cross_wr_4 equ cross_tests + 1 * TEST_ENTRY_SIZE
cross_wr_8 equ cross_tests + 2 * TEST_ENTRY_SIZE
cross_ww_0 equ cross_tests + 3 * TEST_ENTRY_SIZE
cross_ww_4 equ cross_tests + 4 * TEST_ENTRY_SIZE
cross_ww_8 equ cross_tests + 5 * TEST_ENTRY_SIZE
cross_out_7c_0 equ cross_tests + 6 * TEST_ENTRY_SIZE
cross_out_7c_4 equ cross_tests + 7 * TEST_ENTRY_SIZE
cross_out_7c_8 equ cross_tests + 8 * TEST_ENTRY_SIZE
cross_out_a6_0 equ cross_tests + 9 * TEST_ENTRY_SIZE
cross_out_a6_4 equ cross_tests + 10 * TEST_ENTRY_SIZE
cross_out_a6_8 equ cross_tests + 11 * TEST_ENTRY_SIZE
cross_out_4a0_0 equ cross_tests + 12 * TEST_ENTRY_SIZE
cross_out_4a0_4 equ cross_tests + 13 * TEST_ENTRY_SIZE
cross_out_4a0_8 equ cross_tests + 14 * TEST_ENTRY_SIZE
egc_out_4a0_0 equ cross_tests + 15 * TEST_ENTRY_SIZE
egc_out_4a0_4 equ cross_tests + 16 * TEST_ENTRY_SIZE
egc_out_4a0_8 equ cross_tests + 17 * TEST_ENTRY_SIZE
egc_out_4ae_0 equ cross_tests + 18 * TEST_ENTRY_SIZE
egc_out_4ae_4 equ cross_tests + 19 * TEST_ENTRY_SIZE
egc_out_4ae_8 equ cross_tests + 20 * TEST_ENTRY_SIZE
%if cross_tests_end - cross_tests != 21 * TEST_ENTRY_SIZE
%error "the cross test names do not match the list"
%endif

; EGC rows: a string read from DS:%2, a string write to ES:%2 and a copy from
; DS:%2 to ES:EGC_COPY_DESTINATION+%2 of %3 elements of %7 bits. The copy
; loads the bit length into the EGC first.
%macro egc_row 8
    test_entry %1, {MOV_SI(%2), MOV_CX(%3), %4}, %8
    test_entry "", {MOV_DI(%2), MOV_CX(%3), %5}, %8
    test_entry "", {MOV_SI(%2), MOV_DI(EGC_COPY_DESTINATION + %2), MOV_CX(%3), OUT_DX_AX, %6}, %8, 0, %3 * %7 - 1, EGC_LENGTH_PORT
%endmacro
%macro egc_list 0
    egc_row "1 word", 0, 1, {REP_LODSW}, {REP_STOSW}, {REP_MOVSW}, 16, MICRO_LONG_SLOWEST
    egc_row "2 words", 0, 2, {REP_LODSW}, {REP_STOSW}, {REP_MOVSW}, 16, MICRO_LONG_SLOWEST
    egc_row "4 words", 0, 4, {REP_LODSW}, {REP_STOSW}, {REP_MOVSW}, 16, MICRO_LONG_SLOWEST
    egc_row "8 words", 0, 8, {REP_LODSW}, {REP_STOSW}, {REP_MOVSW}, 16, MICRO_LONG_HEAVY
    egc_row "16 words", 0, 16, {REP_LODSW}, {REP_STOSW}, {REP_MOVSW}, 16, MICRO_LONG_HEAVY
    egc_row "4 bytes", 0, 4, {REP_LODSB}, {REP_STOSB}, {REP_MOVSB}, 8, MICRO_LONG_SLOWEST
    egc_row "4 words odd", 1, 4, {REP_LODSW}, {REP_STOSW}, {REP_MOVSW}, 16, MICRO_LONG_SLOWEST
%endmacro
test_table_body egc_tests, egc_list

; Small regions: attributes, VRAM of page 1, the E plane in 8-color mode.
%macro region_list 0
    test_entry "2x W", {DISP_W, DISP_W}, MICRO_LONG_SLOWEST
    test_entry "2x R", {DISP_R, DISP_R}, MICRO_LONG_SLOWEST
    test_entry "2x(W;4N)", {DISP_W, N4, DISP_W, N4}, MICRO_LONG_SLOWEST
%endmacro
test_table_body region_tests, region_list

; Refresh kinds, one run each.
%macro refresh_list 0
    test_entry "RAM fetch", {0x8B, 0xD8}, 16
    test_entry "RAM read", {ES_LODSB}, 16
    test_entry "open bus", {ES_LODSB}, 32
    test_entry "VRAM read", {ES_LODSB}, 16
    test_entry "VRAM write", {STOSW_, STOSW_}, 8, 0, REFRESH_WORD
    test_entry "TRAM read", {ES_LODSB}, 24
    test_entry "IN AL,42h", {IN_AL(SYSTEM_PORT_B)}, 1
%endmacro
test_table_body refresh_tests, refresh_list

; Port reads without a read side effect and OUT 64h, which arms the VSYNC
; interrupt.
%macro port_list 0
    test_entry_pair "IN AL,20h", {IN_AL(0x20)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,21h", {IN_AL(0x21)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,23h", {IN_AL(0x23)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,25h", {IN_AL(0x25)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,27h", {IN_AL(0x27)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,70h", {IN_AL(0x70)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,72h", {IN_AL(0x72)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,74h", {IN_AL(0x74)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,76h", {IN_AL(0x76)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,78h", {IN_AL(0x78)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,7Ah", {IN_AL(0x7A)}, MICRO_LONG_MEDIUM
    test_entry_pair "IN AL,7Ch", {IN_AL(0x7C)}, MICRO_LONG_MEDIUM, 0, 1, 0, HW_GRCG
    test_entry_pair "OUT 64h,AL", {OUT_AL(VSYNC_INTERRUPT_PORT)}, MICRO_LONG_MEDIUM
%endmacro
test_table_body port_tests, port_list

; Addressing rows: MOV AX,m, MOV m,AX and ADD m,AX through [SI], [SI+d8] and
; [SI+d16] with 0 to 4 NOPs after each access.
%macro addressing_row 2
    test_entry %1, {%2, %2}, MICRO_LONG_SLOWEST
    test_entry "", {%2, N1, %2, N1}, MICRO_LONG_SLOWEST
    test_entry "", {%2, N2, %2, N2}, MICRO_LONG_SLOWEST
    test_entry "", {%2, N2, N1, %2, N2, N1}, MICRO_LONG_SLOWEST
    test_entry "", {%2, N4, %2, N4}, MICRO_LONG_SLOWEST
%endmacro
%macro addressing_list 0
    addressing_row "R [SI]", {0x8B, 0x04}
    addressing_row "R [SI+d8]", {0x8B, 0x44, 0x00}
    addressing_row "R [SI+d16]", {0x8B, 0x84, 0x00, 0x00}
    addressing_row "W [SI]", {0x89, 0x04}
    addressing_row "W [SI+d8]", {0x89, 0x44, 0x00}
    addressing_row "W [SI+d16]", {0x89, 0x84, 0x00, 0x00}
    addressing_row "ADD [SI]", {0x01, 0x04}
    addressing_row "ADD [SI+d8]", {0x01, 0x44, 0x00}
    addressing_row "ADD [SI+d16]", {0x01, 0x84, 0x00, 0x00}
%endmacro
test_table_body addressing_tests, addressing_list

; Stack, jump, odd port and odd string tests in on-board RAM. DEC SP keeps
; the pushes below the return address of the block.
%macro stack_list 0
    test_entry "DEC SP;INT 80h;INC SP", {0x4C, 0xCD, EMPTY_INTERRUPT, 0x44}, MICRO_LONG_SLOWEST
    test_entry "DEC SP;INC SP;INT 80h", {0x4C, 0x44, 0xCD, EMPTY_INTERRUPT}, MICRO_LONG_SLOWEST
    test_entry "JMP to even", {0xEB, 0x00, N2}, MICRO_LONG_SLOW
    test_entry "JMP to odd", {N1, 0xEB, 0x00, N1}, MICRO_LONG_SLOW
    test_entry "DEC SP;INC SP;PUSH;POP", {0x4C, 0x44, 0x50, 0x58}, MICRO_LONG_SLOW
    test_entry "DEC SP;PUSH;POP;INC SP", {0x4C, 0x50, 0x58, 0x44}, MICRO_LONG_SLOW
    test_entry "DEC SP;INC SP;CALL;NOP", {0x4C, 0x44, 0xE8, 0x00, 0x00, N1}, MICRO_LONG_SLOW, 0, 1, 0, 3
    test_entry "DEC SP;CALL;INC SP;NOP", {0x4C, 0xE8, 0x00, 0x00, 0x44, N1}, MICRO_LONG_SLOW, 0, 1, 0, 2
    test_entry "2x IN AL,42h", {IN_AL(SYSTEM_PORT_B), IN_AL(SYSTEM_PORT_B)}, MICRO_LONG_MEDIUM
    test_entry "2x IN AX,42h", {IN_AX(SYSTEM_PORT_B), IN_AX(SYSTEM_PORT_B)}, MICRO_LONG_MEDIUM
    test_entry "2x IN AX,43h", {IN_AX(SYSTEM_PORT_B + 1), IN_AX(SYSTEM_PORT_B + 1)}, MICRO_LONG_MEDIUM
    test_entry "REP MOVSW 8 even;N", {MOV_SI(MOVE_SOURCE), MOV_DI(MOVE_DESTINATION), MOV_CX(8), REP_MOVSW, N1}, MICRO_LONG_HEAVY
    test_entry "REP MOVSW 8 odd;N", {MOV_SI(MOVE_SOURCE + 1), MOV_DI(MOVE_DESTINATION + 1), MOV_CX(8), REP_MOVSW, N1}, MICRO_LONG_HEAVY
%endmacro
test_table_body stack_tests, stack_list

; Data of the second part.

part2_page_list:
    dw page_draw_mode
    dw page_window
    dw page_gdc_timing
    dw page_character
    dw page_wdat
    dw page_lines
    dw page_frame
    dw page_gaps
    dw page_shifts
    dw page_shifts_gaps
    dw page_reads
    dw page_writes
    dw page_egc
    dw page_cross
    dw page_refresh
    dw page_irq
    dw page_addressing
    dw page_line_modes
    dw page_map
part2_page_list_end:
%if (part2_page_list_end - part2_page_list) / 2 != PART2_PAGES
%error "PART2_PAGES does not match the page list"
%endif

grcg_tiles: db 0x55, 0xAA, 0x0F, 0xF0

; Figure parameters after a GDC reset: P1, DC, D, D2, D1 and DM.
figs_reset_bytes:
    db 0
    dw 0, GDC_RESET_D, GDC_RESET_D, GDC_RESET_D1, GDC_RESET_D1

; Delays after the rising edge of VSYNC in 0.1 ms.
vsync_delays:
    dw 0, 3, 6, 10, 15, 20
vsync_delays_end:

; Lengths of the GDC lines in dots.
gdc_lengths:
    dw 1, 16, 64, 256, 1024
gdc_lengths_end:

; Line lengths in dots of the start, queue and line mode cells, words of the
; RDAT cells.
start_lengths:
    dw 1, 16, 256
start_lengths_end:
queue_lengths:
    dw 16, 256
queue_lengths_end:
rdat_lengths:
    dw 1, 8, 64
rdat_lengths_end:
line_mode_lengths:
    dw 16, 64, 256, 1024
line_mode_lengths_end:

; Graphics characters: label, pattern, width and lines.
pattern_00: times PATTERN_BYTES db 0x00
pattern_ff: times PATTERN_BYTES db 0xFF
pattern_55: times PATTERN_BYTES / 2 db 0x55, 0xAA
gdc_characters:
    dw str_char_8x8_00, pattern_00, 8, 8
    dw str_char_8x8_ff, pattern_ff, 8, 8
    dw str_char_8x8_55, pattern_55, 8, 8
    dw str_char_16x8_00, pattern_00, 16, 8
    dw str_char_16x8_ff, pattern_ff, 16, 8
    dw str_char_16x8_55, pattern_55, 16, 8
    dw str_char_8x16_00, pattern_00, 8, 16
    dw str_char_8x16_ff, pattern_ff, 8, 16
    dw str_char_8x16_55, pattern_55, 8, 16
gdc_characters_end:

; Character columns: the ZOOM parameter and the direction.
character_columns:
    db 0, 0
    db 0, 2
    db 1, 0
    db 1, 2
    db 3, 0
    db 3, 2
character_columns_end:

; Shapes: label, setter, direction, first and second size, DM of the arcs.
%macro shape_entry 6
    dw %1, %2
    db %3, 0
    dw %4, %5, %6
%endmacro
gdc_shapes:
    shape_entry str_rectangle_4x4, set_rectangle, 0, 4, 4, 0
    shape_entry str_rectangle_16x8, set_rectangle, 0, 16, 8, 0
    shape_entry str_rectangle_64x32, set_rectangle, 0, 64, 32, 0
    shape_entry str_arc_8_0, set_arc, 0, 12, 8, 0
    shape_entry str_arc_8_4, set_arc, 0, 12, 8, 4
    shape_entry str_arc_32_0, set_arc, 0, 46, 32, 0
    shape_entry str_arc_32_16, set_arc, 0, 46, 32, 16
gdc_shapes_end:

; WDAT rows: label, the transfer type and the words.
%macro wdat_row 3
    dw %1
    db %2, 0
    dw %3
%endmacro
wdat_rows:
    wdat_row str_wdat_w_1, GDC_WDAT, 1
    wdat_row str_wdat_w_16, GDC_WDAT, 16
    wdat_row str_wdat_w_64, GDC_WDAT, 64
    wdat_row str_wdat_w_256, GDC_WDAT, 256
    wdat_row str_wdat_l_1, GDC_WDAT_LOW, 1
    wdat_row str_wdat_l_16, GDC_WDAT_LOW, 16
    wdat_row str_wdat_l_64, GDC_WDAT_LOW, 64
    wdat_row str_wdat_l_256, GDC_WDAT_LOW, 256
    wdat_row str_wdat_h_1, GDC_WDAT_HIGH, 1
    wdat_row str_wdat_h_16, GDC_WDAT_HIGH, 16
    wdat_row str_wdat_h_64, GDC_WDAT_HIGH, 64
    wdat_row str_wdat_h_256, GDC_WDAT_HIGH, 256
wdat_rows_end:

plane_labels:
    dw str_plane_b, str_plane_r, str_plane_g, str_plane_e

; Line columns: the dot of the cursor, the WDAT mode command and the dots
; along the minor axis.
line_columns:
    db 0, GDC_WDAT, 0
    db 8, GDC_WDAT, 0
    db 0, GDC_WDAT | 1, 0
    db 0, GDC_WDAT | 2, 0
    db 0, GDC_WDAT | 3, 0
    db 0, GDC_WDAT, DIRECTION_DOTS - 1
line_columns_end:

; INT 18h AH=42h codes of the line mode columns, the boot column first.
line_mode_codes:
    db 0, LINE_MODE_400, LINE_MODE_200_LOWER, LINE_MODE_200_UPPER

line_mode_labels:
    dw str_line_mode_blank_16, str_line_mode_blank_64, str_line_mode_blank_256, str_line_mode_blank_1024
    dw str_line_mode_display_16, str_line_mode_display_64, str_line_mode_display_256, str_line_mode_display_1024
    dw str_line_mode_frame, str_line_mode_lines, str_line_mode_line, str_line_mode_duty
    dw str_line_mode_hblank, str_line_mode_vsync
    dw str_line_mode_raster_w_vsync, str_line_mode_raster_r_vsync
    dw str_line_mode_raster_w_display, str_line_mode_raster_r_display
%if ($ - line_mode_labels) / 2 != LINE_MODE_ROWS
%error "LINE_MODE_ROWS does not match the labels"
%endif

; Columns: label, segment of DS and ES, GRCG mode and flags.
%macro matrix_column 4
    dw %1, %2
    db %3, %4
%endmacro

; Grid columns: label, segment of DS and ES, GRCG mode, flags, the test of
; the row, the register set and the EGC registers, 0 for the EGC off.
%macro grid_column 7
    dw %1, %2
    db %3, %4, %5, %6
    dw %7
%endmacro

raster_columns:
    matrix_column str_column_tram_8, DISPLAY_TEXT_SEG, 0, 0
    matrix_column str_column_b_8, DISPLAY_VRAM_SEG, 0, 0
raster_columns_end:

gap_columns:
    grid_column str_column_w_tram, DISPLAY_TEXT_SEG, 0, 0, 0, REGISTERS_ZERO, 0
    grid_column str_column_r_tram, DISPLAY_TEXT_SEG, 0, 0, 1, REGISTERS_ZERO, 0
    grid_column str_column_w_vram, DISPLAY_VRAM_SEG, 0, 0, 0, REGISTERS_ZERO, 0
    grid_column str_column_r_vram, DISPLAY_VRAM_SEG, 0, 0, 1, REGISTERS_ZERO, 0
    grid_column str_column_w_ram, DISPLAY_RAM_SEG, 0, 0, 0, REGISTERS_ZERO, 0
    grid_column str_column_r_ram, DISPLAY_RAM_SEG, 0, 0, 1, REGISTERS_ZERO, 0
gap_columns_end:

shift_columns:
    grid_column str_column_w_tram, DISPLAY_TEXT_SEG, 0, 0, 0, REGISTERS_ZERO, 0
    grid_column str_column_r_tram, DISPLAY_TEXT_SEG, 0, 0, 1, REGISTERS_ZERO, 0
    grid_column str_column_w_vram, DISPLAY_VRAM_SEG, 0, 0, 0, REGISTERS_ZERO, 0
    grid_column str_column_r_vram, DISPLAY_VRAM_SEG, 0, 0, 1, REGISTERS_ZERO, 0
    grid_column str_column_w_ram, DISPLAY_RAM_SEG, 0, 0, 0, REGISTERS_ZERO, 0
    grid_column str_column_r_ram, DISPLAY_RAM_SEG, 0, 0, 1, REGISTERS_ZERO, 0
    grid_column str_column_shift, ONBOARD_RAM_SEG, 0, 0, 2, REGISTERS_MICRO, 0
shift_columns_end:

read_columns:
    matrix_column str_column_tram_8, DISPLAY_TEXT_SEG, 0, 0
    matrix_column str_column_b_8, DISPLAY_VRAM_SEG, 0, 0
    matrix_column str_column_tcr_1, DISPLAY_VRAM_SEG, GRCG_TDW | 0x0E, 0
    matrix_column str_column_tcr_4, DISPLAY_VRAM_SEG, GRCG_TDW, 0
    matrix_column str_column_cg, CG_WINDOW_SEG, 0, 0
    matrix_column str_column_a5000, 0xA500, 0, 0
    matrix_column str_column_open, OPEN_BUS_SEG, 0, 0
    matrix_column str_column_ram, DISPLAY_RAM_SEG, 0, 0
read_columns_end:

write_columns:
    matrix_column str_column_tram_8, DISPLAY_TEXT_SEG, 0, 0
    matrix_column str_column_b_8, DISPLAY_VRAM_SEG, 0, 0
    matrix_column str_column_tdw_1, DISPLAY_VRAM_SEG, GRCG_TDW | 0x0E, 0
    matrix_column str_column_tdw_4, DISPLAY_VRAM_SEG, GRCG_TDW, 0
    matrix_column str_column_rmw_1, DISPLAY_VRAM_SEG, GRCG_RMW | 0x0E, 0
    matrix_column str_column_rmw_4, DISPLAY_VRAM_SEG, GRCG_RMW, 0
    matrix_column str_column_cg, CG_WINDOW_SEG, 0, CELL_AX_FROM_MEMORY
    matrix_column str_column_ram, DISPLAY_RAM_SEG, 0, 0
write_columns_end:

region_columns:
    matrix_column str_column_attribute, DISPLAY_ATTRIBUTE_SEG, 0, 0
    matrix_column str_column_page_1, DISPLAY_VRAM_SEG, 0, CELL_PAGE1
    matrix_column str_column_e_8, VRAM_INTENSITY_SEG, 0, 0
region_columns_end:

egc_columns:
    grid_column str_column_egc_read, DISPLAY_VRAM_SEG, 0, 0, 0, REGISTERS_ZERO, egc_copy
    grid_column str_column_egc_bit13_clear, DISPLAY_VRAM_SEG, 0, 0, 0, REGISTERS_ZERO, egc_read_bit13_clear
    grid_column str_column_egc_bit13_set, DISPLAY_VRAM_SEG, 0, 0, 0, REGISTERS_ZERO, egc_read_bit13_set
    grid_column str_column_egc_cpu_1, DISPLAY_VRAM_SEG, 0, 0, 1, REGISTERS_ZERO, egc_cpu_1
    grid_column str_column_egc_cpu_4, DISPLAY_VRAM_SEG, 0, 0, 1, REGISTERS_ZERO, egc_cpu_4
    grid_column str_column_egc_pattern_4, DISPLAY_VRAM_SEG, 0, 0, 1, REGISTERS_ZERO, egc_pattern_4
    grid_column str_column_egc_rop_4, DISPLAY_VRAM_SEG, 0, 0, 1, REGISTERS_ZERO, egc_rop_4
    grid_column str_column_egc_copy, DISPLAY_VRAM_SEG, 0, 0, 2, REGISTERS_ZERO, egc_copy
egc_columns_end:

; EGC register sets: plane access, pattern source, operation and foreground
; color.
egc_copy:       dw EGC_ALL_PLANES, EGC_PATTERN_SOURCE, EGC_COPY, 0
egc_read_bit13_set: dw EGC_ALL_PLANES, EGC_FOREGROUND_SOURCE, EGC_READ_BIT13_SET, 0
egc_read_bit13_clear: dw EGC_ALL_PLANES, EGC_FOREGROUND_SOURCE, EGC_READ_BIT13_CLEAR, 0
egc_cpu_1:      dw EGC_PLANE_B, EGC_PATTERN_SOURCE, EGC_CPU_DATA, 0
egc_cpu_4:      dw EGC_ALL_PLANES, EGC_PATTERN_SOURCE, EGC_CPU_DATA, 0
egc_pattern_4:  dw EGC_ALL_PLANES, EGC_PATTERN_SOURCE, EGC_PATTERN, 0
egc_rop_4:      dw EGC_ALL_PLANES, EGC_FOREGROUND_SOURCE, EGC_ROP_COLOR, EGC_LINE_COLOR

addressing_columns:
    grid_column str_column_gap_0, ONBOARD_RAM_SEG, 0, 0, 0, REGISTERS_MICRO, 0
    grid_column str_column_gap_1, ONBOARD_RAM_SEG, 0, 0, 1, REGISTERS_MICRO, 0
    grid_column str_column_gap_2, ONBOARD_RAM_SEG, 0, 0, 2, REGISTERS_MICRO, 0
    grid_column str_column_gap_3, ONBOARD_RAM_SEG, 0, 0, 3, REGISTERS_MICRO, 0
    grid_column str_column_gap_4, ONBOARD_RAM_SEG, 0, 0, 4, REGISTERS_MICRO, 0
addressing_columns_end:

; Cross rows: label, DS, ES, GRCG mode, flags, the tests with 0, 4 and 8
; NOPs and the EGC registers, 0 for the EGC off.
%macro cross_row 7
    dw %1, %2, %3
    db %4, %5
    dw %6 %+ _0, %6 %+ _4, %6 %+ _8
    dw %7
%endmacro
cross_rows:
    cross_row str_cross_wt_rv, DISPLAY_VRAM_SEG, DISPLAY_TEXT_SEG, 0, 0, cross_wr, 0
    cross_row str_cross_wv_wt, DISPLAY_TEXT_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_ww, 0
    cross_row str_cross_wv_rcg, CG_WINDOW_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_wr, 0
    cross_row str_cross_tdw_rt, DISPLAY_TEXT_SEG, DISPLAY_VRAM_SEG, GRCG_TDW, 0, cross_wr, 0
    cross_row str_cross_egc_rt, DISPLAY_TEXT_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_wr, egc_cpu_4
    cross_row str_cross_wv_rram, DISPLAY_RAM_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_wr, 0
    cross_row str_cross_out_7c, DISPLAY_VRAM_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_out_7c, 0
    cross_row str_cross_out_4a0, DISPLAY_VRAM_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_out_4a0, egc_cpu_4
    cross_row str_cross_out_a6, DISPLAY_VRAM_SEG, DISPLAY_VRAM_SEG, 0, 0, cross_out_a6, 0
cross_rows_end:

egc_out_rows:
    cross_row str_egc_out_4a0, DISPLAY_VRAM_SEG, DISPLAY_VRAM_SEG, 0, 0, egc_out_4a0, egc_cpu_4
    cross_row str_egc_out_4ae, DISPLAY_VRAM_SEG, DISPLAY_VRAM_SEG, 0, 0, egc_out_4ae, egc_cpu_4
egc_out_rows_end:

; Refresh kinds: test entry and segment of DS and ES.
refresh_kinds:
    dw refresh_tests + 0 * TEST_ENTRY_SIZE, ONBOARD_RAM_SEG
    dw refresh_tests + 1 * TEST_ENTRY_SIZE, DISPLAY_RAM_SEG
    dw refresh_tests + 2 * TEST_ENTRY_SIZE, OPEN_BUS_SEG
    dw refresh_tests + 3 * TEST_ENTRY_SIZE, DISPLAY_VRAM_SEG
    dw refresh_tests + 4 * TEST_ENTRY_SIZE, DISPLAY_VRAM_SEG
    dw refresh_tests + 5 * TEST_ENTRY_SIZE, DISPLAY_TEXT_SEG
    dw refresh_tests + 6 * TEST_ENTRY_SIZE, ONBOARD_RAM_SEG
refresh_kinds_end:

; Interrupt windows: STI, the instruction, 0 to 4 NOPs, CLI.
%macro irq_window_row 2
%assign window_gap 0
%rep IRQ_GAPS
irq_window_%{1}_ %+ window_gap:
    sti
    db %2
    times window_gap nop
    cli
    ret
%assign window_gap window_gap + 1
%endrep
%endmacro
%macro irq_window_table 1
%assign window_gap 0
%rep IRQ_GAPS
    dw irq_window_%{1}_ %+ window_gap
%assign window_gap window_gap + 1
%endrep
%endmacro

    irq_window_row nop, {0x90}
    irq_window_row out_a6, {OUT_AL(GRAPHICS_DRAW_PAGE_PORT)}
    irq_window_row out_7c, {OUT_AL(GRCG_MODE_PORT)}
    irq_window_row vram, {DISP_W}
    irq_window_row out_4a0, {OUT_DX_AX}
    irq_window_row hlt, {0xF4}

irq_pending_windows:
    irq_window_table nop
    irq_window_table out_a6
    irq_window_table out_7c
    irq_window_table vram
    irq_window_table vram
    irq_window_table out_4a0
    irq_window_table hlt
irq_idle_windows:
    irq_window_table nop
    irq_window_table out_a6
    irq_window_table out_7c
    irq_window_table vram
    irq_window_table vram
    irq_window_table out_4a0
    irq_window_table nop
irq_labels:
    dw str_inta_nop, str_irq_out_a6, str_irq_out_7c, str_irq_vram
    dw str_irq_tdw, str_irq_out_4a0, str_irq_hlt
irq_needs:
    db 0, HW_PAGE1, HW_GRCG, 0, HW_GRCG, HW_EGC, 0
%if ($ - irq_needs) != IRQ_ROWS || (irq_needs - irq_labels) / 2 != IRQ_ROWS || (irq_idle_windows - irq_pending_windows) != IRQ_ROWS * IRQ_GAPS * 2
%error "IRQ_ROWS does not match the windows"
%endif

; Strings of the second part.
%define NL 0x0D, 0x0A

str_group:              db "Group", 0
str_empty:              db 0
str_column_tram_8:      db "  TRAM8", 0
str_column_b_8:         db "     B8", 0
str_column_cg:          db "  CG A4", 0
str_column_a5000:       db "  A5000", 0
str_column_tcr_1:       db "   TCR1", 0
str_column_tcr_4:       db "   TCR4", 0
str_column_tdw_1:       db "   TDW1", 0
str_column_tdw_4:       db "   TDW4", 0
str_column_rmw_1:       db "   RMW1", 0
str_column_rmw_4:       db "   RMW4", 0
str_column_open:        db "  C0000", 0
str_column_ram:         db "    RAM", 0
str_column_w_tram:      db " W TRAM", 0
str_column_r_tram:      db " R TRAM", 0
str_column_w_vram:      db " W VRAM", 0
str_column_r_vram:      db " R VRAM", 0
str_column_w_ram:       db "  W RAM", 0
str_column_r_ram:       db "  R RAM", 0
str_column_shift:       db "  2xSHL", 0
str_column_attribute:   db " A3000h", 0
str_column_page_1:      db " page 1", 0
str_column_e_8:         db "  E 8c", 0
str_column_egc_read:    db "      R", 0
str_column_egc_bit13_set: db "  b13=1", 0
str_column_egc_bit13_clear: db "  b13=0", 0
str_column_egc_cpu_1:   db "     W1", 0
str_column_egc_cpu_4:   db "     W4", 0
str_column_egc_pattern_4: db "   PAT4", 0
str_column_egc_rop_4:   db "   ROP4", 0
str_column_egc_copy:    db "   COPY", 0
str_column_gap_0:       db "     0N", 0
str_column_gap_1:       db "     1N", 0
str_column_gap_2:       db "     2N", 0
str_column_gap_3:       db "     3N", 0
str_column_gap_4:       db "     4N", 0

str_draw_mode_title:    db "Timing tests, graphics GDC drawing with SYNC F=0 (flash) and F=1 (flashless)", NL, 0
str_prxcrt:             db "054Ch=", 0
str_prxdupd:            db "h 054Dh=", 0
str_page1_check:        db "h, page 1 check:", 0
str_page1_word:         db " page 1=", 0
str_page0_word:         db " page 0=", 0
str_ok:                 db " ok", 0
str_not_present:        db " -", 0
str_failed:             db " FAILED", 0
str_draw_mode_skipped:  db "DIP SW 1-8 set, INT 18h AH=4Ah does nothing, F cells not measured", NL, 0
str_draw_mode_header:   db "Line           mean smallest  largest flag     mean smallest  largest flag", NL
                        db "  dots VSYNC+ D: mean clocks at D=0, 0.3, 0.6, 1.0, 1.5, 2.0 ms, displayed", NL, 0
str_draw_mode_flash:    db "INT 18h AH=4Ah CH=06h (F=0), blanked, then displayed:", NL, 0
str_draw_mode_flashless: db "INT 18h AH=4Ah CH=16h (F=1), blanked, then displayed:", NL, 0
str_gdc_dots:           db " dots", 0
str_vsync_dots:         db " VSYNC+", 0
str_gdc_timeout:        db "  timeout        -        -", 0
str_gdc_no_flag:        db "  no flag        -        -", 0

str_window_title:       db "Timing tests, GDC line from HBLANK rise + d clocks, 3 ms after VSYNC, displayed", NL
                        db "   d   1 dot smallest largest   4 dot      d   1 dot smallest largest   4 dot", NL, 0

str_gdc_timing_title:   db "Timing tests, graphics GDC, blanked unless displayed, CPU clocks, 8 runs", NL
                        db "Line       to flag  to idle  flag  CSRW+FIGS+FIGD no wait", NL, 0
str_queue_header:       db "Queue  blanked: 2 lines  1 line gaps   displayed: 2 lines  1 line", NL, 0
str_two_lines:          db "2x", 0
str_fifo_header:        db "FIFO drain bytes  CSRW blank  displayed  MASK blank  displayed", NL, 0
str_rdat_header:        db "RDAT          blanked displayed  missing bytes (displayed)", NL, 0
str_words:              db " words", 0

str_character_title:    db "Timing tests, GCHRD on page 1, blanked, CPU clocks, ZOOM/direction", NL
                        db "Character      0/0      0/2      1/0      1/2      3/0      3/2", NL, 0
str_char_8x8_00:        db "8x8 00h", 0
str_char_8x8_ff:        db "8x8 FFh", 0
str_char_8x8_55:        db "8x8 55h/AAh", 0
str_char_16x8_00:       db "16x8 00h", 0
str_char_16x8_ff:       db "16x8 FFh", 0
str_char_16x8_55:       db "16x8 55h/AAh", 0
str_char_8x16_00:       db "8x16 00h", 0
str_char_8x16_ff:       db "8x16 FFh", 0
str_char_8x16_55:       db "8x16 55h/AAh", 0
str_shape_header:       db "Figure on page 1  blanked displayed", NL, 0
str_rectangle_4x4:      db "Rectangle 4x4", 0
str_rectangle_16x8:     db "Rectangle 16x8", 0
str_rectangle_64x32:    db "Rectangle 64x32", 0
str_arc_8_0:            db "Arc r12 DC8 DM0", 0
str_arc_8_4:            db "Arc r12 DC8 DM4", 0
str_arc_32_0:           db "Arc r46 DC32 DM0", 0
str_arc_32_16:          db "Arc r46 DC32 DM16", 0

str_wdat_title:         db "Timing tests, WDAT w=word l=low h=high, MASK FFFFh, CPU clocks to idle,", NL
                        db "b=blanked d=displayed, replace complement clear set", NL
                        db "Type      b rep   b comp    b clr    b set    d rep   d comp    d clr    d set", NL, 0
str_wdat_w_1:           db "w 1", 0
str_wdat_w_16:          db "w 16", 0
str_wdat_w_64:          db "w 64", 0
str_wdat_w_256:         db "w 256", 0
str_wdat_l_1:           db "l 1", 0
str_wdat_l_16:          db "l 16", 0
str_wdat_l_64:          db "l 64", 0
str_wdat_l_256:         db "l 256", 0
str_wdat_h_1:           db "h 1", 0
str_wdat_h_16:          db "h 16", 0
str_wdat_h_64:          db "h 64", 0
str_wdat_h_256:         db "h 256", 0
str_grcg_gdc:           db "GRCG TDW, GDC line 64 on page 1, blank/disp:", 0
str_egc_gdc:            db "EGC ROP ACh color 5, GDC line 64 on page 1, blank/disp:", 0
str_plane_b:            db "Page 1 words B=", 0
str_plane_r:            db " R=", 0
str_plane_g:            db " G=", 0
str_plane_e:            db " E=", 0

str_lines_title:        db "Timing tests, GDC lines of 64 dots on page 1 by direction, blanked, CPU clocks", NL
                        db "Dir  dot0 rep dot8 rep dot0 comp dot0 clr dot0 set dot0 diag", NL, 0
str_text_gdc_header:    db "Text GDC line at A1000h, text displayed, then text blanked", NL, 0

str_frame_title:        db "Timing tests, graphics GDC frame and status, CPU clocks", NL, 0
str_frame_counts:       db "Frame PIT counts", 0
str_frame_lines:        db ", HBLANK rises per frame", 0
str_line_counts:        db "PIT counts of 256 HBLANK rises ", 0
str_line_samples:       db "REP INSB status samples per frame ", 0
str_line_clocks:        db ", clocks per line", 0
str_hblank_duty:        db "HBLANK percent", 0
str_hblank_high:        db ", high clocks (percent of the line)", 0
str_vsync_graphics:     db "VSYNC high clocks, graphics ", 0
str_vsync_text:         db ", text ", 0
str_int0a_hlt:          db "INT 0Ah entry minus a frame: HLT ", 0
str_int0a_busy:         db ", loop ", 0
str_rtc:                db "RTC 10 s in PIT counts ", 0
str_rtc_nominal:        db ", nominal ", 0
str_rtc_difference:     db ", ", 0
str_ppm:                db " ppm", 0
str_rtc_stuck:          db "the second did not change", 0
str_raster_title:       db "Display memory, graphics displayed, runs from VSYNC and 10 ms later", NL, 0

str_gaps_title:         db "Timing tests, accesses with NOP and INC CX gaps, W=MOV m,AX R=MOV DX,m, m=ES:0", NL, 0
str_shifts_title:       db "Timing tests, accesses with SHL BX,CL after each, CL=n, m=ES:0", NL, 0
str_shifts_more_title:  db "Timing tests, SHL BX,CL and INC CX gaps, m=ES:0", NL, 0
str_reads_title:        db "Timing tests, string reads from DS:0, TCR1 plane B, TCR4 all planes", NL, 0
str_writes_title:       db "Timing tests, string writes to ES:0, RAM>m reads SS:0, CG: gaiji 7621h", NL, 0
str_egc_title:          db "Timing tests, EGC, m=AFD00h, R/b13=REP LODS, W/PAT/ROP=REP STOS, COPY=OUT 4AEh", NL
                        db "and REP MOVS to +40h, R=copy, b13=4A4h bit 13, ROP=S&P|~S&D, 1=B 4=BRGE", NL, 0
str_egc_out_title:      db "Word OUT, W4 mode      0N     4N     8N", NL, 0
str_egc_out_4a0:        db "2x OUT 4A0h,AX", 0
str_egc_out_4ae:        db "2x OUT 4AEh,AX", 0
str_cross_title:        db "Timing tests, W(ES) then DS access, T=TRAM A1000h V=VRAM AFD00h", NL
                        db "Pair                 0N     4N     8N", NL, 0
str_cross_wt_rv:        db "W(T);R(V)", 0
str_cross_wv_wt:        db "W(V);W(T)", 0
str_cross_wv_rcg:       db "W(V);R(CG A4)", 0
str_cross_tdw_rt:       db "TDW(V);R(T)", 0
str_cross_egc_rt:       db "EGC W(V);R(T)", 0
str_cross_wv_rram:      db "W(V);R(RAM)", 0
str_cross_out_7c:       db "OUT 7Ch;W(V) 0/2/4N", 0
str_cross_out_4a0:      db "OUT 4A0h;W(V) 0/2/4N", 0
str_cross_out_a6:       db "OUT A6h;W(V) 0/2/4N", 0
str_regions_title:      db "Regions: attributes, VRAM page 1 AFD00h, E plane in 8-color mode", NL, 0

str_refresh_title:      db "Timing tests, single runs at random PIT phases, PIT reload 64000, CPU clocks:", NL
                        db "the smallest bin mean and the excess of every bin over it, bins from phase 0", NL, 0
str_refresh_minimum:    db "Kind      smallest", 0

str_irq_title:          db "Timing tests, IRQ0+ISR after the instruction and nN, minus no IRQ, reload 8000", NL
                        db "Instruction     0N      1N      2N      3N      4N", NL, 0
str_inta_nop:           db "NOP", 0
str_irq_out_a6:         db "OUT A6h", 0
str_irq_out_7c:         db "OUT 7Ch", 0
str_irq_vram:           db "W VRAM", 0
str_irq_tdw:            db "W TDW", 0
str_irq_out_4a0:        db "OUT 4A0h", 0
str_irq_hlt:            db "HLT", 0
str_inta_taken:         db "IRQ taken ", 0
str_irq_missing:        db ", not pending ", 0
str_ports_title:        db ". Port reads, no read side effect, OUT 64h", NL, 0
str_dropped_ports:      db "Not read: 22h 24h 26h 29h 73h 75h 79h 7Bh 7Dh 439h", NL, 0

str_addressing_title:   db "Timing tests, RAM through [SI], [SI+d8], [SI+d16] with nN after each, 2x", NL, 0
str_stack_title:        db "Odd stack, jumps, odd ports and odd strings in RAM", NL, 0

str_line_modes_title:   db "Timing tests, INT 18h AH=42h line modes, CPU clocks. The page restores", NL
                        db "400 lines (CH=C0h).", NL, 0
str_line_modes_header:  db "Cell                          boot  400 C0h 200L 80h 200U 40h", NL, 0
str_line_mode_blank_16: db "GDC line 16 blanked", 0
str_line_mode_blank_64: db "GDC line 64 blanked", 0
str_line_mode_blank_256: db "GDC line 256 blanked", 0
str_line_mode_blank_1024: db "GDC line 1024 blanked", 0
str_line_mode_display_16: db "GDC line 16 displayed", 0
str_line_mode_display_64: db "GDC line 64 displayed", 0
str_line_mode_display_256: db "GDC line 256 displayed", 0
str_line_mode_display_1024: db "GDC line 1024 displayed", 0
str_line_mode_frame:    db "Frame PIT counts", 0
str_line_mode_lines:    db "HBLANK rises per frame", 0
str_line_mode_line:     db "Clocks per line", 0
str_line_mode_duty:     db "HBLANK percent", 0
str_line_mode_hblank:   db "HBLANK high clocks", 0
str_line_mode_vsync:    db "VSYNC high clocks", 0
str_line_mode_raster_w_vsync: db "B8 2x W at VSYNC", 0
str_line_mode_raster_r_vsync: db "B8 2x R at VSYNC", 0
str_line_mode_raster_w_display: db "B8 2x W in display", 0
str_line_mode_raster_r_display: db "B8 2x R in display", 0

str_map_title:          db "GDC line from HBLANK rise + d clocks by line mode, 1 and 4 dots, CPU clocks", NL
                        db "    d   boot 1   boot 4    400 1    400 4   200L 1   200L 4   200U 1   200U 4", NL, 0
str_port_b:             db "Port 42h=", 0
str_e_plane:            db "h, E plane ", 0
str_yes:                db "yes", 0
str_no:                 db "no", 0
str_max_counts:         db ", largest cell run PIT counts ", 0
str_max_page:           db " on page ", 0
str_first_pages:        db "2 or 3", 0

; result_save_run - save the result pages as run n of the boot disk, then print
; the run number or the INT 1Bh status of a failed write.
result_save_run:
    push ds
    xor ax, ax
    mov ds, ax
    mov al, [BIOS_BOOT_DAUA_ADDR]
    pop ds
    mov [boot_daua], al

    ; Read the directory with a recalibrate before each retry. A read that
    ; fails every try skips the save. A directory without the magic starts
    ; at run 0.
    mov byte [result_tries], RESULT_READ_TRIES
.read_directory:
    mov ah, FDD_READ_DATA
    mov cl, RESULT_DIRECTORY_CYLINDER
    call result_directory_transfer
    jnc .directory_read
    dec byte [result_tries]
    jz .failed
    mov ah, FDD_RECALIBRATE
    mov al, [boot_daua]
    int 0x1B
    push cs
    pop es
    cld
    jmp .read_directory
.directory_read:
    mov si, result_magic
    mov di, result_directory
    mov cx, RESULT_MAGIC_LENGTH
    cld
    repe cmpsb
    jne .fresh_disk
    mov ax, [result_directory + RESULT_MAGIC_LENGTH]
    jmp .have_count
.fresh_disk:
    xor ax, ax
.have_count:
    inc ax
    mov [result_run], ax

    call result_capture_header

    ; Write the slot, one track of RESULT_TRACK_BYTES per call, head 0 and 1
    ; of each cylinder.
    mov ax, [result_run]
    dec ax
    xor dx, dx
    mov bx, RESULT_SLOTS
    div bx
    mov al, dl
    mov bl, RESULT_SLOT_CYLINDERS
    mul bl
    add al, RESULT_FIRST_CYLINDER
    mov [result_cylinder], al
    mov byte [result_head], 0
    mov word [result_track_buffer], result_buffer
    mov word [result_write_seg], RESULT_SEG
.write_track:
    mov bx, RESULT_TRACK_BYTES
    mov cl, [result_cylinder]
    mov dh, [result_head]
    mov bp, [result_track_buffer]
    call result_write
    jc .failed
    add word [result_track_buffer], RESULT_TRACK_BYTES
    inc byte [result_head]
    cmp byte [result_head], RESULT_HEADS
    jb .next_track
    mov byte [result_head], 0
    inc byte [result_cylinder]
.next_track:
    cmp word [result_track_buffer], result_buffer + RESULT_SLOT_BYTES
    jb .write_track

    ; Write the directory with the new run count.
    mov di, result_directory
    mov cx, SECTOR_SIZE
    xor al, al
    rep stosb
    mov si, result_magic
    mov di, result_directory
    mov cx, RESULT_MAGIC_LENGTH
    rep movsb
    mov ax, [result_run]
    mov [result_directory + RESULT_MAGIC_LENGTH], ax
    mov [result_write_seg], cs
    mov bx, SECTOR_SIZE
    mov cl, RESULT_DIRECTORY_CYLINDER
    xor dh, dh
    mov bp, result_directory
    call result_write
    jc .failed

    mov si, str_result_saved
    call print_string
    mov ax, 1
    push ax                         ; width
    xor ax, ax
    push ax                         ; value high
    push word [result_run]          ; value low
    call print_int32_field
    call print_newline
    ret

.failed:
    mov al, ah
    push ax
    mov si, str_result_failed
    call print_string
    pop ax
    call print_hex_byte
    mov al, 'h'
    call print_char
    call print_newline
    ret

; result_write - write BX bytes from result_write_seg:BP to cylinder CL, head
; DH, from sector 1 on. A failed write is tried again after a recalibrate, up
; to RESULT_WRITE_TRIES tries. Returns the carry flag and the status in AH.
result_write:
    mov byte [result_tries], RESULT_WRITE_TRIES
.try:
    push bx
    push cx
    push dx
    push bp
    mov es, [result_write_seg]
    mov ah, FDD_WRITE_DATA
    mov al, [boot_daua]
    mov ch, SECTOR_SIZE_CODE
    mov dl, 1
    int 0x1B
    pop bp
    pop dx
    pop cx
    pop bx
    push cs
    pop es
    cld
    jnc .done
    dec byte [result_tries]
    jz .failed
    mov ah, FDD_RECALIBRATE
    mov al, [boot_daua]
    int 0x1B
    jmp .try
.failed:
    stc
.done:
    ret

; result_directory_transfer - INT 1Bh command AH on the directory sector of
; cylinder CL, head 0, sector 1 with the buffer result_directory.
; Returns the carry flag and the status in AH.
result_directory_transfer:
    push cs
    pop es
    mov al, [boot_daua]
    mov bx, SECTOR_SIZE
    mov ch, SECTOR_SIZE_CODE
    xor dh, dh
    mov dl, 1
    mov bp, result_directory
    int 0x1B
    push cs
    pop es
    ret

; result_capture_first_page - clear result_buffer and copy the text screen to
; the Dhrystone page of the buffer.
result_capture_first_page:
    mov ax, RESULT_SEG
    mov es, ax
    cld
    mov di, result_buffer
    mov cx, RESULT_SLOT_BYTES
    xor al, al
    rep stosb
    mov di, result_buffer + RESULT_HEADER_BYTES + RESULT_DHRYSTONE_PAGE * RESULT_PAGE_BYTES
    call result_capture_page
    ret

; result_capture_header - write "NEETAN RUN nnnnn" and LF to the start of
; result_buffer.
result_capture_header:
    mov ax, RESULT_SEG
    mov es, ax
    cld
    mov si, result_run_prefix
    mov di, result_buffer
.prefix:
    lodsb
    or al, al
    jz .number
    stosb
    jmp .prefix
.number:
    ; Five decimal digits of the run number.
    add di, 5
    mov bx, di
    mov ax, [result_run]
    mov cx, 5
    mov si, 10
.digit:
    xor dx, dx
    div si
    add dl, '0'
    dec bx
    mov [es:bx], dl
    loop .digit
    mov al, 0x0A
    stosb
    ret

; result_capture_page - copy the 25 text rows as ASCII to RESULT_SEG:DI,
; each row followed by LF.
result_capture_page:
    mov ax, RESULT_SEG
    mov es, ax
    cld
    push ds
    mov ax, TEXT_VRAM_SEG
    mov ds, ax
    xor si, si
    mov dx, TEXT_ROWS
.row:
    mov cx, TEXT_COLS
.column:
    lodsw
    cmp al, 0x20
    jb .blank
    cmp al, 0x7E
    jbe .store
.blank:
    mov al, ' '
.store:
    stosb
    loop .column
    mov al, 0x0A
    stosb
    dec dx
    jnz .row
    pop ds
    ret

; save_results - save the run to the boot disk, then clear the graphics.
save_results:
    call result_save_run
    call graphics_clear
    ret

; graphics_clear - turn the GRCG off, zero the planes of graphics page 0 and
; blank the graphics display, so the text screen stays readable. Trashes AX,
; CX, DX, SI, DI.
graphics_clear:
    call display_ports_off
    call clear_planes
    mov al, GDC_BLANK
    call graphics_gdc_command
    ret

graphics_plane_segments:
    dw GRAPHICS_VRAM_SEG, VRAM_RED_PLANE_SEG, VRAM_GREEN_PLANE_SEG, VRAM_INTENSITY_PLANE_SEG
graphics_plane_segments_end:

part2_end:
%if part2_end - part2_start > PART2_MAX_BYTES
%error "the second part does not fit its disk area"
%endif
times ((part2_end - part2_start + SECTOR_SIZE - 1) / SECTOR_SIZE) * SECTOR_SIZE - ($ - $$) db 0

; BSS - declared via `absolute` so NASM does NOT emit zero bytes in the
; -f bin output and the labels resolve to addresses past the loaded code.
; (`section .bss vstart=...` does not work in -f bin: vstart leaves the
; displacements unchanged, so the BSS labels would alias back into .text.)

absolute PART1_BYTES

PointerGlob:             resw 1
NextPointerGlob:         resw 1
PointerGlob_storage:     resb REC_SIZE
NextPointerGlob_storage: resb REC_SIZE

Int1Glob:        resw 1
Int2Glob:        resw 1
Int3Glob:        resw 1
IntGlob:         resw 1
BoolGlob:        resb 1
Char1Glob:       resb 1
Char2Glob:       resb 1
CharIndex:       resb 1
EnumGlob:        resb 1
String1Glob:     resb 30
String2Glob:     resb 30
Array1Glob:      resw 50
Array2Glob:      resw 2500           ; 50 * 50

NumberOfRuns:    resd 1
BeginClock:      resd 1
EndClock:        resd 1
SumClocks:       resd 1
DhrystonesPerSecondTimes10: resd 1

div_num:         resd 1
div_num_high:    resw 1                 ; bits 32-47 of div_num
fixed_value:     resd 1
fixed_width:     resw 1
div_den:         resd 1
div_quot:        resd 1
div_rem:         resd 1

tick_count:      resd 1
benchmark_ticks_remaining: resw 1
benchmark_active: resb 1
benchmark_done:  resb 1

cursor_row:      resb 1
cursor_col:      resb 1

timing_routine:  resw 1
timing_prepare:  resw 1
timing_seg:      resw 1
timing_off:      resw 1
timing_long:     resw 1
timing_short:    resw 1
timing_rep:      resw 1
timing_sum:      resd 1
timing_far:      resd 1
pit_hz_div100:   resw 1
cpu_per_pit_x1000: resw 1
cell_width:      resw 1
cpu_entry:       resw 1
micro_length:    resw 1
micro_label_width: resw 1
micro_table_stop: resw 1
micro_columns:   resw 1
micro_column:    resw 1
micro_gap:       resw 1
micro_es:        resw 1
histogram_lfsr:  resw 1
histogram_index: resw 1
histogram_bins:  resw HISTOGRAM_BINS
histogram_samples: resw HISTOGRAM_SAMPLES
histogram_count: resw 1
timing_max_counts: resw 1
vsync_previous:  resw 1
alignb 2
micro_stack_data: resw 1                ; even word of 1 in SS for [BP+d8]

boot_daua:       resb 1
result_tries:    resb 1
result_cylinder: resb 1
result_head:     resb 1
result_track_buffer: resw 1
result_run:      resw 1
result_directory: resb SECTOR_SIZE
result_write_seg: resw 1
cell_flags:      resb 1
column_flags:    resb 1
saved_irq_mask:  resb 1
irq0_isr_entered: resb 1
port_b_value:    resb 1
hardware:        resb 1
use_status_samples: resb 1
gaiji_write:     resb 1
cell_grcg:       resb 1
charger_needs:   resb 1
boot_irq_mask:   resb 1
graphics_draw_timeout: resb 1
alignb 2
saved_int08_vector: resw 2
inta_hardware:   resw 1
inta_none:       resw 1
inta_taken:      resw 1
timed_window_routine:  resw 1
irq_call_ax:     resw 1
page_index:      resw 1
cell_egc:        resw 1
cell_ds:         resw 1
cell_es:         resw 1
cell_si:         resw 1
cell_di:         resw 1
cell_bx:         resw 1
cell_ax:         resw 1
cell_dx:         resw 1
test_stop:       resw 1
matrix_columns:  resw 1
matrix_columns_end: resw 1
current_label_width: resw 1
graphics_draw_dots:   resw 1
graphics_draw_rep:    resw 1
graphics_draw_sum:    resw 2
graphics_draw_minimum: resw 2
graphics_draw_maximum: resw 1
graphics_draw_seen:   resw 1
gaiji_glyphs:    resb 2 * GAIJI_GLYPH_BYTES
bss_end:
%if bss_end > PART2_ADDRESS
%error "the BSS reaches into the second part"
%endif

absolute PART2_BSS_ADDRESS

saved_prxcrt:    resb 1
saved_prxdupd:   resb 1
page1_ok:        resb 1
draw_mode:       resb 1
gdc_run_dot:     resb 1
gdc_run_mode:    resb 1
gdc_run_full_mask: resb 1
gdc_run_command: resb 1
gdc_run_flag_mode: resb 1
gdc_run_flag_time: resb 1
gdc_run_count_gaps: resb 1
display_on:      resb 1
gdc_run_timeout: resb 1
figs_bytes:      resb 1
int0a_mask:      resb 1
int0a_busy:      resb 1
int0a_new_mask:  resb 1
vsync_isr_entered: resb 1
negative_sign:   resb 1
rtc_second:      resb 1
alignb 2
figs_parameters: resb FIGS_FULL_BYTES + 1
cell_cx:         resw 1
max_page:        resw 1
page_start_max:  resw 1
cell_action:     resw 1
cell_value:      resw 2
matrix_column_size: resw 1
grid_stride:     resw 1
selected_gdc_status_port:      resw 1
selected_gdc_data_port:        resw 1
gdc_run_setup:   resw 1
gdc_run_sync:    resw 1
gdc_run_start:   resw 1
gdc_run_address: resw 1
gdc_run_dots:    resw 1
gdc_run_words:   resw 1
gdc_run_repeat:  resw 1
delay_counts:    resw 1
display_counts:  resw 1
chain_entry:     resw 1
pit_t0:          resw 1
gdc_run_t_flag:  resw 1
gdc_run_sum:     resw 2
gdc_run_flag_sum: resw 2
gdc_run_minimum:     resw 1
gdc_run_maximum:     resw 1
gdc_run_count:   resw 1
gdc_run_seen:    resw 1
gdc_run_gaps:    resw 1
gdc_run_reps:    resw 1
gdc_run_rep:     resw 1
pair_gaps:       resw 1
character_entry: resw 1
character_column: resw 1
page0_saved:     resw 1
page0_word:      resw 1
page1_word:      resw 1
graphics_cursor: resb GDC_CURSOR_BYTES + 1
text_cursor:     resb GDC_CURSOR_BYTES + 1
text_saved:      resw 2 * TEXT_SAVED_WORDS
frame_counts100: resw 2
frame_lines100:  resw 1
count_accumulator: resw 2
frame_rep:       resw 1
rtc_previous:    resw 1
line_counts:     resw 2
hblank_duty:     resw 1
hblank_high100:  resw 2
line_clocks100:  resw 2
int0a_frame100:  resw 2
sample_frame:    resw 1
sample_rises:    resw 1
sample_high:     resw 1
int0a_missed:    resw 1
int0a_ticked:    resw 1
vsync_status_port: resw 1
int0a_vector:    resw 2
int0a_runs:      resw 1
vsync_isr_time:  resw 1
int0a_ticks:     resw 1
rtc_edges:       resw 1
rtc_start:       resw 2
rtc_counts:      resw 2
rtc_nominal:     resw 2
rtc_mark_high:   resw 1
rtc_calendar:    resb CALENDAR_BYTES
refresh_period:  resw 1
refresh_bins:    resw 1
bin_sums:        resw 2 * REFRESH_MAX_BINS
bin_counts:      resw REFRESH_MAX_BINS
bin_means:       resw 2 * REFRESH_MAX_BINS
bin_minimum:     resw 2
irq_missing:     resw 1
irq_pending_window:      resw 1
irq_idle_window: resw 1
irq_call_window: resw 1
empty_vector:    resw 2
line_mode_column: resw 1
store_pointer:   resw 1
line_mode_values: resw 2 * LINE_MODE_COLUMNS * LINE_MODE_ROWS
map_values:      resw 2 * LINE_MODE_COLUMNS * 2 * MAP_ROWS
part2_bss_end:
%if part2_bss_end > PART2_BSS_LIMIT
%error "the BSS of the second part reaches the stack"
%endif
