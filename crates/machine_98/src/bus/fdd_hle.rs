use crate::{
    Pc9801Bus, TraceSink,
    bus::bios::{COMMAND_SEEKS, FddCall},
};

impl<T: TraceSink> Pc9801Bus<T> {
    /// Returns `true` if a 640KB FDD HLE trap is pending.
    pub fn fdd640k_hle_pending(&self) -> bool {
        self.fdd640k_hle.hle_pending()
    }

    /// Executes the pending 640KB FDD HLE operation using the extension ROM stack frame.
    ///
    /// The INT 1Bh handler of the system BIOS pushes DS, SI, DI, ES, BP, DX,
    /// CX, BX, AX (9 words) and jumps to entry 8 of the ROM that the DISK_XROM
    /// table names for the device type. The ROM triggers the trap via
    /// `OUT TRAP_PORT, AL`, then pops all registers and IRETs.
    /// The stack frame at SS:SP has:
    /// SP+0x00: AX, SP+0x02: BX, SP+0x04: CX, SP+0x06: DX, SP+0x08: BP,
    /// SP+0x0A: ES, SP+0x0C: DI, SP+0x0E: SI, SP+0x10: DS,
    /// SP+0x12: IP, SP+0x14: CS, SP+0x16: FLAGS.
    pub fn execute_fdd640k_hle(&mut self, ss_base: u32, sp: u16) {
        let stack_base = ss_base.wrapping_add(u32::from(sp));

        let ax = self.read_word_direct(stack_base);
        let bx = self.read_word_direct(stack_base + 0x02);
        let cx = self.read_word_direct(stack_base + 0x04);
        let dx = self.read_word_direct(stack_base + 0x06);
        let bp = self.read_word_direct(stack_base + 0x08);
        let es = self.read_word_direct(stack_base + 0x0A);

        let function_code = (ax >> 8) as u8;
        let device_select = ax as u8;
        let function = function_code & 0x0F;
        let drive = (device_select & 0x03) as usize;
        let device_type = device_select & 0xF0;
        let mut call = FddCall {
            command: function_code,
            device: device_select,
            transfer_bytes: bx,
            cylinder: cx as u8,
            head: (dx >> 8) as u8,
            record: dx as u8,
            size_code: (cx >> 8) as u8,
            buffer_address: (u32::from(es) << 4) + u32::from(bp),
        };
        self.trace_call(
            common::trace_id::provider::PC98_FDD_640K,
            common::TraceCallInterface::Named(common::trace_id::interface::EXTENSION_ROM),
            Some(u64::from(function_code)),
            Some(u64::from(device_select)),
            common::TraceCallPhase::Enter,
            None,
        );

        let result_ah = if !matches!(device_type, 0x50 | 0x70 | 0x90) {
            0x40
        } else {
            match function {
                0x00 => {
                    self.position_floppy_at_once(function_code, device_select, cx as u8);
                    0x00
                }
                0x01 => self.int1bh_fdd_verify(&call, drive),
                0x02 => self.int1bh_fdd_read_diagnostic(&call, drive),
                0x03 => self.execute_fdd640k_init(),
                0x04 => self.execute_fdd640k_sense(ax, drive),
                0x05 => self.int1bh_fdd_write(&call, drive),
                0x06 => self.int1bh_fdd_read(&call, drive),
                0x07 => {
                    self.position_floppy_at_once(COMMAND_SEEKS, device_select, 0);
                    0x00
                }
                0x0A => {
                    let result = self.int1bh_fdd_read_id(&mut call, drive);
                    for (offset, byte) in [
                        (0x04, call.cylinder),
                        (0x05, call.size_code),
                        (0x06, call.record),
                        (0x07, call.head),
                    ] {
                        self.memory.write_byte(stack_base + offset, byte);
                    }
                    result
                }
                0x0D => self.int1bh_fdd_format(&call, drive),
                0x0E => self.execute_fdd640k_set_operation_mode(function_code, device_select),
                _ => 0x40,
            }
        };

        self.trace_call(
            common::trace_id::provider::PC98_FDD_640K,
            common::TraceCallInterface::Named(common::trace_id::interface::EXTENSION_ROM),
            Some(u64::from(function_code)),
            Some(u64::from(device_select)),
            common::TraceCallPhase::Exit,
            Some(u64::from(result_ah)),
        );

        // Write result AH back to stack (high byte of AX word at stack_base).
        self.memory.write_byte(stack_base + 1, result_ah);

        // Update FLAGS on the stack: set CF on error, clear on success.
        let flags_addr = stack_base + 0x16;
        let mut flags = self.read_word_direct(flags_addr);
        if result_ah >= 0x20 {
            flags |= 0x0001;
        } else {
            flags &= !0x0001;
        }
        self.memory.write_byte(flags_addr, flags as u8);
        self.memory.write_byte(flags_addr + 1, (flags >> 8) as u8);

        self.fdd640k_hle.clear_hle_pending();
    }

    fn execute_fdd640k_init(&mut self) -> u8 {
        let equipped = self.floppy.fdc_640k().state.drive_equipped & 0x0F;
        let lo = self.read_byte_with_access_page(0x055C);
        let hi = self.read_byte_with_access_page(0x055D);
        let mut disk_equip = u16::from(lo) | (u16::from(hi) << 8);
        disk_equip = (disk_equip & 0x0FFF) | (u16::from(equipped) << 12);
        self.write_byte_with_access_page(0x055C, disk_equip as u8);
        self.write_byte_with_access_page(0x055D, (disk_equip >> 8) as u8);
        self.write_byte_with_access_page(0x0494, (equipped & 0x03) << 6);
        self.write_byte_with_access_page(0x05CA, 0xFF);
        0x00
    }

    fn execute_fdd640k_sense(&mut self, ax: u16, drive: usize) -> u8 {
        let capabilities = self.fdd_sense_capabilities((ax >> 8) as u8, ax as u8);
        if !self.floppy.has_drive(drive) {
            return 0x60 | capabilities;
        }

        let device_type = (ax as u8) & 0xF0;
        let drive_mask = 1u8 << drive;
        let mode_address = if device_type == 0x90 { 0x0493 } else { 0x05CA };
        let mode = self.read_byte_with_access_page(mode_address);
        let side_mode = u8::from(mode & drive_mask != 0);
        let cylinder_mode = if mode & (drive_mask << 4) != 0 {
            0x04
        } else {
            0x00
        };
        let mut result = if device_type == 0x50 {
            0x02 | side_mode
        } else if device_type == 0x70 {
            side_mode | cylinder_mode
        } else {
            0x01
        };
        if self.floppy.is_write_protected(drive) {
            result |= 0x10;
        }
        result | capabilities
    }

    fn execute_fdd640k_set_operation_mode(&mut self, function_code: u8, device_select: u8) -> u8 {
        let device_type = device_select & 0xF0;
        let mode_address = match device_type {
            0x10 | 0x90 => 0x0493,
            0x50 | 0x70 => 0x05CA,
            _ => return 0x40,
        };

        let mut mode = self.read_byte_with_access_page(mode_address);
        if function_code & 0x80 != 0 {
            mode = (mode & 0x0F) | ((device_select & 0x0F) << 4);
        } else {
            mode = (mode & 0xF0) | (device_select & 0x0F);
        }
        self.write_byte_with_access_page(mode_address, mode);
        0x00
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, CpuMode, MachineModel};
    use device::floppy::{
        FloppyImage,
        d88::{
            D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_ID_ADDRESS_MARK, D88Disk, D88MediaType,
            D88Sector,
        },
    };

    use crate::{NoTrace, Pc9801Bus};

    fn test_hdm_floppy() -> FloppyImage {
        let data = vec![0u8; 77 * 2 * 8 * 1024];
        FloppyImage::from_hdm_bytes(&data).unwrap()
    }

    fn write_word(bus: &mut Pc9801Bus<NoTrace>, address: u32, value: u16) {
        bus.write_byte(address, value as u8);
        bus.write_byte(address + 1, (value >> 8) as u8);
    }

    fn read_word(bus: &mut Pc9801Bus<NoTrace>, address: u32) -> u16 {
        let low = u16::from(bus.read_byte(address));
        let high = u16::from(bus.read_byte(address + 1));
        low | (high << 8)
    }

    /// Calls the 640 KB FDD extension with AX, CX and DX and returns the result
    /// AH, CX, DX and the flags the trap leaves on the stack frame.
    fn fdd640k_call(
        bus: &mut Pc9801Bus<NoTrace>,
        ax: u16,
        cx: u16,
        dx: u16,
    ) -> (u8, u16, u16, u16) {
        let stack = 0x3000u32;
        for offset in (0..0x18).step_by(2) {
            write_word(bus, stack + offset, 0);
        }
        write_word(bus, stack, ax);
        write_word(bus, stack + 4, cx);
        write_word(bus, stack + 6, dx);
        bus.execute_fdd640k_hle(stack, 0);
        (
            bus.read_byte(stack + 1),
            read_word(bus, stack + 4),
            read_word(bus, stack + 6),
            read_word(bus, stack + 0x16),
        )
    }

    #[test]
    fn read_id_advances_through_track_sectors_and_wraps() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48000);
        bus.insert_floppy(0, test_hdm_floppy(), None);

        for record in 1..=8u8 {
            let (ah, cx, dx, flags) = fdd640k_call(&mut bus, 0x7A90, 0x0300, 0);
            assert_eq!(ah, 0);
            assert_eq!(cx, 0x0300);
            assert_eq!(dx, u16::from(record));
            assert_eq!(flags & 1, 0);
        }
        let (ah, cx, dx, _) = fdd640k_call(&mut bus, 0x7A90, 0x0300, 0);
        assert_eq!(ah, 0);
        assert_eq!(cx, 0x0300);
        assert_eq!(dx, 1);
    }

    #[test]
    fn read_id_with_seek_selects_the_requested_cylinder_and_head() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48000);
        bus.insert_floppy(0, test_hdm_floppy(), None);

        let (ah, cx, dx, _) = fdd640k_call(&mut bus, 0x5A90, 0x0301, 0);
        assert_eq!(ah, 0);
        assert_eq!(cx, 0x0301);
        assert_eq!(dx, 0x0001);

        let (ah, cx, dx, _) = fdd640k_call(&mut bus, 0x4A94, 0x0300, 0);
        assert_eq!(ah, 0);
        assert_eq!(cx, 0x0301);
        assert_eq!(dx, 0x0102);
    }

    #[test]
    fn read_id_after_recalibrate_reads_cylinder_zero() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48000);
        bus.insert_floppy(0, test_hdm_floppy(), None);

        let (ah, cx, _, _) = fdd640k_call(&mut bus, 0x5A90, 0x0305, 0);
        assert_eq!(ah, 0);
        assert_eq!(cx, 0x0305);

        let (ah, _, _, _) = fdd640k_call(&mut bus, 0x0790, 0, 0);
        assert_eq!(ah, 0);

        let (ah, cx, _, _) = fdd640k_call(&mut bus, 0x4A90, 0x0305, 0);
        assert_eq!(ah, 0);
        assert_eq!(cx, 0x0300);
    }

    #[test]
    fn read_id_of_other_density_reports_missing_address_mark() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48000);
        bus.insert_floppy(0, test_hdm_floppy(), None);

        let (ah, _, _, flags) = fdd640k_call(&mut bus, 0x5A70, 0x0300, 0);
        assert_eq!(ah, 0xE0);
        assert_eq!(flags & 1, 1);
    }

    /// Builds a 2DD floppy with the sectors R1 to R3 on track 0. Sector R2
    /// carries `status`.
    fn test_defect_floppy(status: u8) -> FloppyImage {
        let track = (1..=3u8)
            .map(|record| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code: 2,
                sector_count: 3,
                mfm_flag: 0,
                deleted: 0,
                status: if record == 2 { status } else { 0 },
                reserved: [0; 5],
                data: vec![record; 512],
                source_offset: None,
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2DD,
            vec![Some(track)],
        ))
    }

    #[test]
    fn a_defect_id_ends_a_read_and_read_id_takes_the_next_id() {
        for (status, read_result) in [
            (D88_STATUS_NO_ID_ADDRESS_MARK, 0xE0),
            (D88_STATUS_ID_CRC_ERROR, 0xA0),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48000);
            bus.insert_floppy(0, test_defect_floppy(status), None);

            let records = [(); 3].map(|()| {
                let (ah, _, dx, _) = fdd640k_call(&mut bus, 0x4A70, 0, 0);
                assert_eq!(ah, 0);
                dx
            });
            assert_eq!(records, [1, 3, 1]);

            let (ah, ..) = fdd640k_call(&mut bus, 0x4670, 0x0200, 0x0002);
            assert_eq!(ah, read_result);
        }
    }

    #[test]
    fn read_id_without_retries_reports_an_id_crc_error() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48000);
        bus.insert_floppy(0, test_defect_floppy(D88_STATUS_ID_CRC_ERROR), None);

        let results = [(); 3].map(|()| {
            let (ah, _, dx, flags) = fdd640k_call(&mut bus, 0x6A70, 0, 0);
            (ah, dx, flags & 1)
        });
        assert_eq!(results, [(0x00, 1, 0), (0xA0, 2, 1), (0x00, 3, 0)]);
    }

    #[test]
    fn sense_of_the_pc9801f_reports_no_dual_mode_drive() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::Low, 48_000);
        for (ax, result) in [
            (0x0490, 0x60),
            (0x8490, 0x60),
            (0xC490, 0x60),
            (0x8470, 0x60),
            (0x8492, 0x60),
        ] {
            let drive = usize::from(ax & 0x03);
            assert_eq!(bus.execute_fdd640k_sense(ax, drive), result, "AX={ax:04X}h");
        }
    }
}
