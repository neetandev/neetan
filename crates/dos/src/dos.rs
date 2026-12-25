//! INT 21h function dispatcher (AH routing).

use common::warn;

use crate::{
    BufferedInputState, CpuAccess, DosState, DriveIo, FarPointer, MemoryAccess, NeetanDos,
    STANDARD_OUTPUT_HANDLE, SegmentRegister,
    console_line::{BACKSPACE, CARRIAGE_RETURN, LineKey, TAB},
    country, extended_error,
    filesystem::{self, fat_bpb::Bpb},
    guest_call::GuestStep,
    guest_character::GuestCharacterStep,
    layout, memory, process, set_iret_zf, tables,
    trace::{DosStdoutEvent, DosVectorEvent, route, source, suppression},
    version_gate,
};

/// Distance between two tab stops.
const TAB_WIDTH: u8 = 8;

/// Key code of SHIFT+HOME in the keyboard buffer.
const SHIFT_HOME_KEY_CODE: u8 = 0xAE;

/// First function of the OEM range of INT 21h.
const OEM_FUNCTION_FIRST: u8 = 0xF8;

/// Last function of the OEM range of INT 21h.
const OEM_FUNCTION_LAST: u8 = 0xFF;

/// Function that returns the extended error. It keeps the last error.
const EXTENDED_ERROR_FUNCTION: u8 = 0x59;

/// Size of the PSP area with the two FCBs and the command tail, from
/// `PSP:005Ch` to the end of the PSP.
const PSP_PARAMETER_AREA_SIZE: usize = 0x100 - tables::PSP_OFF_FCB1 as usize;

/// AX of a successful `AH=3Bh` on a DOS 3 kernel.
const CHANGE_DIRECTORY_AX: u16 = 0x0000;

/// AX of a successful `AH=47h` on a local drive.
const LOCAL_CURRENT_DIRECTORY_AX: u16 = 0x0100;

/// Last character I/O function. The functions `01h`-`0Ch` keep the locus of
/// the last error.
const LAST_CHARACTER_FUNCTION: u8 = 0x0C;

/// Returns true when the function `ah` starts with the locus of an unknown
/// place, like the MS-DOS dispatcher.
fn resets_error_locus(ah: u8) -> bool {
    !(1..=LAST_CHARACTER_FUNCTION).contains(&ah) && ah != EXTENDED_ERROR_FUNCTION
}

impl NeetanDos {
    /// Dispatches an INT 21h call based on the AH register.
    pub(crate) fn int21h(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        let indos_addr = self.state.indos_address();
        let indos = memory.read_byte(indos_addr);
        memory.write_byte(indos_addr, indos.wrapping_add(1));

        let ah = (cpu.ax() >> 8) as u8;
        self.state.handler_carry.set(None);
        if resets_error_locus(ah) {
            self.state
                .set_error_locus(memory, extended_error::LOCUS_UNKNOWN);
        }
        match version_gate::int21h_answer(&self.state.platform, cpu.ax()) {
            Some(answer) => self.state.answer_predated_function(cpu, memory, answer),
            None => self.dispatch_int21h_function(ah, cpu, memory, disk),
        }

        if ah != EXTENDED_ERROR_FUNCTION
            && !self.state.guest_requests.redispatch
            && self.state.handler_carry.get() == Some(true)
        {
            let code = cpu.ax() & 0x00FF;
            let extended_code = if self.state.critical_error_failed {
                crate::critical_error::ERROR_FAIL_ON_CRITICAL_ERROR
            } else {
                code
            };
            self.state.record_extended_error(memory, extended_code);
            cpu.set_ax(extended_error::function_error_code(
                self.state.platform.data_area.format(),
                ah,
                code,
            ));
        }

        let indos = memory.read_byte(indos_addr);
        memory.write_byte(indos_addr, indos.wrapping_sub(1));
    }

    /// Calls the handler of the INT 21h function `ah`.
    fn dispatch_int21h_function(
        &mut self,
        ah: u8,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        match ah {
            0x00 => {
                self.terminate_process(cpu, memory, 0, 0);
            }
            0x01 => self.int21h_01h_keyboard_input_with_echo(cpu, memory, disk),
            0x02 => self.int21h_02h_display_character(cpu, memory),
            0x06 => self.int21h_06h_direct_console_io(cpu, memory, disk),
            0x07 => self.int21h_07h_direct_char_input(cpu, memory, disk),
            0x08 => self.int21h_08h_char_input_no_echo(cpu, memory, disk),
            0x09 => self.int21h_09h_display_string(cpu, memory),
            0x0A => self.int21h_0ah_buffered_input(cpu, memory, disk),
            0x0B => self.int21h_0bh_check_keyboard_status(cpu, memory),
            0x0C => self.int21h_0ch_flush_and_invoke(cpu, memory, disk),
            0x0D => self.int21h_0dh_disk_reset(cpu, disk),
            0x0E => self.int21h_0eh_select_drive(cpu, memory),
            0x19 => self.int21h_19h_get_current_drive(cpu),
            0x1A => self.int21h_1ah_set_dta(cpu),
            0x1B => self.int21h_1bh_get_default_allocation(cpu, memory, disk),
            0x1C => self.int21h_1ch_get_allocation(cpu, memory, disk),
            0x1F => self.int21h_1fh_get_dpb_default(cpu, memory, disk),
            0x25 => self.int21h_25h_set_interrupt_vector(cpu, memory),
            0x29 => self.int21h_29h_parse_filename(cpu, memory),
            0x2A => self.int21h_2ah_get_date(cpu),
            0x2B => self.int21h_2bh_set_date(cpu),
            0x2C => self.int21h_2ch_get_time(cpu),
            0x2D => self.int21h_2dh_set_time(cpu),
            0x2E => self.int21h_2eh_set_verify(cpu),
            0x2F => self.int21h_2fh_get_dta(cpu),
            0x30 => self.int21h_30h_get_version(cpu),
            0x32 => self.int21h_32h_get_dpb(cpu, memory, disk),
            0x33 => self.int21h_33h_extended(cpu),
            0x34 => self.int21h_34h_get_indos(cpu),
            0x35 => self.int21h_35h_get_interrupt_vector(cpu, memory),
            0x36 => self.int21h_36h_get_free_disk_space(cpu, memory, disk),
            0x37 => self.int21h_37h_switch_char(cpu),
            0x38 => self.int21h_38h_get_country_info(cpu, memory),
            0x39 => self.int21h_39h_mkdir(cpu, memory, disk),
            0x3A => self.int21h_3ah_rmdir(cpu, memory, disk),
            0x3B => {
                self.int21h_3bh_chdir(cpu, memory, disk);
            }
            0x3C => {
                self.int21h_3ch_create_file(cpu, memory, disk);
            }
            0x3D => {
                self.int21h_3dh_open_file(cpu, memory, disk);
            }
            0x3E => {
                self.int21h_3eh_close_handle(cpu, memory, disk);
            }
            0x3F => {
                self.int21h_3fh_read(cpu, memory, disk);
            }
            0x40 => {
                self.int21h_40h_write(cpu, memory, disk);
            }
            0x41 => {
                self.int21h_41h_delete_file(cpu, memory, disk);
            }
            0x42 => {
                self.int21h_42h_lseek(cpu, memory);
            }
            0x43 => {
                self.int21h_43h_get_set_attributes(cpu, memory, disk);
            }
            0x44 => {
                self.int21h_44h_ioctl(cpu, memory, disk);
            }
            0x45 => self.int21h_45h_dup_handle(cpu, memory),
            0x47 => {
                self.int21h_47h_get_current_directory(cpu, memory);
            }
            0x48 => self.int21h_48h_allocate(cpu, memory),
            0x49 => self.int21h_49h_free(cpu, memory),
            0x4A => self.int21h_4ah_resize(cpu, memory),
            0x31 => self.int21h_31h_tsr(cpu, memory),
            0x4B => {
                self.int21h_4bh_exec(cpu, memory, disk);
            }
            0x4C => {
                self.int21h_4ch_terminate(cpu, memory);
            }
            0x4D => self.int21h_4dh_get_return_code(cpu),
            0x4E => {
                self.int21h_4eh_find_first(cpu, memory, disk);
            }
            0x4F => {
                self.int21h_4fh_find_next(cpu, memory, disk);
            }
            0x50 => self.int21h_50h_set_psp(cpu),
            0x51 => self.int21h_51h_get_psp(cpu),
            0x52 => self.int21h_52h_get_sysvars(cpu),
            0x53 => self.int21h_53h_create_dpb_from_bpb(cpu, memory),
            0x54 => self.int21h_54h_get_verify(cpu),
            0x55 => self.int21h_55h_create_child_psp(cpu, memory),
            0x56 => {
                self.int21h_56h_rename(cpu, memory, disk);
            }
            0x57 => self.int21h_57h_get_set_datetime(cpu, memory),
            0x58 => self.int21h_58h_allocation_strategy(cpu, memory),
            0x59 => self.int21h_59h_get_extended_error(cpu, memory),
            0x5D => self.int21h_5dh_server_call(cpu, memory),
            0x5E | 0x5F => {
                cpu.set_ax(0x0001);
                self.state.set_iret_carry(cpu, memory, true);
            }
            0x60 => self.int21h_60h_truename(cpu, memory),
            0x61 => cpu.set_ax(cpu.ax() & 0xFF00),
            0x62 => self.int21h_62h_get_psp(cpu),
            0x63 => self.int21h_63h_dbcs_support(cpu),
            0x64 => {}
            0x65 => self.int21h_65h_get_extended_country_info(cpu, memory),
            0x67 => self.int21h_67h_set_handle_count(cpu, memory),
            0x68 | 0x6A => self.int21h_68h_commit_file(cpu, memory),
            0x69 => self.int21h_69h_get_set_media_info(cpu, memory),
            0x6B => {
                cpu.set_ax(0x0001);
                self.state.set_iret_carry(cpu, memory, true);
            }
            0xDC => self.int21h_dch_netware_connection_number(cpu, memory),
            // OEM function range without an OEM handler. DOS answers it like
            // an invalid function with AL=00h.
            OEM_FUNCTION_FIRST..=OEM_FUNCTION_LAST => cpu.set_ax(cpu.ax() & 0xFF00),
            // Functions of MS-DOS 6.20 without an HLE handler.
            0x03..=0x05
            | 0x0F..=0x17
            | 0x21..=0x24
            | 0x26..=0x28
            | 0x46
            | 0x5A..=0x5C
            | 0x66
            | 0x6C => warn!("INT 21h AH={ah:#04X} is unimplemented"),
            // Undefined functions and the CP/M null functions 18h, 1Dh, 1Eh
            // and 20h. DOS answers them with AL=00h.
            _ => {
                warn!("INT 21h AH={ah:#04X} is undefined");
                cpu.set_ax(cpu.ax() & 0xFF00);
            }
        }
    }

    /// AH=02h: Display character.
    /// DL = character to display.
    /// Returns AL = last character output.
    fn int21h_02h_display_character(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let dl = (cpu.dx() & 0xFF) as u8;
        if self.stdout_trace_enabled() {
            let route = self.stdout_route(memory);
            self.record_stdout(
                memory,
                DosStdoutEvent {
                    source: source::INT21_02,
                    handle: None,
                    buffer_address: None,
                    requested_count: 1,
                    bytes: vec![dl],
                    route: route.symbol(),
                    suppression_reason: route.suppression_reason(),
                    int29_segment: 0,
                    int29_offset: 0,
                },
            );
        }
        self.write_stdout_kernel_byte(memory, dl);
        cpu.set_ax((cpu.ax() & 0xFF00) | dl as u16);
    }

    /// Writes one byte through the active output path of handle 1. A guest
    /// driver gets one write request for each byte.
    pub(crate) fn write_stdout_byte(&mut self, memory: &mut dyn MemoryAccess, byte: u8) {
        match self.stdout_route(memory) {
            StdoutRoute::Console => self.console_output().write_byte(memory, byte),
            StdoutRoute::Driver(device) => {
                self.state.guest_requests.steps.push(GuestStep::Character(
                    GuestCharacterStep::DeviceOutput { device, byte },
                ));
            }
            StdoutRoute::Nul | StdoutRoute::Redirected | StdoutRoute::Suppressed => {}
        }
    }

    /// Writes one byte of a DOS kernel output function through the active
    /// output path. The text VRAM console and a guest driver get a tab as
    /// spaces up to the next tab stop.
    pub(crate) fn write_stdout_kernel_byte(&mut self, memory: &mut dyn MemoryAccess, byte: u8) {
        let tab_spaces = if byte != TAB {
            None
        } else if let StdoutRoute::Driver(_) = self.stdout_route(memory) {
            Some(TAB_WIDTH - self.state.output_column % TAB_WIDTH)
        } else if self.console_device.is_text_vram() {
            Some(self.console.kernel_tab_spaces(memory))
        } else {
            None
        };
        self.state.output_column = column_behind(self.state.output_column, byte);
        match tab_spaces {
            Some(count) => {
                for _ in 0..count {
                    self.write_stdout_byte(memory, b' ');
                }
            }
            None => self.write_stdout_byte(memory, byte),
        }
    }

    pub(crate) fn stdout_trace_enabled(&self) -> bool {
        self.console.dos_trace.stdout_enabled.get()
    }

    /// Decides where the output of the character functions to handle 1 goes.
    pub(crate) fn stdout_route(&self, memory: &dyn MemoryAccess) -> StdoutRoute {
        self.state
            .character_device_route(memory, STANDARD_OUTPUT_HANDLE)
            .unwrap_or_else(|| console_route(memory))
    }

    /// Records a stdout routing event when the trace log is armed for it.
    ///
    /// The `int29_segment` and `int29_offset` fields of `event` are ignored and
    /// filled from the live INT 29h vector.
    pub(crate) fn record_stdout(&self, memory: &dyn MemoryAccess, event: DosStdoutEvent) {
        let (int29_segment, int29_offset) = int29_handler_vector(memory);
        self.console.dos_trace.push_stdout(DosStdoutEvent {
            int29_segment,
            int29_offset,
            ..event
        });
    }

    /// Records an INT 21h AH=40h stdout routing event with the requested
    /// count and the `written` bytes at the start of the buffer.
    pub(crate) fn record_stdout_write(
        &self,
        memory: &dyn MemoryAccess,
        handle: u16,
        buffer_address: u32,
        count: u32,
        written: u32,
        route: StdoutRoute,
    ) {
        let mut bytes = vec![0u8; written as usize];
        memory.read_block(buffer_address, &mut bytes);
        self.record_stdout(
            memory,
            DosStdoutEvent {
                source: source::INT21_40,
                handle: Some(handle),
                buffer_address: Some(buffer_address),
                requested_count: count,
                bytes,
                route: route.symbol(),
                suppression_reason: route.suppression_reason(),
                int29_segment: 0,
                int29_offset: 0,
            },
        );
    }

    /// Reads one key byte for INT 21h input functions.
    ///
    /// Extended keys (arrows, function keys) have ch=0x00 in the keyboard buffer.
    /// NEC DOS IO.SYS expands these into the programmed escape sequences from
    /// the function key map (INT DCh CL=0x0C/0x0D). This method queues the
    /// escape sequence bytes and returns them one at a time.
    ///
    /// Returns `Some(byte)` if a byte is available, `None` if the keyboard
    /// buffer is empty (and no pending bytes).
    pub(crate) fn read_input_byte(&mut self, memory: &mut dyn MemoryAccess) -> Option<u8> {
        if let Some(byte) = self.state.pending_key_bytes.pop_front() {
            return Some(byte);
        }
        let key = self.keyboard().read_key(memory)?;
        let ch = key.character;
        if let Some(scan) = key.scan_code
            && ch == 0x00
        {
            // Extended key: look up the escape sequence in the function key map.
            if let Some(seq) = self.lookup_fnkey_sequence(scan) {
                if seq.is_empty() {
                    // No mapping: return raw 0x00 + scan code (legacy fallback).
                    self.state.pending_key_bytes.push_back(scan);
                    return Some(0x00);
                }
                // Queue remaining bytes after the first one.
                for &b in &seq[1..] {
                    self.state.pending_key_bytes.push_back(b);
                }
                return Some(seq[0]);
            }
            // Unknown scan code: return raw 0x00 + scan code.
            self.state.pending_key_bytes.push_back(scan);
            return Some(0x00);
        }
        Some(ch)
    }

    /// Returns true if an input byte is ready (pending bytes or key in buffer).
    fn input_byte_available(&mut self, memory: &dyn MemoryAccess) -> bool {
        !self.state.pending_key_bytes.is_empty() || self.keyboard().key_available(memory)
    }

    /// Returns true when the keyboard backend reports the device state of
    /// this entry. A guest console needs a status call first.
    fn input_status_is_current(&mut self) -> bool {
        !self.state.pending_key_bytes.is_empty() || self.keyboard().status_is_current()
    }

    /// Reads one byte of the standard input: the next byte of a redirected
    /// file or a key byte. The end of the file and a read error give the end
    /// of file mark. Returns `None` while no key waits.
    fn read_standard_input_byte(
        &mut self,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) -> Option<u8> {
        let Some(sft_index) = self.standard_input_file(memory) else {
            return self.read_input_byte(memory);
        };
        let byte = self
            .read_sft_file(memory, disk, sft_index, 1)
            .ok()
            .and_then(|data| data.first().copied());
        Some(byte.unwrap_or(tables::END_OF_FILE_MARK))
    }

    /// Returns true if the standard input has a byte ready.
    fn standard_input_available(&mut self, memory: &dyn MemoryAccess) -> bool {
        match self.standard_input_file(memory) {
            Some(sft_index) => self.sft_file_has_data(memory, sft_index),
            None => self.input_byte_available(memory),
        }
    }

    /// Returns true when the status of the standard input needs no call of
    /// the console driver.
    fn standard_input_is_current(&mut self, memory: &dyn MemoryAccess) -> bool {
        self.standard_input_file(memory).is_some() || self.input_status_is_current()
    }

    /// Looks up the escape sequence for a hardware scan code in the function key map.
    /// Returns the sequence bytes (up to the first NUL), or None if not a mapped key.
    fn lookup_fnkey_sequence(&self, scan: u8) -> Option<Vec<u8>> {
        // Map hardware scan code to fn_key_map offset and slot size.
        // fn_key_map layout (specifier 0x0000):
        //   0-159:   F1-F10 (10 x 16 bytes), scan codes 0x62-0x6B
        //   160-319: Shift+F1-F10 (10 x 16 bytes) -- shifted versions, not mapped by scan
        //   320+:    editing keys (11 x 6 bytes):
        //     0=ROLL UP(0x36), 1=ROLL DOWN(0x37), 2=INS(0x38), 3=DEL(0x39),
        //     4=UP(0x3A), 5=LEFT(0x3B), 6=RIGHT(0x3C), 7=DOWN(0x3D),
        //     8=HOME(0x3E), 9=HELP(0x3F), 10=SHIFT+HOME(0xAE)
        let (offset, max_len) = match scan {
            0x62..=0x6B => {
                let idx = (scan - 0x62) as usize;
                (idx * 16, 15)
            }
            0x36..=0x3F => {
                let idx = (scan - 0x36) as usize;
                (320 + idx * 6, 5)
            }
            SHIFT_HOME_KEY_CODE => (320 + 10 * 6, 5),
            _ => return None,
        };

        let map = &self.state.fn_key_map;
        let mut seq = Vec::new();
        for i in 0..max_len {
            let b = map.get(offset + i).copied().unwrap_or(0);
            if b == 0 {
                break;
            }
            seq.push(b);
        }
        Some(seq)
    }

    /// AH=01h: Standard input with echo (blocking).
    /// Waits for a character, echoes it, returns AL = character.
    fn int21h_01h_keyboard_input_with_echo(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        self.int21h_01h_keyboard_input_with_echo_inner(cpu, memory, disk);
    }

    fn int21h_01h_keyboard_input_with_echo_inner(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) -> bool {
        match self.read_standard_input_byte(memory, disk) {
            Some(ch) => {
                self.echo_kernel_byte(memory, ch);
                cpu.set_ax((cpu.ax() & 0xFF00) | ch as u16);
                true
            }
            None => {
                self.wait_for_console_input(cpu, memory);
                false
            }
        }
    }

    /// AH=06h: Direct console I/O.
    /// DL = character to output (if DL != FFh).
    /// DL = FFh: input request (returns ZF=1 if no char, ZF=0 + AL=char if available).
    fn int21h_06h_direct_console_io(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        self.int21h_06h_direct_console_io_inner(cpu, memory, disk);
    }

    fn int21h_06h_direct_console_io_inner(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) -> bool {
        let dl = (cpu.dx() & 0xFF) as u8;
        if dl == 0xFF {
            let available = self.standard_input_available(memory);
            if !available && !self.standard_input_is_current(memory) {
                self.wait_for_console_input(cpu, memory);
                return false;
            }
            let input = if available {
                self.read_standard_input_byte(memory, disk)
            } else {
                None
            };
            match input {
                Some(ch) => {
                    cpu.set_ax((cpu.ax() & 0xFF00) | ch as u16);
                    set_iret_zf(cpu, memory, false);
                    true
                }
                None => {
                    cpu.set_ax(cpu.ax() & 0xFF00);
                    set_iret_zf(cpu, memory, true);
                    true
                }
            }
        } else {
            if self.stdout_trace_enabled() {
                let route = self.stdout_route(memory);
                self.record_stdout(
                    memory,
                    DosStdoutEvent {
                        source: source::INT21_06,
                        handle: None,
                        buffer_address: None,
                        requested_count: 1,
                        bytes: vec![dl],
                        route: route.symbol(),
                        suppression_reason: route.suppression_reason(),
                        int29_segment: 0,
                        int29_offset: 0,
                    },
                );
            }
            self.write_stdout_byte(memory, dl);
            cpu.set_ax((cpu.ax() & 0xFF00) | dl as u16);
            true
        }
    }

    /// AH=07h: Direct character input without echo (blocking, no Ctrl+C check).
    /// Waits for a character of the standard input, returns AL = character.
    fn int21h_07h_direct_char_input(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        self.int21h_07h_direct_char_input_inner(cpu, memory, disk);
    }

    fn int21h_07h_direct_char_input_inner(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) -> bool {
        match self.read_standard_input_byte(memory, disk) {
            Some(ch) => {
                cpu.set_ax((cpu.ax() & 0xFF00) | ch as u16);
                true
            }
            None => {
                self.wait_for_console_input(cpu, memory);
                false
            }
        }
    }

    /// AH=08h: Character input without echo (blocking, with Ctrl+C check).
    /// Waits for a character of the standard input, returns AL = character.
    fn int21h_08h_char_input_no_echo(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        self.int21h_08h_char_input_no_echo_inner(cpu, memory, disk);
    }

    fn int21h_08h_char_input_no_echo_inner(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) -> bool {
        match self.read_standard_input_byte(memory, disk) {
            Some(ch) => {
                cpu.set_ax((cpu.ax() & 0xFF00) | ch as u16);
                true
            }
            None => {
                self.wait_for_console_input(cpu, memory);
                false
            }
        }
    }

    /// AH=0Ah: Buffered standard input (blocking, with echo).
    /// DS:DX -> buffer: byte[0]=max chars, byte[1]=actual count, byte[2+]=data.
    fn int21h_0ah_buffered_input(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        self.int21h_0ah_buffered_input_inner(cpu, memory, disk);
    }

    fn int21h_0ah_buffered_input_inner(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) -> bool {
        if self.state.buffered_input.is_none() {
            let buffer_addr = cpu.linear_address(SegmentRegister::DS, cpu.dx());
            let max_chars = memory.read_byte(buffer_addr);
            if max_chars == 0 {
                return true;
            }
            self.state.buffered_input = Some(BufferedInputState {
                buffer_addr,
                max_chars,
                current_pos: 0,
            });
        }

        let ch = match self.read_standard_input_byte(memory, disk) {
            Some(ch) => ch,
            None => {
                self.wait_for_console_input(cpu, memory);
                return false;
            }
        };
        let Some(BufferedInputState {
            buffer_addr,
            max_chars,
            current_pos,
        }) = self.state.buffered_input.clone()
        else {
            return true;
        };
        let line_addr = buffer_addr + 2;
        let mut pos = current_pos;

        match LineKey::of(ch) {
            LineKey::Enter => {
                memory.write_byte(buffer_addr + 1, pos);
                memory.write_byte(line_addr + u32::from(pos), ch);
                self.console_output().write_byte(memory, ch);
                self.state.buffered_input = None;
                return true;
            }
            // The line feed behind the previous line of a redirected file.
            LineKey::LineFeed if pos == 0 && self.standard_input_file(memory).is_some() => {}
            LineKey::LineFeed => self.echo_new_line(memory),
            LineKey::Backspace => {
                if pos > 0 {
                    pos -= 1;
                    let erased = memory.read_byte(line_addr + u32::from(pos));
                    self.erase_line_byte(memory, erased);
                }
            }
            LineKey::EraseLine => {
                while pos > 0 {
                    pos -= 1;
                    let erased = memory.read_byte(line_addr + u32::from(pos));
                    self.erase_line_byte(memory, erased);
                }
            }
            LineKey::Drop => {}
            LineKey::Store(byte) => {
                if pos < max_chars.saturating_sub(1) {
                    memory.write_byte(line_addr + u32::from(pos), byte);
                    pos += 1;
                    self.echo_line_byte(memory, byte);
                }
            }
        }
        if let Some(state) = self.state.buffered_input.as_mut() {
            state.current_pos = pos;
        }
        self.wait_for_console_input(cpu, memory);
        false
    }

    /// AH=0Bh: Check standard input status (non-blocking).
    /// Returns AL = FFh if a character is available, 00h if not.
    fn int21h_0bh_check_keyboard_status(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let available = self.standard_input_available(memory);
        if !available && !self.standard_input_is_current(memory) {
            self.wait_for_console_input(cpu, memory);
            return;
        }
        let al: u8 = if available { 0xFF } else { 0x00 };
        cpu.set_ax((cpu.ax() & 0xFF00) | al as u16);
    }

    /// AH=0Ch: Flush input buffer and invoke input function.
    /// AL = function to invoke (01h, 06h, 07h, 08h, or 0Ah).
    fn int21h_0ch_flush_and_invoke(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        let input_function = match self.state.flush_input_function {
            Some(input_function) => input_function,
            None => {
                if self.standard_input_file(memory).is_none() {
                    self.keyboard().flush(memory);
                    self.state.pending_key_bytes.clear();
                }
                let input_function = (cpu.ax() & 0xFF) as u8;
                self.state.flush_input_function = Some(input_function);
                input_function
            }
        };

        let completed = match input_function {
            0x01 => self.int21h_01h_keyboard_input_with_echo_inner(cpu, memory, disk),
            0x06 => self.int21h_06h_direct_console_io_inner(cpu, memory, disk),
            0x07 => self.int21h_07h_direct_char_input_inner(cpu, memory, disk),
            0x08 => self.int21h_08h_char_input_no_echo_inner(cpu, memory, disk),
            0x0A => self.int21h_0ah_buffered_input_inner(cpu, memory, disk),
            _ => true,
        };

        if completed {
            self.state.flush_input_function = None;
        }
    }

    /// AH=09h: Display string.
    /// DS:DX = pointer to '$'-terminated string.
    /// Returns AL = 0x24 ('$').
    fn int21h_09h_display_string(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let start = cpu.linear_address(SegmentRegister::DS, cpu.dx());
        if self.stdout_trace_enabled() {
            let mut buffer = Vec::new();
            for addr in start..start + 0xFFFFu32 {
                let byte = memory.read_byte(addr);
                if byte == b'$' {
                    break;
                }
                buffer.push(byte);
            }
            let route = self.stdout_route(memory);
            self.record_stdout(
                memory,
                DosStdoutEvent {
                    source: source::INT21_09,
                    handle: None,
                    buffer_address: Some(start),
                    requested_count: buffer.len() as u32,
                    bytes: buffer,
                    route: route.symbol(),
                    suppression_reason: route.suppression_reason(),
                    int29_segment: 0,
                    int29_offset: 0,
                },
            );
        }
        for addr in start..start + 0xFFFFu32 {
            let byte = memory.read_byte(addr);
            if byte == b'$' {
                break;
            }
            self.write_stdout_kernel_byte(memory, byte);
        }
        cpu.set_ax((cpu.ax() & 0xFF00) | 0x24);
    }

    /// AH=0Eh: Select default drive.
    /// DL = new default drive (0=A, 1=B, ...).
    /// Returns AL = number of logical drives (LASTDRIVE).
    fn int21h_0eh_select_drive(&mut self, cpu: &mut dyn CpuAccess, memory: &dyn MemoryAccess) {
        self.state.current_drive = cpu.dx() as u8;
        let lastdrive =
            memory.read_byte(self.state.list_of_lists_address() + tables::SYSVARS_OFF_LASTDRIVE);
        cpu.set_ax((cpu.ax() & 0xFF00) | lastdrive as u16);
    }

    /// AH=19h: Get current default drive.
    /// Returns AL = current drive (0=A, 1=B, ...).
    fn int21h_19h_get_current_drive(&self, cpu: &mut dyn CpuAccess) {
        cpu.set_ax((cpu.ax() & 0xFF00) | self.state.current_drive as u16);
    }

    /// AH=1Ah: Set Disk Transfer Area address.
    /// DS:DX = new DTA address.
    fn int21h_1ah_set_dta(&mut self, cpu: &dyn CpuAccess) {
        self.state.dta_segment = cpu.ds();
        self.state.dta_offset = cpu.dx();
        self.state.dta_address = cpu.linear_address(SegmentRegister::DS, cpu.dx());
    }

    /// AH=25h: Set interrupt vector.
    /// AL = interrupt number, DS:DX = new handler address.
    fn int21h_25h_set_interrupt_vector(&self, cpu: &dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let vector = (cpu.ax() & 0xFF) as u32;
        let ivt_addr = vector * 4;
        memory.write_word(ivt_addr, cpu.dx());
        memory.write_word(ivt_addr + 2, cpu.ds());

        if self.console.dos_trace.vector_enabled.get() {
            let segment = cpu.ds();
            let offset = cpu.dx();
            self.console.dos_trace.push_vector(DosVectorEvent {
                vector: vector as u8,
                segment,
                offset,
                linear_address: (u32::from(segment) << 4).wrapping_add(u32::from(offset)),
            });
        }
    }

    /// AH=2Fh: Get DTA address.
    /// Returns ES:BX = current DTA address.
    fn int21h_2fh_get_dta(&self, cpu: &mut dyn CpuAccess) {
        cpu.set_es(self.state.dta_segment);
        cpu.set_bx(self.state.dta_offset);
    }

    /// AH=1Fh: Get DPB for the default drive (undocumented).
    /// Returns DS:BX = DPB pointer, AL=00h. AL=FFh if invalid drive.
    fn int21h_1fh_get_dpb_default(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        let drive_index = self.state.current_drive;
        self.state.refresh_drive_geometry(drive_index, memory, disk);
        self.get_dpb_for_drive(cpu, memory, drive_index);
    }

    /// AH=32h: Get DPB for specified drive (undocumented).
    /// DL = drive (0=default, 1=A, 2=B, ...).
    /// Returns DS:BX = DPB pointer, AL=00h. AL=FFh if invalid drive.
    fn int21h_32h_get_dpb(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        let dl = (cpu.dx() & 0xFF) as u8;
        let drive_index = if dl == 0 {
            self.state.current_drive
        } else {
            dl - 1
        };
        self.state.refresh_drive_geometry(drive_index, memory, disk);
        self.get_dpb_for_drive(cpu, memory, drive_index);
    }

    /// Returns the DPB of `drive_index` in DS:BX with AL=00h. AL=FFh reports an
    /// invalid drive and a PC-98 floppy drive without a readable volume.
    fn get_dpb_for_drive(
        &self,
        cpu: &mut dyn CpuAccess,
        memory: &dyn MemoryAccess,
        drive_index: u8,
    ) {
        if drive_index >= 26
            || (self.state.is_pc98_floppy(drive_index)
                && self.state.floppy_is_unmounted(drive_index))
        {
            cpu.set_ax((cpu.ax() & 0xFF00) | 0xFF);
            return;
        }

        let cds_addr = self.state.cds_entry_addr(drive_index, memory);
        let cds_flags = memory.read_word(cds_addr + tables::CDS_OFF_FLAGS);
        if cds_flags == 0 {
            cpu.set_ax((cpu.ax() & 0xFF00) | 0xFF);
            return;
        }

        let dpb_off = memory.read_word(cds_addr + tables::CDS_OFF_DPB_PTR);
        let dpb_seg = memory.read_word(cds_addr + tables::CDS_OFF_DPB_PTR + 2);
        cpu.set_ds(dpb_seg);
        cpu.set_bx(dpb_off);
        cpu.set_ax(cpu.ax() & 0xFF00);
    }

    /// AH=60h: Qualify/canonicalize filename (TRUENAME, undocumented).
    /// DS:SI = input ASCIIZ path, ES:DI = 128-byte output buffer.
    /// Returns CF=0 on success, CF=1 with AX=error on failure.
    fn int21h_60h_truename(&self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let input_addr = cpu.linear_address(SegmentRegister::DS, cpu.si());
        let output_addr = cpu.linear_address(SegmentRegister::ES, cpu.di());

        let mut path = Vec::new();
        for i in 0..128u32 {
            let byte = memory.read_byte(input_addr + i);
            if byte == 0 {
                break;
            }
            path.push(byte);
        }

        if path.is_empty() {
            cpu.set_ax(0x0003);
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        // Determine drive letter and whether the path is absolute.
        let (drive_letter, rest) = if path.len() >= 2 && path[1] == b':' {
            (path[0].to_ascii_uppercase(), &path[2..])
        } else {
            (b'A' + self.state.current_drive, &path[..])
        };

        if !drive_letter.is_ascii_uppercase() {
            cpu.set_ax(0x000F);
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        // Build the full path: if relative, prepend the CWD from the CDS.
        let mut full = Vec::with_capacity(128);
        full.push(drive_letter);
        full.push(b':');

        if rest.first() == Some(&b'\\') || rest.first() == Some(&b'/') {
            full.extend_from_slice(rest);
        } else {
            // Read the CWD from CDS for this drive.
            let cds_addr = self.state.cds_entry_addr(drive_letter - b'A', memory);

            let mut cwd = Vec::new();
            for i in 0..67u32 {
                let byte = memory.read_byte(cds_addr + tables::CDS_OFF_PATH + i);
                if byte == 0 {
                    break;
                }
                cwd.push(byte);
            }

            // CWD is like "A:\DIR" -- skip the "A:" prefix.
            let cwd_path = if cwd.len() >= 2 && cwd[1] == b':' {
                &cwd[2..]
            } else {
                &cwd[..]
            };

            full.extend_from_slice(cwd_path);
            if !full.ends_with(b"\\") {
                full.push(b'\\');
            }
            full.extend_from_slice(rest);
        }

        let normalized = normalize_path(&full);

        // Uppercase and write to output buffer.
        for (i, &byte) in normalized.iter().enumerate() {
            memory.write_byte(output_addr + i as u32, country::uppercase_char(byte));
        }
        memory.write_byte(output_addr + normalized.len() as u32, 0x00);

        self.state.set_iret_carry(cpu, memory, false);
    }

    /// AH=30h: Get DOS version number.
    /// Returns AL=major, AH=minor and BH=OEM number of the platform version.
    /// BL:CX is the user serial number, which is zero.
    fn int21h_30h_get_version(&self, cpu: &mut dyn CpuAccess) {
        let version = self.state.platform.version;
        cpu.set_ax(u16::from(version.minor) << 8 | u16::from(version.major));
        cpu.set_bx(u16::from(version.oem_number) << 8);
        cpu.set_cx(0x0000);
    }

    /// AH=33h: Extended functions.
    /// AL=00h: Get Ctrl-Break check state -> DL.
    /// AL=01h: Set Ctrl-Break check state <- DL.
    /// AL=02h: Swap Ctrl-Break flag: get old into DL, set new from DL.
    /// AL=03h/04h: Code page switching (reserved, returns AL=FFh).
    /// AL=05h: Get boot drive -> DL (1 = A:).
    /// AL=06h: Get true DOS version -> BL=major, BH=minor.
    fn int21h_33h_extended(&mut self, cpu: &mut dyn CpuAccess) {
        let al = (cpu.ax() & 0xFF) as u8;
        match al {
            0x00 => {
                cpu.set_dx((cpu.dx() & 0xFF00) | self.state.ctrl_break as u16);
            }
            0x01 => {
                self.state.ctrl_break = (cpu.dx() & 0x00FF) != 0;
            }
            0x02 => {
                let old = self.state.ctrl_break as u16;
                self.state.ctrl_break = (cpu.dx() & 0x00FF) != 0;
                cpu.set_dx((cpu.dx() & 0xFF00) | old);
            }
            0x03 | 0x04 => {
                cpu.set_ax((cpu.ax() & 0xFF00) | 0xFF);
            }
            0x05 => {
                cpu.set_dx((cpu.dx() & 0xFF00) | u16::from(self.state.boot_drive));
            }
            0x06 => {
                let version = self.state.platform.version;
                cpu.set_bx(u16::from(version.minor) << 8 | u16::from(version.major));
                cpu.set_dx(0x0000);
            }
            _ => {}
        }
    }

    /// AH=34h: Get address of InDOS flag.
    /// Returns ES:BX pointing to the InDOS byte.
    fn int21h_34h_get_indos(&self, cpu: &mut dyn CpuAccess) {
        cpu.set_es(self.state.dos_data_segment());
        cpu.set_bx(self.state.data_area().swappable_data_area.indos_offset());
    }

    /// AH=35h: Get interrupt vector.
    /// AL = interrupt number.
    /// Returns ES:BX = handler address.
    fn int21h_35h_get_interrupt_vector(&self, cpu: &mut dyn CpuAccess, memory: &dyn MemoryAccess) {
        let vector = (cpu.ax() & 0xFF) as u32;
        let ivt_addr = vector * 4;
        let offset = memory.read_word(ivt_addr);
        let segment = memory.read_word(ivt_addr + 2);
        cpu.set_es(segment);
        cpu.set_bx(offset);
    }

    /// AH=37h: Get/set switch character and availdev flag (undocumented).
    /// AL=00h: Get switch char -> DL, AL=0.
    /// AL=01h: Set switch char <- DL, AL=0.
    /// AL=02h: Get availdev flag -> DL=FFh (always true in DOS 3.0+), AL=0.
    /// AL=03h: Set availdev flag (ignored in DOS 3.0+), AL=0.
    fn int21h_37h_switch_char(&mut self, cpu: &mut dyn CpuAccess) {
        let al = (cpu.ax() & 0xFF) as u8;
        match al {
            0x00 => {
                cpu.set_dx((cpu.dx() & 0xFF00) | self.state.switch_char as u16);
                cpu.set_ax(cpu.ax() & 0xFF00);
            }
            0x01 => {
                self.state.switch_char = (cpu.dx() & 0xFF) as u8;
                cpu.set_ax(cpu.ax() & 0xFF00);
            }
            0x02 => {
                cpu.set_dx((cpu.dx() & 0xFF00) | 0xFF);
                cpu.set_ax(cpu.ax() & 0xFF00);
            }
            0x03 => {
                cpu.set_ax(cpu.ax() & 0xFF00);
            }
            _ => {
                cpu.set_ax((cpu.ax() & 0xFF00) | 0xFF);
            }
        }
    }

    /// AH=38h: Get country-dependent information.
    /// AL=00h: Get current country info. DS:DX = 34-byte buffer. BX = country code on return.
    fn int21h_38h_get_country_info(&self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let buffer_addr = cpu.linear_address(SegmentRegister::DS, cpu.dx());
        country::write_country_info(memory, buffer_addr);
        cpu.set_bx(country::COUNTRY_CODE);
        self.state.set_iret_carry(cpu, memory, false);
    }

    /// AH=3Bh: Change current directory (CHDIR).
    /// DS:DX = ASCIIZ pathname. On success a DOS 3 kernel returns AX
    /// `0000h`: it leaves AX `0003h` of its directory search and clears AL.
    /// Other kernels keep AX.
    fn int21h_3bh_chdir(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DriveIo,
    ) {
        let path_addr = cpu.linear_address(SegmentRegister::DS, cpu.dx());

        let mut path_bytes = Vec::new();
        for i in 0..80u32 {
            let byte = memory.read_byte(path_addr + i);
            if byte == 0 {
                break;
            }
            path_bytes.push(byte);
        }

        match filesystem::change_directory(&mut self.state, memory, disk, &path_bytes) {
            Ok(()) => {
                if self.state.is_dos3_kernel() {
                    cpu.set_ax(CHANGE_DIRECTORY_AX);
                }
                self.state.set_iret_carry(cpu, memory, false);
            }
            Err(error_code) => {
                cpu.set_ax(error_code);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=47h: Get current directory.
    /// DL = drive (0=default, 1=A, 2=B, ...).
    /// DS:SI = 64-byte buffer for path (without leading backslash).
    /// On success AL is `00h`. AH is `01h` on a local drive, the answer
    /// "unchanged" of the media check of the kernel. A network drive keeps
    /// AH.
    fn int21h_47h_get_current_directory(
        &self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let dl = (cpu.dx() & 0xFF) as u8;
        let drive_index = if dl == 0 {
            self.state.current_drive
        } else {
            dl - 1
        };

        if drive_index >= 26 {
            cpu.set_ax(0x000F); // invalid drive
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        let cds_addr = self.state.cds_entry_addr(drive_index, memory);
        let cds_flags = memory.read_word(cds_addr + tables::CDS_OFF_FLAGS);
        if cds_flags == 0 {
            cpu.set_ax(0x000F);
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        // Read CDS path
        let mut path = Vec::new();
        for i in 0..67u32 {
            let byte = memory.read_byte(cds_addr + tables::CDS_OFF_PATH + i);
            if byte == 0 {
                break;
            }
            path.push(byte);
        }

        // Copy everything after "X:\" to the buffer
        let buffer_addr = cpu.linear_address(SegmentRegister::DS, cpu.si());
        let skip = if path.len() >= 3 && path[1] == b':' && path[2] == b'\\' {
            3
        } else if path.len() >= 2 && path[1] == b':' {
            2
        } else {
            0
        };

        let remaining = &path[skip..];
        for (i, &byte) in remaining.iter().enumerate() {
            memory.write_byte(buffer_addr + i as u32, byte);
        }
        memory.write_byte(buffer_addr + remaining.len() as u32, 0x00);

        if cds_flags & tables::CDS_FLAG_NETWORK == 0 {
            cpu.set_ax(LOCAL_CURRENT_DIRECTORY_AX);
        } else {
            cpu.set_ax(cpu.ax() & 0xFF00);
        }
        self.state.set_iret_carry(cpu, memory, false);
    }

    /// AH=48h: Allocate memory block.
    /// BX = number of paragraphs requested.
    /// Success: CF=0, AX = segment of allocated block.
    /// Failure: CF=1, AX = 8 (insufficient memory), BX = largest available.
    fn int21h_48h_allocate(&mut self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let paragraphs = cpu.bx();
        // UMB is considered for allocation only when DOS has been told to
        // link UMB (INT 21h AX=5803h) and the memory manager has a UMB
        // region. Strategy flags +0x40/+0x80 drive the actual preference.
        let chains = self.state.linked_mcb_chains(memory);
        match memory::allocate_dos(
            memory,
            chains,
            paragraphs,
            self.state.current_psp,
            self.state.allocation_strategy,
        ) {
            Ok(segment) => {
                cpu.set_ax(segment);
                self.state.set_iret_carry(cpu, memory, false);
            }
            Err((error_code, largest)) => {
                cpu.set_ax(error_code as u16);
                cpu.set_bx(largest);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=49h: Free memory block.
    /// ES = segment of block to free.
    /// Success: CF=0.
    /// Failure: CF=1, AX = error code.
    fn int21h_49h_free(&self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let data_segment = cpu.es();
        let chains = self.state.linked_mcb_chains(memory);
        match memory::free_dos(memory, chains, data_segment) {
            Ok(()) => {
                self.state.set_iret_carry(cpu, memory, false);
            }
            Err(error_code) => {
                cpu.set_ax(error_code as u16);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=4Ah: Resize memory block (SETBLOCK).
    /// ES = segment of block, BX = new size in paragraphs.
    /// Success: CF=0.
    /// Failure: CF=1, AX = error code, BX = max available paragraphs.
    fn int21h_4ah_resize(&self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let data_segment = cpu.es();
        let new_paragraphs = cpu.bx();
        let chains = self.state.linked_mcb_chains(memory);
        match memory::resize_dos(memory, chains, data_segment, new_paragraphs) {
            Ok(()) => {
                self.state.set_iret_carry(cpu, memory, false);
            }
            Err((error_code, max_available)) => {
                cpu.set_ax(error_code as u16);
                cpu.set_bx(max_available);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=31h: Terminate and Stay Resident.
    /// AL = return code, DX = paragraphs to keep resident.
    fn int21h_31h_tsr(&mut self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let return_code = (cpu.ax() & 0xFF) as u8;
        let keep_paragraphs = cpu.dx();
        self.terminate_process_tsr(cpu, memory, return_code, keep_paragraphs);
    }

    /// AH=4Ch: Terminate process with return code.
    /// AL = return code.
    fn int21h_4ch_terminate(&mut self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let return_code = (cpu.ax() & 0xFF) as u8;
        self.terminate_process(cpu, memory, return_code, 0);
    }

    /// AH=4Dh: Get return code of child process.
    /// Returns AL = exit code, AH = termination type (0-3).
    fn int21h_4dh_get_return_code(&mut self, cpu: &mut dyn CpuAccess) {
        cpu.set_ax(
            (self.state.last_termination_type as u16) << 8 | self.state.last_return_code as u16,
        );
        // Clear after reading (one-shot)
        self.state.last_return_code = 0;
        self.state.last_termination_type = 0;
    }

    /// AH=50h: Set current PSP address (undocumented).
    /// BX = new PSP segment.
    fn int21h_50h_set_psp(&mut self, cpu: &dyn CpuAccess) {
        self.state.current_psp = cpu.bx();
    }

    /// AH=51h: Get current PSP address (undocumented).
    /// Returns BX = segment of current PSP.
    fn int21h_51h_get_psp(&self, cpu: &mut dyn CpuAccess) {
        cpu.set_bx(self.state.current_psp);
    }

    /// AH=52h: Get List of Lists (SYSVARS pointer).
    /// Returns ES:BX pointing to SYSVARS at the place of the data area.
    /// The PC-98 6.20 data area returns a pointer one paragraph lower with a
    /// non-zero offset, so that programs can read the first-MCB pointer at
    /// SYSVARS-2 via ES:[BX-2] without underflowing BX.
    fn int21h_52h_get_sysvars(&self, cpu: &mut dyn CpuAccess) {
        let (segment, offset) = self
            .state
            .data_area()
            .list_of_lists
            .returned_pointer(self.state.dos_data_segment());
        cpu.set_es(segment);
        cpu.set_bx(offset);
    }

    /// AH=53h: Translate a BIOS Parameter Block (DS:SI) into a Drive
    /// Parameter Block (ES:BP) of the structure format.
    fn int21h_53h_create_dpb_from_bpb(
        &self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let bpb_addr = cpu.linear_address(SegmentRegister::DS, cpu.si());
        let dpb_addr = cpu.linear_address(SegmentRegister::ES, cpu.bp());

        let bytes_per_sector = memory.read_word(bpb_addr);
        let sectors_per_cluster = memory.read_byte(bpb_addr + 0x02);
        let reserved_sectors = memory.read_word(bpb_addr + 0x03);
        let num_fats = memory.read_byte(bpb_addr + 0x05);
        let root_entries = memory.read_word(bpb_addr + 0x06);
        let total_sectors_16 = memory.read_word(bpb_addr + 0x08);
        let media_descriptor = memory.read_byte(bpb_addr + 0x0A);
        let sectors_per_fat = memory.read_word(bpb_addr + 0x0B);
        let total_sectors_32 = read_dword(memory, bpb_addr + 0x15);
        let total_sectors = if total_sectors_16 != 0 {
            total_sectors_16 as u32
        } else {
            total_sectors_32
        };

        if bytes_per_sector == 0
            || sectors_per_cluster == 0
            || !sectors_per_cluster.is_power_of_two()
            || num_fats == 0
            || sectors_per_fat == 0
            || total_sectors == 0
        {
            cpu.set_ax(0x0001);
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        let bpb = Bpb {
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sectors,
            num_fats,
            root_entry_count: root_entries,
            total_sectors_16,
            media_descriptor,
            sectors_per_fat,
            total_sectors_32,
        };
        let structures = self.state.structures();
        layout::DpbGeometry::from_bpb(&bpb).write(memory, dpb_addr, structures);
        // Real DOS leaves the access flag untouched. AH=53h fills the fields
        // of the BPB and resets the free cluster bookkeeping.
        let dpb_layout = &structures.drive_parameter_block;
        memory.write_word(dpb_addr + dpb_layout.free_search_cluster, 0x0000);
        memory.write_word(dpb_addr + dpb_layout.free_cluster_count, 0xFFFF);
        self.state.set_iret_carry(cpu, memory, false);
    }

    /// AH=58h: Get/set memory allocation strategy / UMB link.
    /// AL=00h: Get -> AX = strategy (0=first fit, 1=best fit, 2=last fit,
    ///         +0x40 high-first-then-low, +0x80 high-only).
    /// AL=01h: Set <- BX = strategy.
    /// AL=02h: Get -> AX = UMB link state (0 = not linked, 1 = linked).
    /// AL=03h: Set <- BX = UMB link state.
    fn int21h_58h_allocation_strategy(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let al = (cpu.ax() & 0xFF) as u8;
        match al {
            0x00 => {
                cpu.set_ax(self.state.allocation_strategy);
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x01 => {
                // Valid strategies: low nibble 0..=2 (first/best/last fit),
                // high byte 0x00 (low-only), 0x40 (high-first-then-low), or
                // 0x80 (high-only). Anything else is rejected with
                // AX=01h/CF=1 per INT 21h convention.
                let strategy = cpu.bx();
                if matches!(
                    strategy,
                    0x00 | 0x01 | 0x02 | 0x40 | 0x41 | 0x42 | 0x80 | 0x81 | 0x82
                ) {
                    self.state.allocation_strategy = strategy;
                    self.state.set_iret_carry(cpu, memory, false);
                } else {
                    cpu.set_ax(0x0001);
                    self.state.set_iret_carry(cpu, memory, true);
                }
            }
            0x02 => {
                // Returns the link state in AL, preserving the AH=58h
                // function code in AH (real DOS leaves AH untouched).
                cpu.set_ax((cpu.ax() & 0xFF00) | u16::from(self.state.umb_link));
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x03 => {
                let link_state = cpu.bx();
                if link_state > 1 {
                    cpu.set_ax(0x0001);
                    self.state.set_iret_carry(cpu, memory, true);
                    return;
                }

                // Only accept the UMB link request if UMB is actually
                // available (memory manager initialized and UMB enabled).
                if let Some(umb_first) = self.state.umb_first_mcb_segment() {
                    let chains = self.state.mcb_chains(memory, Some(umb_first));
                    let linked = link_state != 0;
                    match memory::set_dos_umb_link_state(memory, chains, linked) {
                        Ok(()) => {
                            self.state.umb_link = linked;
                            self.state.set_iret_carry(cpu, memory, false);
                        }
                        Err(error_code) => {
                            cpu.set_ax(error_code as u16);
                            self.state.set_iret_carry(cpu, memory, true);
                        }
                    }
                } else {
                    self.state.umb_link = false;
                    self.state.set_iret_carry(cpu, memory, false);
                }
            }
            _ => {
                cpu.set_ax(0x0001); // invalid function
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=62h: Get PSP address.
    /// Returns BX = segment of current PSP.
    fn int21h_62h_get_psp(&self, cpu: &mut dyn CpuAccess) {
        cpu.set_bx(self.state.current_psp);
    }

    /// AH=63h: DBCS support functions (undocumented).
    /// AL=00h: Get DBCS lead byte table -> DS:SI.
    /// AL=01h: Set interim console flag <- DL.
    /// AL=02h: Get interim console flag -> DL.
    fn int21h_63h_dbcs_support(&mut self, cpu: &mut dyn CpuAccess) {
        let al = (cpu.ax() & 0xFF) as u8;
        match al {
            0x00 => {
                let segment = (self.state.dbcs_table_addr >> 4) as u16;
                let offset = (self.state.dbcs_table_addr & 0x0F) as u16;
                cpu.set_ds(segment);
                cpu.set_si(offset);
            }
            0x01 => {
                self.state.interim_console_flag = (cpu.dx() & 0xFF) as u8;
            }
            0x02 => {
                cpu.set_dx((cpu.dx() & 0xFF00) | self.state.interim_console_flag as u16);
            }
            _ => {}
        }
    }

    /// AH=65h: Get extended country information and uppercase functions.
    /// AL=01h: Get extended country info.
    /// AL=03h: Get country lowercase table pointer.
    /// AL=05h: Get country filename character table pointer.
    /// AL=07h: Get DBCS table info.
    /// AL=20h/A0h: Uppercase character in DL.
    /// AL=21h/A1h: Uppercase counted string at DS:DX, length CX.
    /// AL=22h/A2h: Uppercase ASCIIZ string at DS:DX.
    /// AL=23h/A3h: Yes/no character check for DL.
    fn int21h_65h_get_extended_country_info(
        &self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let al = (cpu.ax() & 0xFF) as u8;

        match al {
            0x20 | 0xA0 => {
                let ch = (cpu.dx() & 0xFF) as u8;
                cpu.set_dx((cpu.dx() & 0xFF00) | country::uppercase_char(ch) as u16);
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x21 | 0xA1 => {
                let addr = cpu.linear_address(SegmentRegister::DS, cpu.dx());
                let len = cpu.cx() as u32;
                for i in 0..len {
                    let ch = memory.read_byte(addr + i);
                    memory.write_byte(addr + i, country::uppercase_char(ch));
                }
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x22 | 0xA2 => {
                let addr = cpu.linear_address(SegmentRegister::DS, cpu.dx());
                for i in 0..256u32 {
                    let ch = memory.read_byte(addr + i);
                    if ch == 0 {
                        break;
                    }
                    memory.write_byte(addr + i, country::uppercase_char(ch));
                }
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x23 | 0xA3 => {
                let ch = (cpu.dx() & 0xFF) as u8;
                if country::is_yesno_char(ch) {
                    cpu.set_ax(0x0000);
                } else {
                    cpu.set_ax(0x0002);
                }
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x01 | 0x03 | 0x05 | 0x07 => {
                let buffer_addr = cpu.linear_address(SegmentRegister::ES, cpu.di());
                let max_bytes = cpu.cx();

                let written = match al {
                    0x01 => country::write_extended_country_info(memory, buffer_addr, max_bytes),
                    0x03 => country::write_extended_lowercase_info(
                        memory,
                        buffer_addr,
                        max_bytes,
                        self.state.dbcs_table_addr,
                    ),
                    0x05 => country::write_extended_filename_char_info(
                        memory,
                        buffer_addr,
                        max_bytes,
                        self.state.dbcs_table_addr,
                    ),
                    0x07 => country::write_extended_dbcs_info(memory, buffer_addr, max_bytes),
                    _ => unreachable!(),
                };

                if written > 0 {
                    cpu.set_cx(written);
                    self.state.set_iret_carry(cpu, memory, false);
                } else {
                    cpu.set_ax(0x0001);
                    self.state.set_iret_carry(cpu, memory, true);
                }
            }
            _ => {
                cpu.set_ax(0x0001);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=55h: Create child PSP.
    /// DX = segment of the new PSP, SI = memory top for PSP:0002h.
    ///
    /// The new PSP takes the terminate, break and critical error vectors
    /// from the interrupt table, inherits the handles of the current PSP and
    /// copies its FCBs and command tail. Its parent is the current PSP. The
    /// new PSP becomes the current PSP.
    fn int21h_55h_create_child_psp(&mut self, cpu: &dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let child_psp = cpu.dx();
        let parent_psp = self.state.current_psp;
        let parent_base = u32::from(parent_psp) << 4;
        let parent_env = memory.read_word(parent_base + tables::PSP_OFF_ENV_SEG);
        process::write_psp(memory, child_psp, parent_psp, parent_env, cpu.si());
        process::inherit_parent_handles(memory, child_psp, parent_psp, &self.state);
        let child_base = u32::from(child_psp) << 4;
        let mut parameters = [0u8; PSP_PARAMETER_AREA_SIZE];
        memory.read_block(parent_base + tables::PSP_OFF_FCB1, &mut parameters);
        memory.write_block(child_base + tables::PSP_OFF_FCB1, &parameters);
        self.state.current_psp = child_psp;
    }

    /// AH=67h: Set handle count.
    /// BX = requested number of handles for the current process.
    fn int21h_67h_set_handle_count(
        &mut self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let requested = cpu.bx();
        if requested > u8::MAX as u16 + 1 {
            cpu.set_ax(0x0004);
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        let psp_base = (self.state.current_psp as u32) << 4;
        let (old_table_addr, current_size) = self.state.handle_table_info(memory);
        if requested <= current_size {
            self.state.set_iret_carry(cpu, memory, false);
            return;
        }

        let paragraphs = requested.div_ceil(16);
        let chains = self.state.linked_mcb_chains(memory);

        let new_segment = match memory::allocate_dos(
            memory,
            chains,
            paragraphs,
            self.state.current_psp,
            self.state.allocation_strategy,
        ) {
            Ok(segment) => segment,
            Err((error_code, largest)) => {
                cpu.set_ax(error_code as u16);
                cpu.set_bx(largest);
                self.state.set_iret_carry(cpu, memory, true);
                return;
            }
        };

        let new_table_addr = (new_segment as u32) << 4;
        for i in 0..requested as u32 {
            memory.write_byte(new_table_addr + i, 0xFF);
        }
        for i in 0..current_size as u32 {
            let handle = memory.read_byte(old_table_addr + i);
            memory.write_byte(new_table_addr + i, handle);
        }

        let old_offset = memory.read_word(psp_base + tables::PSP_OFF_HANDLE_PTR);
        let old_segment = memory.read_word(psp_base + tables::PSP_OFF_HANDLE_PTR + 2);
        memory.write_word(psp_base + tables::PSP_OFF_HANDLE_SIZE, requested);
        tables::write_far_ptr(
            memory,
            psp_base + tables::PSP_OFF_HANDLE_PTR,
            new_segment,
            0x0000,
        );

        if old_segment != self.state.current_psp || old_offset != tables::PSP_OFF_JFT as u16 {
            let _ = memory::free_dos(memory, chains, old_segment);
        }

        self.state.set_iret_carry(cpu, memory, false);
    }

    /// AH=68h / AH=6Ah: Commit (flush) file.
    /// BX = file handle. HLE does not buffer, so just validate and return CF=0.
    fn int21h_68h_commit_file(&self, cpu: &mut dyn CpuAccess, memory: &mut dyn MemoryAccess) {
        let handle = cpu.bx();
        match self.state.handle_to_sft_index(handle, memory) {
            Ok(_) => self.state.set_iret_carry(cpu, memory, false),
            Err(err) => {
                cpu.set_ax(err);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=69h: Get/set media info (volume serial number).
    /// AL=00h: Get. BL = drive (0=default). DS:DX = 25-byte buffer.
    /// AL=01h: Set (ignored for our HLE implementation).
    fn int21h_69h_get_set_media_info(
        &self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        let al = (cpu.ax() & 0xFF) as u8;
        let bl = (cpu.bx() & 0xFF) as u8;
        let drive_index = if bl == 0 {
            self.state.current_drive
        } else {
            bl - 1
        };

        if drive_index >= 26 {
            cpu.set_ax(0x000F);
            self.state.set_iret_carry(cpu, memory, true);
            return;
        }

        match al {
            0x00 => {
                let buffer_addr = cpu.linear_address(SegmentRegister::DS, cpu.dx());
                // Info level: 0
                memory.write_word(buffer_addr, 0x0000);
                // Serial number (synthetic from drive index).
                memory.write_word(buffer_addr + 2, 0x1234);
                memory.write_word(buffer_addr + 4, 0x5678 + drive_index as u16);
                // Volume label (11 bytes, space-padded).
                memory.write_block(buffer_addr + 6, b"NO NAME    ");
                // File system type (8 bytes).
                memory.write_block(buffer_addr + 17, b"FAT12   ");
                self.state.set_iret_carry(cpu, memory, false);
            }
            0x01 => {
                self.state.set_iret_carry(cpu, memory, false);
            }
            _ => {
                cpu.set_ax(0x0001);
                self.state.set_iret_carry(cpu, memory, true);
            }
        }
    }

    /// AH=2Ah: Get system date.
    /// Returns CX=year, DH=month, DL=day, AL=day-of-week.
    fn int21h_2ah_get_date(&mut self, cpu: &mut dyn CpuAccess) {
        let Some(now) = self.state.dos_clock() else {
            return;
        };
        cpu.set_cx(now.year);
        cpu.set_dx(u16::from(now.month) << 8 | u16::from(now.day));
        cpu.set_ax((cpu.ax() & 0xFF00) | u16::from(now.day_of_week));
    }

    /// AH=2Bh: Set system date (no-op).
    /// Returns AL=0 (success).
    fn int21h_2bh_set_date(&mut self, cpu: &mut dyn CpuAccess) {
        cpu.set_ax(cpu.ax() & 0xFF00);
    }

    /// AH=2Ch: Get system time.
    /// Returns CH=hour, CL=minute, DH=second, DL=hundredths.
    fn int21h_2ch_get_time(&mut self, cpu: &mut dyn CpuAccess) {
        let Some(now) = self.state.dos_clock() else {
            return;
        };
        cpu.set_cx(u16::from(now.hour) << 8 | u16::from(now.minute));
        cpu.set_dx(u16::from(now.second) << 8 | u16::from(now.hundredths));
    }

    /// AH=2Eh: Set the verify flag. AL = 00h off, 01h on.
    fn int21h_2eh_set_verify(&mut self, cpu: &dyn CpuAccess) {
        self.state.verify_writes = cpu.ax() & 0x00FF != 0;
    }

    /// AH=54h: Get the verify flag. Returns AL = 00h off, 01h on.
    fn int21h_54h_get_verify(&self, cpu: &mut dyn CpuAccess) {
        cpu.set_ax((cpu.ax() & 0xFF00) | u16::from(self.state.verify_writes));
    }

    /// AH=2Dh: Set system time (no-op).
    /// Returns AL=0 (success).
    fn int21h_2dh_set_time(&mut self, cpu: &mut dyn CpuAccess) {
        cpu.set_ax(cpu.ax() & 0xFF00);
    }

    /// AH=DCh: Get NetWare connection number. No network redirector is
    /// present, so report connection 0 (AL=0) with CF=0. Real DOS 6.20 leaves
    /// CX untouched.
    fn int21h_dch_netware_connection_number(
        &self,
        cpu: &mut dyn CpuAccess,
        memory: &mut dyn MemoryAccess,
    ) {
        cpu.set_ax(cpu.ax() & 0xFF00);
        self.state.set_iret_carry(cpu, memory, false);
    }
}

fn int29_handler_is_iret(memory: &dyn MemoryAccess) -> bool {
    const INT29_VECTOR: u32 = 0x29 * 4;
    let offset = u32::from(memory.read_word(INT29_VECTOR));
    let segment = u32::from(memory.read_word(INT29_VECTOR + 2));
    memory.read_byte((segment << 4).wrapping_add(offset)) == 0xCF
}

/// Returns the active INT 29h handler `(segment, offset)`.
fn int29_handler_vector(memory: &dyn MemoryAccess) -> (u16, u16) {
    const INT29_VECTOR: u32 = 0x29 * 4;
    let offset = memory.read_word(INT29_VECTOR);
    let segment = memory.read_word(INT29_VECTOR + 2);
    (segment, offset)
}

/// Routing decision for console-bound output.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdoutRoute {
    /// Output reaches the text console.
    Console,
    /// The handle points at a device without output, for example NUL.
    Nul,
    /// The handle points at the guest driver with this header.
    Driver(FarPointer),
    /// The handle was redirected to a file.
    Redirected,
    /// The guest hooked INT 29h with an IRET, so output is dropped.
    Suppressed,
}

impl StdoutRoute {
    /// Stable route symbol for trace events.
    pub(crate) fn symbol(self) -> &'static str {
        match self {
            Self::Console => route::CONSOLE,
            Self::Nul => route::NUL,
            Self::Driver(_) => route::DRIVER,
            Self::Redirected => route::REDIRECTED,
            Self::Suppressed => route::SUPPRESSED,
        }
    }

    /// Suppression reason symbol, when output is suppressed.
    pub(crate) fn suppression_reason(self) -> Option<&'static str> {
        match self {
            Self::Suppressed => Some(suppression::INT29_IRET_HOOK),
            Self::Console | Self::Nul | Self::Driver(_) | Self::Redirected => None,
        }
    }
}

/// Decides where the output to the console goes.
fn console_route(memory: &dyn MemoryAccess) -> StdoutRoute {
    if int29_handler_is_iret(memory) {
        StdoutRoute::Suppressed
    } else {
        StdoutRoute::Console
    }
}

/// Returns the output column behind a byte at `column`.
const fn column_behind(column: u8, byte: u8) -> u8 {
    match byte {
        BACKSPACE => column.saturating_sub(1),
        TAB => (column / TAB_WIDTH).wrapping_add(1).wrapping_mul(TAB_WIDTH),
        CARRIAGE_RETURN => 0,
        0x00..0x20 | 0x7F => column,
        _ => column.wrapping_add(1),
    }
}

impl DosState {
    /// Decides where the output to a handle goes. Returns `None` for a closed
    /// handle and for a file.
    pub(crate) fn character_device_route(
        &self,
        memory: &dyn MemoryAccess,
        handle: u16,
    ) -> Option<StdoutRoute> {
        let sft_index = self.handle_to_sft_index(handle, memory).ok()?;
        let sft_addr = self.sft_entry_addr(sft_index, memory)?;
        let device_info = memory.read_word(sft_addr + tables::SFT_ENT_DEV_INFO);
        if device_info & tables::SFT_DEVINFO_CHAR == 0 {
            return None;
        }
        if device_info & tables::SFT_DEVINFO_STDOUT != 0 {
            return Some(console_route(memory));
        }
        let device = FarPointer::read(memory, sft_addr + tables::SFT_ENT_DEV_PTR);
        if device.segment == self.dos_data_segment() {
            return Some(StdoutRoute::Nul);
        }
        Some(StdoutRoute::Driver(device))
    }
}

/// Normalizes a DOS path by resolving `.` and `..` components.
/// Input/output is a byte vector like `A:\FOO\BAR\..\BAZ`. MS-DOS accepts `/`
/// as a path separator in its file functions, and the result holds `\` for it.
/// A bare drive `X:` names the current directory of that drive and stays `X:`.
pub(crate) fn normalize_path(path: &[u8]) -> Vec<u8> {
    let path: Vec<u8> = path
        .iter()
        .map(|&byte| if byte == b'/' { b'\\' } else { byte })
        .collect();
    let path = path.as_slice();

    // Find the root prefix (e.g. "A:\" or "\")
    let root_len = if path.len() >= 3 && path[1] == b':' && path[2] == b'\\' {
        3
    } else if path.len() >= 2 && path[1] == b':' {
        2
    } else if path.first() == Some(&b'\\') {
        1
    } else {
        0
    };

    let prefix = &path[..root_len];
    let rest = &path[root_len..];

    let mut components: Vec<&[u8]> = Vec::new();
    for part in rest.split(|&b| b == b'\\') {
        if part.is_empty() || part == b"." {
            continue;
        } else if part == b".." {
            components.pop();
        } else {
            components.push(part);
        }
    }

    let mut result = Vec::from(prefix);
    for (i, component) in components.iter().enumerate() {
        if i > 0 {
            result.push(b'\\');
        }
        result.extend_from_slice(component);
    }

    result
}

fn read_dword(memory: &dyn MemoryAccess, address: u32) -> u32 {
    memory.read_word(address) as u32 | ((memory.read_word(address + 2) as u32) << 16)
}

#[cfg(test)]
mod tests {
    use common::HleDosVersion;

    use super::{FarPointer, GuestCharacterStep, GuestStep, int29_handler_is_iret};
    use crate::{
        CpuAccess, DosPlatform, MemoryAccess, NeetanDos,
        memory::{self, memory_manager::MemoryManager},
        tables::{
            ENV_BLOCK_PARAGRAPHS, MCB_OFF_NAME, MCB_OFF_OWNER, MCB_OFF_SIZE, MCB_OFF_TYPE,
            MCB_OWNER_DOS, SYSVARS_FIRST_MCB_DISTANCE,
        },
        test_support::{FLAGS_CARRY_CLEAR, FLAGS_CARRY_SET, MockCpu, MockMemory},
        trace::{DosTraceEvent, route, source},
        version_gate::PredatedAnswer,
    };

    /// First MCB of the PC-98 UMB chain with EMS.
    const UMB_FIRST_MCB_SEGMENT: u16 = 0xD000;

    #[test]
    fn normalize_path_keeps_the_root_of_a_path_without_drive() {
        assert_eq!(super::normalize_path(b"\\RUN386.EXE"), b"\\RUN386.EXE");
        assert_eq!(super::normalize_path(b"\\PD\\..\\RUN386"), b"\\RUN386");
        assert_eq!(super::normalize_path(b"PD\\FILE"), b"PD\\FILE");
        assert_eq!(super::normalize_path(b"C:MSCDEX"), b"C:MSCDEX");
        assert_eq!(super::normalize_path(b"C:"), b"C:");
        assert_eq!(super::normalize_path(b"C:\\"), b"C:\\");
        assert_eq!(super::normalize_path(b"Q:\\PD\\.\\FILE"), b"Q:\\PD\\FILE");
    }

    #[test]
    fn normalize_path_accepts_forward_slash_separators() {
        assert_eq!(
            super::normalize_path(b"A:TFX/MISSIONS/MISS830.MIS"),
            b"A:TFX\\MISSIONS\\MISS830.MIS"
        );
        assert_eq!(super::normalize_path(b"A:/TFX/./TUNES"), b"A:\\TFX\\TUNES");
        assert_eq!(super::normalize_path(b"/TFX/../DOS"), b"\\DOS");
    }

    fn prepare_dos_with_umb() -> (NeetanDos, MockMemory) {
        let mut dos = NeetanDos::new(DosPlatform::pc98(HleDosVersion::Dos620));
        let mut memory = MockMemory::with_extended_memory(0x200000, 0x200000);
        let placement = dos.state.platform.placement;
        let layout = memory::initial_mcb_layout(placement.first_mcb_segment, ENV_BLOCK_PARAGRAPHS);
        memory::write_initial_mcb_chain(&mut memory, placement, layout);
        memory.write_word(
            dos.state.list_of_lists_address() - SYSVARS_FIRST_MCB_DISTANCE,
            placement.first_mcb_segment,
        );
        dos.state.memory_manager = Some(MemoryManager::new_for_platform(
            &dos.state.platform,
            memory.extended_memory_size(),
            true,
            true,
            false,
            &mut memory,
        ));
        (dos, memory)
    }

    fn iret_carry(memory: &MockMemory, cpu: &MockCpu) -> bool {
        memory.read_word(cpu.iret_flags_addr()) & 0x0001 != 0
    }

    fn mcb_addr(segment: u16) -> u32 {
        (segment as u32) << 4
    }

    #[test]
    fn int29_iret_hook_suppresses_fast_console_output() {
        let mut memory = MockMemory::with_extended_memory(0x200000, 0);
        memory.write_word(0x29 * 4, 0x0123);
        memory.write_word(0x29 * 4 + 2, 0x2000);
        memory.write_byte(0x20123, 0xCF);

        assert!(int29_handler_is_iret(&memory));
    }

    #[test]
    fn int29_non_iret_hook_keeps_fast_console_output() {
        let mut memory = MockMemory::with_extended_memory(0x200000, 0);
        memory.write_word(0x29 * 4, 0x0123);
        memory.write_word(0x29 * 4 + 2, 0x2000);
        memory.write_byte(0x20123, 0x90);

        assert!(!int29_handler_is_iret(&memory));
    }

    struct StubDisk;

    impl crate::DiskIo for StubDisk {
        fn read_sectors(&mut self, _drive: u8, _lba: u32, _count: u32) -> Result<Vec<u8>, u8> {
            Err(0xFF)
        }

        fn write_sectors(&mut self, _drive: u8, _lba: u32, _data: &[u8]) -> Result<(), u8> {
            Err(0xFF)
        }

        fn sector_size(&self, _drive: u8) -> Option<u16> {
            None
        }

        fn total_sectors(&self, _drive: u8) -> Option<u32> {
            None
        }

        fn drive_geometry(&self, _drive: u8) -> Option<(u16, u8, u8)> {
            None
        }
    }

    const TEST_PSP: u16 = 0x2000;

    fn dos_with_stdout_handle(dev_info: u16) -> (NeetanDos, MockMemory) {
        let mut dos = NeetanDos::new(DosPlatform::pc98(HleDosVersion::Dos620));
        let mut memory = MockMemory::with_extended_memory(0x200000, 0);
        dos.state.current_psp = TEST_PSP;
        let psp_base = (TEST_PSP as u32) << 4;
        memory.write_byte(psp_base + crate::tables::PSP_OFF_JFT + 1, 1);
        crate::tables::write_far_ptr(
            &mut memory,
            dos.state.list_of_lists_address() + crate::tables::SYSVARS_OFF_SFT_PTR,
            dos.state.dos_data_segment(),
            dos.state.data_area().first_sft_block_offset,
        );
        dos.write_sft(&mut memory);
        let sft_addr = dos.state.sft_entry_addr(1, &memory).unwrap();
        memory.write_word(sft_addr + crate::tables::SFT_ENT_DEV_INFO, dev_info);
        dos.console
            .dos_trace
            .arm(crate::trace::DosTraceInterest::all());
        (dos, memory)
    }

    fn stdout_events(dos: &NeetanDos) -> Vec<crate::trace::DosStdoutEvent> {
        dos.console
            .dos_trace
            .events
            .borrow()
            .iter()
            .filter_map(|event| match event {
                DosTraceEvent::Stdout(stdout) => Some(stdout.clone()),
                _ => None,
            })
            .collect()
    }

    fn write_via_ah40(dos: &mut NeetanDos, memory: &mut MockMemory, payload: &[u8]) {
        let mut cpu = MockCpu::default();
        let buffer_offset = 0x0300u16;
        let buffer_addr = ((TEST_PSP as u32) << 4) + u32::from(buffer_offset);
        for (index, &byte) in payload.iter().enumerate() {
            memory.write_byte(buffer_addr + index as u32, byte);
        }
        cpu.ds = TEST_PSP;
        cpu.set_ax(0x4000);
        cpu.set_bx(1);
        cpu.set_cx(payload.len() as u16);
        cpu.set_dx(buffer_offset);
        dos.int21h_40h_write(&mut cpu, memory, &mut StubDisk);
    }

    #[test]
    fn int21h_25h_records_vector_event() {
        let dos = NeetanDos::new(DosPlatform::pc98(HleDosVersion::Dos620));
        let mut memory = MockMemory::with_extended_memory(0x200000, 0);
        dos.console
            .dos_trace
            .arm(crate::trace::DosTraceInterest::all());
        let mut cpu = MockCpu::default();
        cpu.set_ax(0x2529);
        cpu.ds = 0x2000;
        cpu.set_dx(0x0123);

        dos.int21h_25h_set_interrupt_vector(&cpu, &mut memory);

        assert_eq!(memory.read_word(0x29 * 4), 0x0123);
        assert_eq!(memory.read_word(0x29 * 4 + 2), 0x2000);
        let events = dos.console.dos_trace.events.borrow();
        let vector = events
            .iter()
            .find_map(|event| match event {
                DosTraceEvent::Vector(vector) => Some(vector.clone()),
                _ => None,
            })
            .expect("vector event");
        assert_eq!(vector.vector, 0x29);
        assert_eq!(vector.segment, 0x2000);
        assert_eq!(vector.offset, 0x0123);
        assert_eq!(vector.linear_address, 0x20123);
    }

    #[test]
    fn int21h_40h_records_exact_bytes_and_console_route() {
        let (mut dos, mut memory) = dos_with_stdout_handle(
            crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON | crate::tables::SFT_DEVINFO_STDOUT,
        );

        write_via_ah40(&mut dos, &mut memory, b"HELLO");

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.source, source::INT21_40);
        assert_eq!(event.handle, Some(1));
        assert_eq!(
            event.buffer_address,
            Some(((TEST_PSP as u32) << 4) + 0x0300)
        );
        assert_eq!(event.requested_count, 5);
        assert_eq!(event.bytes, b"HELLO");
        assert_eq!(event.route, route::CONSOLE);
        assert_eq!(event.suppression_reason, None);
    }

    #[test]
    fn int21h_40h_cooked_write_records_the_bytes_before_the_end_of_file_mark() {
        let (mut dos, mut memory) = dos_with_stdout_handle(
            crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON | crate::tables::SFT_DEVINFO_STDOUT,
        );

        write_via_ah40(&mut dos, &mut memory, b"AB\x1AC");

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].requested_count, 4);
        assert_eq!(events[0].bytes, b"AB");
    }

    #[test]
    fn shift_home_selects_the_rs_of_the_editing_key_map() {
        let dos = NeetanDos::new(DosPlatform::pc98(HleDosVersion::Dos620));
        assert_eq!(dos.lookup_fnkey_sequence(0xAE), Some(vec![0x1E]));
    }

    #[test]
    fn character_functions_and_writes_use_the_device_of_handle_1() {
        let common = crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON;
        let driver = FarPointer::new(0x5000, 0x0010);
        for (device_info, device, expected) in [
            (
                common | crate::tables::SFT_DEVINFO_STDOUT,
                driver,
                route::CONSOLE,
            ),
            (common, driver, route::DRIVER),
            (common, FarPointer::new(0, 0x0010), route::NUL),
        ] {
            let (mut dos, mut memory) = dos_with_stdout_handle(device_info);
            let segment = match device.segment {
                0 => dos.state.dos_data_segment(),
                segment => segment,
            };
            let sft_addr = dos.state.sft_entry_addr(1, &memory).unwrap();
            crate::tables::write_far_ptr(
                &mut memory,
                sft_addr + crate::tables::SFT_ENT_DEV_PTR,
                segment,
                device.offset,
            );
            let mut cpu = MockCpu {
                ds: TEST_PSP,
                ..Default::default()
            };
            memory.write_block((u32::from(TEST_PSP) << 4) + 0x0300, b"AB$");
            cpu.set_dx(u16::from(b'Z'));
            dos.int21h_02h_display_character(&mut cpu, &mut memory);
            dos.int21h_06h_direct_console_io(
                &mut cpu,
                &mut memory,
                &mut crate::test_support::NoDrives,
            );
            cpu.set_dx(0x0300);
            dos.int21h_09h_display_string(&mut cpu, &mut memory);
            let routes: Vec<_> = stdout_events(&dos)
                .iter()
                .map(|event| event.route)
                .collect();
            assert_eq!(routes, [expected; 3]);

            let output = |byte| {
                GuestStep::Character(GuestCharacterStep::DeviceOutput {
                    device: driver,
                    byte,
                })
            };
            let steps = std::mem::take(&mut dos.state.guest_requests.steps);
            if expected == route::DRIVER {
                assert_eq!(steps, (*b"ZZAB").map(output));
            } else {
                assert!(steps.is_empty());
            }

            write_via_ah40(&mut dos, &mut memory, b"HELLO");
            assert_eq!(
                dos.state.guest_requests.redispatch,
                expected == route::DRIVER
            );
        }
    }

    #[test]
    fn int21h_40h_nul_destination_reports_nul_route() {
        let (mut dos, mut memory) = dos_with_stdout_handle(
            crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON | crate::tables::SFT_DEVINFO_NUL,
        );

        write_via_ah40(&mut dos, &mut memory, b"GONE");

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].route, route::NUL);
        assert_eq!(events[0].suppression_reason, None);
    }

    #[test]
    fn int21h_40h_iret_hook_reports_suppressed_route() {
        let (mut dos, mut memory) = dos_with_stdout_handle(
            crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON | crate::tables::SFT_DEVINFO_STDOUT,
        );
        memory.write_word(0x29 * 4, 0x0123);
        memory.write_word(0x29 * 4 + 2, 0x3000);
        memory.write_byte(0x30123, 0xCF);

        write_via_ah40(&mut dos, &mut memory, b"LOST");

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].route, route::SUPPRESSED);
        assert_eq!(
            events[0].suppression_reason,
            Some(crate::trace::suppression::INT29_IRET_HOOK)
        );
        assert_eq!(events[0].int29_segment, 0x3000);
        assert_eq!(events[0].int29_offset, 0x0123);
        assert_eq!(events[0].bytes, b"LOST");
    }

    #[test]
    fn int21h_40h_redirected_stdout_reports_redirected_route() {
        let (mut dos, mut memory) = dos_with_stdout_handle(0x0000);

        write_via_ah40(&mut dos, &mut memory, b"FILE");

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].route, route::REDIRECTED);
        assert_eq!(events[0].suppression_reason, None);
        assert_eq!(events[0].bytes, b"FILE");
    }

    #[test]
    fn int21h_02h_reports_no_handle() {
        let (mut dos, mut memory) = dos_with_stdout_handle(
            crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON | crate::tables::SFT_DEVINFO_STDOUT,
        );
        let mut cpu = MockCpu::default();
        cpu.set_ax(0x0200);
        cpu.set_dx(u16::from(b'A'));

        dos.int21h_02h_display_character(&mut cpu, &mut memory);

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source, source::INT21_02);
        // AH=02h takes no handle argument, so the event reports none.
        assert_eq!(events[0].handle, None);
        assert_eq!(events[0].bytes, b"A");
        assert_eq!(events[0].route, route::CONSOLE);
    }

    #[test]
    fn int21h_06h_iret_hook_suppresses_output_like_ah02() {
        let (mut dos, mut memory) = dos_with_stdout_handle(
            crate::tables::SFT_DEVINFO_CHAR_DEVICE_COMMON | crate::tables::SFT_DEVINFO_STDOUT,
        );
        memory.write_word(0x29 * 4, 0x0123);
        memory.write_word(0x29 * 4 + 2, 0x3000);
        memory.write_byte(0x30123, 0xCF);
        let mut cpu = MockCpu::default();
        cpu.set_ax(0x0600);
        cpu.set_dx(u16::from(b'Z'));

        dos.int21h_06h_direct_console_io(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);

        let events = stdout_events(&dos);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source, source::INT21_06);
        assert_eq!(events[0].handle, None);
        assert_eq!(events[0].route, route::SUPPRESSED);
        assert_eq!(
            events[0].suppression_reason,
            Some(crate::trace::suppression::INT29_IRET_HOOK)
        );
        assert_eq!(events[0].bytes, b"Z");
        // The suppressed byte must not reach the console parser.
        assert_eq!(memory.read_byte(0xA0000), 0x00);
    }

    #[test]
    fn int21h_dch_reports_netware_absent() {
        let dos = NeetanDos::new(DosPlatform::pc98(HleDosVersion::Dos620));
        let mut memory = MockMemory::with_extended_memory(0x200000, 0);
        let mut cpu = MockCpu::default();

        cpu.set_ax(0xDC7F);
        cpu.set_cx(0x1234);
        dos.int21h_dch_netware_connection_number(&mut cpu, &mut memory);

        assert_eq!(cpu.ax(), 0xDC00);
        assert_eq!(
            cpu.cx(),
            0x1234,
            "AH=DCh leaves CX untouched on real DOS 6.20"
        );
        assert!(!iret_carry(&memory, &cpu));
    }

    #[test]
    fn int21h_5802_preserves_function_in_ah() {
        let (mut dos, mut memory) = prepare_dos_with_umb();
        let mut cpu = MockCpu::default();

        cpu.set_ax(0x5802);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);

        assert_eq!(cpu.ax(), 0x5800);
        assert!(!iret_carry(&memory, &cpu));

        cpu.set_ax(0x5803);
        cpu.set_bx(1);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);
        assert!(!iret_carry(&memory, &cpu));

        cpu.set_ax(0x5802);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);

        assert_eq!(cpu.ax(), 0x5801);
        assert!(!iret_carry(&memory, &cpu));
    }

    #[test]
    fn int21h_5803_links_and_unlinks_umb_with_spanning_entry() {
        let (mut dos, mut memory) = prepare_dos_with_umb();
        let mut cpu = MockCpu::default();

        cpu.set_ax(0x0003);
        cpu.set_bx(1);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);

        let placement = dos.state.platform.placement;
        let free_mcb_segment =
            memory::initial_mcb_layout(placement.first_mcb_segment, ENV_BLOCK_PARAGRAPHS)
                .free_mcb_segment;
        let memory_top_segment = placement.memory_top_segment;
        assert!(dos.state.umb_link);
        assert!(!iret_carry(&memory, &cpu));
        assert_eq!(
            memory.read_byte(mcb_addr(free_mcb_segment) + MCB_OFF_TYPE),
            0x4D
        );
        assert_eq!(
            memory.read_byte(mcb_addr(memory_top_segment) + MCB_OFF_TYPE),
            0x4D
        );
        assert_eq!(
            memory.read_word(mcb_addr(memory_top_segment) + MCB_OFF_OWNER),
            MCB_OWNER_DOS
        );
        assert_eq!(
            memory.read_word(mcb_addr(memory_top_segment) + MCB_OFF_SIZE),
            UMB_FIRST_MCB_SEGMENT - memory_top_segment - 1
        );
        assert_eq!(
            memory.read_byte(mcb_addr(memory_top_segment) + MCB_OFF_NAME),
            b'C'
        );
        assert_eq!(
            memory.read_byte(mcb_addr(memory_top_segment) + MCB_OFF_NAME + 1),
            b'S'
        );

        cpu.set_ax(0x0003);
        cpu.set_bx(0);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);

        assert!(!dos.state.umb_link);
        assert!(!iret_carry(&memory, &cpu));
        assert_eq!(
            memory.read_byte(mcb_addr(free_mcb_segment) + MCB_OFF_TYPE),
            0x5A
        );
    }

    #[test]
    fn int21h_4ah_requires_linked_umb_and_sets_bx_to_max_on_invalid_block() {
        let (mut dos, mut memory) = prepare_dos_with_umb();
        let mut cpu = MockCpu::default();
        let umb_first_mcb_segment = dos
            .state
            .umb_first_mcb_segment()
            .expect("UMB chain should exist");
        let segment = memory::allocate(
            &mut memory,
            umb_first_mcb_segment,
            0x10,
            crate::tables::MCB_OWNER_DOS,
            0,
        )
        .expect("UMB allocation should succeed");

        let expected_max =
            memory::largest_available_dos(&memory, dos.state.mcb_chains(&memory, None), 0);

        cpu.set_es(segment);
        cpu.set_bx(0x0008);
        dos.int21h_4ah_resize(&mut cpu, &mut memory);

        assert!(iret_carry(&memory, &cpu));
        assert_eq!(cpu.ax(), 0x0009);
        assert_eq!(cpu.bx(), expected_max);

        cpu.set_ax(0x0003);
        cpu.set_bx(1);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);

        cpu.set_es(segment);
        cpu.set_bx(0x0008);
        dos.int21h_4ah_resize(&mut cpu, &mut memory);

        assert!(!iret_carry(&memory, &cpu));

        let chains = dos.state.mcb_chains(&memory, Some(UMB_FIRST_MCB_SEGMENT));
        let expected_max_linked = memory::largest_available_dos(&memory, chains, 0);

        cpu.set_es(0xEEEE);
        cpu.set_bx(0x1234);
        dos.int21h_4ah_resize(&mut cpu, &mut memory);

        assert!(iret_carry(&memory, &cpu));
        assert_eq!(cpu.ax(), 0x0009);
        assert_eq!(cpu.bx(), expected_max_linked);
        assert_ne!(cpu.bx(), 0x1234);
    }

    #[test]
    fn int21h_4ah_sets_bx_on_mcb_destroyed_error() {
        let (dos, mut memory) = prepare_dos_with_umb();
        let mut cpu = MockCpu::default();

        let first_mcb = dos.state.first_mcb_segment(&memory);
        memory.write_byte((first_mcb as u32) << 4, 0x42);

        cpu.set_es(first_mcb + 1);
        cpu.set_bx(0xAAAA);
        dos.int21h_4ah_resize(&mut cpu, &mut memory);

        assert!(iret_carry(&memory, &cpu));
        assert_eq!(cpu.ax(), 0x0007);
        assert_ne!(cpu.bx(), 0xAAAA);
    }

    #[test]
    fn int21h_4ah_sets_bx_on_insufficient_memory_error() {
        let (mut dos, mut memory) = prepare_dos_with_umb();
        let mut cpu = MockCpu::default();

        let umb_first_mcb_segment = dos
            .state
            .umb_first_mcb_segment()
            .expect("UMB chain should exist");
        let alloc_segment = memory::allocate(
            &mut memory,
            umb_first_mcb_segment,
            0x10,
            crate::tables::MCB_OWNER_DOS,
            0,
        )
        .expect("UMB allocation should succeed");

        cpu.set_ax(0x0003);
        cpu.set_bx(1);
        dos.int21h_58h_allocation_strategy(&mut cpu, &mut memory);
        assert!(!iret_carry(&memory, &cpu));

        cpu.set_es(alloc_segment);
        cpu.set_bx(0xFFFF);
        dos.int21h_4ah_resize(&mut cpu, &mut memory);

        assert!(iret_carry(&memory, &cpu));
        assert_eq!(cpu.ax(), 0x0008);
        assert_ne!(cpu.bx(), 0xFFFF);
    }

    /// Placement of an FM Towns kernel in the tests.
    const TOWNS_PLACEMENT: crate::DosPlacement = crate::DosPlacement {
        dos_data_segment: 0x1076,
        first_mcb_segment: 0x1800,
        memory_top_segment: 0xC000,
    };

    /// Returns an FM Towns NeetanDos with 1 MiB of memory.
    fn fm_towns_dos() -> (NeetanDos, MockMemory) {
        let dos = NeetanDos::new(DosPlatform::fm_towns(TOWNS_PLACEMENT));
        let memory = MockMemory::with_extended_memory(0x100000, 0);
        (dos, memory)
    }

    /// Returns a PC-98 NeetanDos with 1 MiB of memory.
    fn pc98_dos() -> (NeetanDos, MockMemory) {
        let dos = NeetanDos::new(DosPlatform::pc98(HleDosVersion::Dos620));
        let memory = MockMemory::with_extended_memory(0x100000, 0);
        (dos, memory)
    }

    #[test]
    fn unknown_function_clears_al_and_keeps_the_registers_and_the_carry() {
        for function in [0x6Du8, 0xF0] {
            for flags in [0x0202u16, 0x0203] {
                let (mut dos, mut memory) = pc98_dos();
                let mut cpu = MockCpu::default();
                memory.write_word(cpu.iret_flags_addr(), flags);
                cpu.set_ax(u16::from(function) << 8 | 0x34);
                cpu.set_bx(0x5678);
                cpu.set_cx(0x9ABC);
                cpu.set_dx(0xDEF0);
                dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
                assert_eq!(cpu.ax(), u16::from(function) << 8, "AH={function:02X}");
                assert_eq!(cpu.bx(), 0x5678, "AH={function:02X}");
                assert_eq!(cpu.cx(), 0x9ABC, "AH={function:02X}");
                assert_eq!(cpu.dx(), 0xDEF0, "AH={function:02X}");
                assert_eq!(
                    memory.read_word(cpu.iret_flags_addr()),
                    flags,
                    "AH={function:02X}"
                );
            }
        }
    }

    #[test]
    fn unimplemented_function_keeps_ax() {
        for function in [0x0Fu8, 0x6C] {
            let (mut dos, mut memory) = pc98_dos();
            let mut cpu = MockCpu::default();
            memory.write_word(cpu.iret_flags_addr(), 0x0202);
            cpu.set_ax(u16::from(function) << 8 | 0x34);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(
                cpu.ax(),
                u16::from(function) << 8 | 0x34,
                "AH={function:02X}"
            );
            assert_eq!(memory.read_word(cpu.iret_flags_addr()), 0x0202);
        }
    }

    #[test]
    fn cpm_null_function_clears_al() {
        for function in [0x18u8, 0x1D, 0x1E, 0x20] {
            let (mut dos, mut memory) = pc98_dos();
            let mut cpu = MockCpu::default();
            memory.write_word(cpu.iret_flags_addr(), 0x0203);
            cpu.set_ax(u16::from(function) << 8 | 0x34);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(cpu.ax(), u16::from(function) << 8, "AH={function:02X}");
            assert_eq!(memory.read_word(cpu.iret_flags_addr()), 0x0203);
        }
    }

    #[test]
    fn int21h_30h_reports_the_platform_version() {
        let (dos, _) = pc98_dos();
        let mut cpu = MockCpu::default();
        cpu.set_bx(0xAAAA);
        cpu.set_cx(0x5555);
        dos.int21h_30h_get_version(&mut cpu);
        assert_eq!(cpu.ax(), 0x1406);
        assert_eq!(cpu.bx(), 0xFF00);
        assert_eq!(cpu.cx(), 0x0000);

        let (dos, _) = fm_towns_dos();
        let mut cpu = MockCpu::default();
        cpu.set_bx(0xAAAA);
        cpu.set_cx(0x5555);
        dos.int21h_30h_get_version(&mut cpu);
        assert_eq!(cpu.ax(), 0x0A03);
        assert_eq!(cpu.bx(), 0xFF00);
        assert_eq!(cpu.cx(), 0x0000);
    }

    #[test]
    fn int21h_3306h_reports_the_platform_version() {
        let (mut dos, _) = fm_towns_dos();
        let mut cpu = MockCpu::default();
        cpu.set_ax(0x3306);
        dos.int21h_33h_extended(&mut cpu);
        assert_eq!(cpu.bx(), 0x0A03);
    }

    #[test]
    fn int21h_34h_points_into_the_platform_sda() {
        let (dos, _) = pc98_dos();
        let mut cpu = MockCpu::default();
        dos.int21h_34h_get_indos(&mut cpu);
        assert_eq!((cpu.es(), cpu.bx()), (0x0331, 0x0F41));

        let (dos, _) = fm_towns_dos();
        let mut cpu = MockCpu::default();
        dos.int21h_34h_get_indos(&mut cpu);
        assert_eq!((cpu.es(), cpu.bx()), (0x1076, 0x02CF));
    }

    #[test]
    fn int21h_52h_returns_the_list_of_lists_of_the_layout() {
        let (dos, _) = pc98_dos();
        let mut cpu = MockCpu::default();
        dos.int21h_52h_get_sysvars(&mut cpu);
        assert_eq!((cpu.es(), cpu.bx()), (0x0330, 0x0010));
        assert_eq!(
            (u32::from(cpu.es()) << 4) + u32::from(cpu.bx()),
            dos.state.list_of_lists_address()
        );

        let (dos, _) = fm_towns_dos();
        let mut cpu = MockCpu::default();
        dos.int21h_52h_get_sysvars(&mut cpu);
        assert_eq!((cpu.es(), cpu.bx()), (0x1076, 0x0026));
        assert_eq!(dos.state.nul_device_offset(), 0x0048);
    }

    /// Writes the BPB of the FM Towns OS ROM drive at `address`.
    fn write_os_rom_bpb(memory: &mut MockMemory, address: u32) {
        memory.write_word(address, 0x0200);
        memory.write_byte(address + 0x02, 2);
        memory.write_word(address + 0x03, 1);
        memory.write_byte(address + 0x05, 2);
        memory.write_word(address + 0x06, 0x0070);
        memory.write_word(address + 0x08, 0x0500);
        memory.write_byte(address + 0x0A, 0xFB);
        memory.write_word(address + 0x0B, 2);
    }

    /// Runs AH=53h with the BPB at 3000:0000 and the DPB at 4000:0000.
    fn run_int21h_53h(dos: &NeetanDos, memory: &mut MockMemory) -> u32 {
        const BPB_SEGMENT: u16 = 0x3000;
        const DPB_SEGMENT: u16 = 0x4000;
        write_os_rom_bpb(memory, u32::from(BPB_SEGMENT) << 4);
        let dpb_address = u32::from(DPB_SEGMENT) << 4;
        memory.write_block(dpb_address, &[0xEE; 0x24]);
        let mut cpu = MockCpu {
            ds: BPB_SEGMENT,
            si: 0,
            es: DPB_SEGMENT,
            bp: 0,
            ..MockCpu::default()
        };
        dos.int21h_53h_create_dpb_from_bpb(&mut cpu, memory);
        assert!(!iret_carry(memory, &cpu));
        dpb_address
    }

    #[test]
    fn int21h_53h_builds_a_dos_620_dpb() {
        let (dos, mut memory) = pc98_dos();
        let dpb = run_int21h_53h(&dos, &mut memory);
        assert_eq!(memory.read_word(dpb + 0x02), 0x0200);
        assert_eq!(memory.read_byte(dpb + 0x04), 0x01);
        assert_eq!(memory.read_byte(dpb + 0x05), 0x01);
        assert_eq!(memory.read_word(dpb + 0x06), 0x0001);
        assert_eq!(memory.read_byte(dpb + 0x08), 0x02);
        assert_eq!(memory.read_word(dpb + 0x09), 0x0070);
        assert_eq!(memory.read_word(dpb + 0x0B), 0x000C);
        assert_eq!(memory.read_word(dpb + 0x0D), 0x027B);
        assert_eq!(memory.read_word(dpb + 0x0F), 0x0002);
        assert_eq!(memory.read_word(dpb + 0x11), 0x0005);
        assert_eq!(memory.read_byte(dpb + 0x17), 0xFB);
        assert_eq!(memory.read_byte(dpb + 0x18), 0xEE);
        assert_eq!(memory.read_word(dpb + 0x1D), 0x0000);
        assert_eq!(memory.read_word(dpb + 0x1F), 0xFFFF);
    }

    #[test]
    fn int21h_53h_builds_a_dos_310_dpb() {
        let (dos, mut memory) = fm_towns_dos();
        let dpb = run_int21h_53h(&dos, &mut memory);
        assert_eq!(memory.read_byte(dpb), 0xEE);
        assert_eq!(memory.read_byte(dpb + 0x01), 0xEE);
        assert_eq!(memory.read_word(dpb + 0x02), 0x0200);
        assert_eq!(memory.read_byte(dpb + 0x04), 0x01);
        assert_eq!(memory.read_byte(dpb + 0x05), 0x01);
        assert_eq!(memory.read_word(dpb + 0x06), 0x0001);
        assert_eq!(memory.read_byte(dpb + 0x08), 0x02);
        assert_eq!(memory.read_word(dpb + 0x09), 0x0070);
        assert_eq!(memory.read_word(dpb + 0x0B), 0x000C);
        assert_eq!(memory.read_word(dpb + 0x0D), 0x027B);
        assert_eq!(memory.read_byte(dpb + 0x0F), 0x02);
        assert_eq!(memory.read_word(dpb + 0x10), 0x0005);
        assert_eq!(memory.read_byte(dpb + 0x16), 0xFB);
        for offset in [0x12, 0x13, 0x14, 0x15, 0x17, 0x18, 0x19, 0x1A, 0x1B] {
            assert_eq!(memory.read_byte(dpb + offset), 0xEE, "{offset:#x}");
        }
        assert_eq!(memory.read_word(dpb + 0x1C), 0x0000);
        assert_eq!(memory.read_word(dpb + 0x1E), 0xFFFF);
        for offset in 0x20..0x24 {
            assert_eq!(memory.read_byte(dpb + offset), 0xEE, "{offset:#x}");
        }
    }

    #[test]
    fn int21h_5d06h_returns_the_sda_of_the_layout() {
        let (mut dos, mut memory) = pc98_dos();
        let mut cpu = MockCpu::default();
        cpu.set_ax(0x5D06);
        dos.int21h_5dh_server_call(&mut cpu, &mut memory);
        assert_eq!((cpu.ds, cpu.si), (0x0331, 0x0F40));
        assert_eq!((cpu.cx(), cpu.dx()), (0x078C, 0x001A));

        let (towns, mut memory) = fm_towns_dos();
        dos = towns;
        dos.state.current_psp = 0x2345;
        dos.state.dta_segment = 0x2345;
        dos.state.dta_offset = 0x0080;
        dos.state.current_drive = 16;
        let mut cpu = MockCpu::default();
        cpu.set_ax(0x5D06);
        dos.int21h_5dh_server_call(&mut cpu, &mut memory);
        assert!(!iret_carry(&memory, &cpu));
        assert_eq!((cpu.ds, cpu.si), (0x1076, 0x02CE));
        assert_eq!((cpu.cx(), cpu.dx()), (0x0738, 0x0018));
        let dos_data = TOWNS_PLACEMENT.dos_data_base();
        assert_eq!(memory.read_word(dos_data + 0x02DA), 0x0080);
        assert_eq!(memory.read_word(dos_data + 0x02DC), 0x2345);
        assert_eq!(memory.read_word(dos_data + 0x02DE), 0x2345);
        assert_eq!(memory.read_byte(dos_data + 0x02E4), 16);
    }

    #[test]
    fn dos_310_tables_are_read_through_the_list_of_lists() {
        let (dos, mut memory) = fm_towns_dos();
        let list_of_lists = dos.state.list_of_lists_address();
        assert_eq!(list_of_lists, TOWNS_PLACEMENT.dos_data_base() + 0x0026);

        crate::tables::write_far_ptr(
            &mut memory,
            list_of_lists + crate::tables::SYSVARS_OFF_SFT_PTR,
            0x1076,
            0x0098,
        );
        let first_block = TOWNS_PLACEMENT.dos_data_base() + 0x0098;
        crate::tables::write_far_ptr(&mut memory, first_block, 0xBF00, 0x0000);
        memory.write_word(first_block + 4, 5);
        crate::tables::write_far_ptr(&mut memory, 0xBF000, 0xFFFF, 0xFFFF);
        memory.write_word(0xBF004, 15);
        assert_eq!(
            dos.state.sft_entry_addr(4, &memory),
            Some(first_block + 6 + 4 * 0x35)
        );
        assert_eq!(dos.state.sft_entry_addr(6, &memory), Some(0xBF006 + 0x35));
        assert_eq!(dos.state.sft_entry_addr(20, &memory), None);

        crate::tables::write_far_ptr(
            &mut memory,
            list_of_lists + crate::tables::SYSVARS_OFF_CDS_PTR,
            0xAF00,
            0x0000,
        );
        assert_eq!(dos.state.cds_entry_addr(2, &memory), 0xAF000 + 2 * 0x51);

        memory.write_word(list_of_lists - 2, 0x1234);
        assert_eq!(dos.state.first_mcb_segment(&memory), 0x1234);
    }

    #[test]
    fn redirected_printer_calls_fail_without_a_redirector_on_both_platforms() {
        for (mut dos, mut memory) in [pc98_dos(), fm_towns_dos()] {
            for subfunction in [0x07u16, 0x08, 0x09] {
                let mut cpu = MockCpu::default();
                memory.write_word(cpu.iret_flags_addr(), 0x0202);
                cpu.set_ax(0x5D00 | subfunction);
                cpu.set_dx(0x0001);
                dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
                assert_eq!(cpu.ax(), 0x0001);
                assert_eq!(cpu.dx(), 0x0001);
                assert_eq!(memory.read_word(cpu.iret_flags_addr()) & 1, 1);

                let mut cpu = MockCpu::default();
                cpu.set_ax(0x5900);
                dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
                assert_eq!(cpu.ax(), 0x0001);
                assert_eq!(cpu.cx() >> 8, 0x01);
            }
        }
    }

    #[test]
    fn failed_call_returns_a_code_of_its_list_and_keeps_the_real_error() {
        for (mut dos, mut memory) in [pc98_dos(), fm_towns_dos()] {
            dos.state.drive_map.set(
                0,
                crate::drive_map::pc98::drive_entry(0x90).expect("floppy drive"),
            );
            memory.write_block(0x0600, b"A:\\*.*\0");
            let mut cpu = MockCpu {
                ds: 0x0060,
                ..MockCpu::default()
            };
            memory.write_word(cpu.iret_flags_addr(), 0x0202);
            cpu.set_ax(0x4E00);
            cpu.set_cx(0x0000);
            cpu.set_dx(0x0000);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(cpu.ax(), 0x0012);

            let mut cpu = MockCpu::default();
            cpu.set_ax(0x5900);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(cpu.ax(), 0x001F);
        }
    }

    #[test]
    fn path_on_a_missing_drive_is_not_found() {
        for (mut dos, mut memory) in [pc98_dos(), fm_towns_dos()] {
            memory.write_block(0x0600, b"Q:\\FILE.TXT\0");
            for function in [0x3Bu8, 0x3C, 0x3D, 0x41, 0x43, 0x4B, 0x4E] {
                let mut cpu = MockCpu {
                    ds: 0x0060,
                    es: 0x0060,
                    ..MockCpu::default()
                };
                memory.write_word(cpu.iret_flags_addr(), 0x0202);
                cpu.set_ax(u16::from(function) << 8);
                cpu.set_dx(0x0000);
                dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
                assert_eq!(cpu.ax(), 0x0003, "AH={function:02X}");

                let mut cpu = MockCpu::default();
                cpu.set_ax(0x5900);
                dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
                assert_eq!(cpu.ax(), 0x0003, "AH={function:02X}");
            }
        }
    }

    #[test]
    fn failed_call_sets_the_extended_error_on_both_platforms() {
        for (mut dos, mut memory) in [pc98_dos(), fm_towns_dos()] {
            let mut cpu = MockCpu::default();
            cpu.set_ax(0x5D0A);
            cpu.ds = 0x0050;
            memory.write_word(0x0500, 0x0002);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);

            let mut cpu = MockCpu::default();
            memory.write_word(cpu.iret_flags_addr(), 0x0203);
            cpu.set_ax(0x3000);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);

            let mut cpu = MockCpu::default();
            cpu.set_ax(0x5900);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(
                cpu.ax(),
                0x0002,
                "a call without an error keeps the last error"
            );

            let mut cpu = MockCpu::default();
            cpu.set_ax(0x4900);
            cpu.es = 0x0001;
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(memory.read_word(cpu.iret_flags_addr()) & 1, 1);
            let error = cpu.ax();

            let mut cpu = MockCpu::default();
            cpu.set_ax(0x5900);
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(cpu.ax(), error);
        }
    }

    #[test]
    fn extended_error_survives_a_save_state_round_trip() {
        for (mut dos, mut memory) in [pc98_dos(), fm_towns_dos()] {
            let mut cpu = MockCpu::default();
            cpu.set_ax(0x4900);
            cpu.es = 0x0001;
            dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(memory.read_word(cpu.iret_flags_addr()) & 1, 1);
            let error = cpu.ax();

            let mut encoded = Vec::new();
            save_state::StateEncode::encode_state(&dos, &mut encoded);
            let mut decoder = save_state::StateDecoder::new(&encoded, usize::MAX);
            let mut restored: NeetanDos =
                save_state::StateDecode::decode_state(&mut decoder).unwrap();

            let mut cpu = MockCpu::default();
            cpu.set_ax(0x5900);
            restored.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
            assert_eq!(cpu.ax(), error);
        }
    }

    /// `BX`, `CX` and `DX` in front of a gated call.
    const GATE_PRESETS: [u16; 3] = [0x0001, 0x5678, 0x9ABC];

    /// INT 21h functions that a DOS 3.10 kernel answers as predated, with the
    /// answer of the kernel.
    const DOS310_GATED_FUNCTIONS: &[(u16, PredatedAnswer)] = &[
        (0x3305, PredatedAnswer::ReservedSubfunction),
        (0x3306, PredatedAnswer::ReservedSubfunction),
        (0x5702, PredatedAnswer::InvalidFunction),
        (0x5703, PredatedAnswer::InvalidFunction),
        (0x5704, PredatedAnswer::InvalidFunction),
        (0x5802, PredatedAnswer::InvalidFunction),
        (0x5803, PredatedAnswer::InvalidFunction),
        (0x440C, PredatedAnswer::InvalidFunction),
        (0x440D, PredatedAnswer::InvalidFunction),
        (0x440E, PredatedAnswer::InvalidFunction),
        (0x440F, PredatedAnswer::InvalidFunction),
        (0x4410, PredatedAnswer::InvalidFunction),
        (0x4411, PredatedAnswer::InvalidFunction),
        (0x6300, PredatedAnswer::UndefinedFunction),
        (0x6301, PredatedAnswer::UndefinedFunction),
        (0x6302, PredatedAnswer::UndefinedFunction),
        (0x63FF, PredatedAnswer::UndefinedFunction),
        (0x6401, PredatedAnswer::UndefinedFunction),
        (0x6520, PredatedAnswer::UndefinedFunction),
        (0x6601, PredatedAnswer::UndefinedFunction),
        (0x6701, PredatedAnswer::UndefinedFunction),
        (0x6801, PredatedAnswer::UndefinedFunction),
        (0x6901, PredatedAnswer::UndefinedFunction),
        (0x6A01, PredatedAnswer::UndefinedFunction),
        (0x6B01, PredatedAnswer::UndefinedFunction),
        (0x6C01, PredatedAnswer::UndefinedFunction),
    ];

    /// Results `[AX, BX, CX, DX, flags]` of the 6.20 handlers of the functions
    /// that a DOS 3.10 kernel answers as predated, called with the presets and
    /// a clear carry flag. A fresh NeetanDos has the boot drive Z: and no UMB.
    const DOS620_GATED_FUNCTION_RESULTS: &[(u16, [u16; 5])] = &[
        (0x3305, [0x3305, 0x0001, 0x5678, 0x9A1A, FLAGS_CARRY_CLEAR]),
        (0x3306, [0x3306, 0x1406, 0x5678, 0x0000, FLAGS_CARRY_CLEAR]),
        (0x5702, [0x5702, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x5703, [0x5703, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x5704, [0x5704, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x5802, [0x5800, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x5803, [0x5803, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6302, [0x6302, 0x0001, 0x5678, 0x9A00, FLAGS_CARRY_CLEAR]),
        (0x6401, [0x6401, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6520, [0x6520, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6701, [0x6701, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6801, [0x6801, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6901, [0x6901, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6A01, [0x6A01, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_CLEAR]),
        (0x6B01, [0x0001, 0x0001, 0x5678, 0x9ABC, FLAGS_CARRY_SET]),
    ];

    /// Calls INT 21h with `ax`, the presets and the flags word `flags` on a
    /// PC-98 NeetanDos of `version`. Returns the CPU and the flags word of
    /// the IRET frame after the call.
    fn call_pc98_int21h(version: HleDosVersion, ax: u16, flags: u16) -> (MockCpu, u16) {
        let mut dos = NeetanDos::new(DosPlatform::pc98(version));
        let mut memory = MockMemory::with_extended_memory(0x100000, 0);
        let mut cpu = MockCpu::default();
        memory.write_word(cpu.iret_flags_addr(), flags);
        cpu.set_ax(ax);
        cpu.set_bx(GATE_PRESETS[0]);
        cpu.set_cx(GATE_PRESETS[1]);
        cpu.set_dx(GATE_PRESETS[2]);
        dos.int21h(&mut cpu, &mut memory, &mut crate::test_support::NoDrives);
        let flags = memory.read_word(cpu.iret_flags_addr());
        (cpu, flags)
    }

    #[test]
    fn dos310_answers_the_younger_functions_like_dos_330() {
        for &(ax, answer) in DOS310_GATED_FUNCTIONS {
            for flags in [FLAGS_CARRY_CLEAR, FLAGS_CARRY_SET] {
                let (cpu, flags_after) = call_pc98_int21h(HleDosVersion::Dos310, ax, flags);
                let (expected_ax, expected_flags) = match answer {
                    PredatedAnswer::UndefinedFunction => (ax & 0xFF00, flags),
                    PredatedAnswer::ReservedSubfunction => ((ax & 0xFF00) | 0x00FF, flags),
                    PredatedAnswer::InvalidFunction => (0x0001, FLAGS_CARRY_SET),
                    PredatedAnswer::Ignored => (ax, flags),
                };
                assert_eq!(cpu.ax(), expected_ax, "AX={ax:04X}h");
                assert_eq!([cpu.bx(), cpu.cx(), cpu.dx()], GATE_PRESETS, "AX={ax:04X}h");
                assert_eq!(flags_after, expected_flags, "AX={ax:04X}h");
            }
        }
    }

    #[test]
    fn dos620_serves_the_functions_that_dos310_answers_as_predated() {
        for &(ax, expected) in DOS620_GATED_FUNCTION_RESULTS {
            let (cpu, flags) = call_pc98_int21h(HleDosVersion::Dos620, ax, FLAGS_CARRY_CLEAR);
            assert_eq!(
                [cpu.ax(), cpu.bx(), cpu.cx(), cpu.dx(), flags],
                expected,
                "AX={ax:04X}h"
            );
        }
    }

    #[test]
    fn dos620_reports_the_true_version_and_dos310_reserves_it() {
        let (cpu, _) = call_pc98_int21h(HleDosVersion::Dos620, 0x3306, FLAGS_CARRY_CLEAR);
        assert_eq!(cpu.bx(), 0x1406);
        let (cpu, _) = call_pc98_int21h(HleDosVersion::Dos310, 0x3306, FLAGS_CARRY_CLEAR);
        assert_eq!(cpu.ax(), 0x33FF);
        assert_eq!(cpu.bx(), GATE_PRESETS[0]);
    }

    #[test]
    fn dos310_serves_the_dos_310_functions() {
        let (cpu, _) = call_pc98_int21h(HleDosVersion::Dos310, 0x3000, FLAGS_CARRY_CLEAR);
        assert_eq!(cpu.ax(), 0x0A03);
        let (cpu, _) = call_pc98_int21h(HleDosVersion::Dos310, 0x5800, FLAGS_CARRY_CLEAR);
        assert_eq!(cpu.ax(), 0x0000);
        let (cpu, _) = call_pc98_int21h(HleDosVersion::Dos310, 0x6200, FLAGS_CARRY_CLEAR);
        assert_eq!(cpu.ax(), 0x6200);
    }
}
