//! DMA transfers of the uPD765A through channel 2 of the uPD71071.
//!
//! The DMAE bit of port 0x1B6 passes the byte requests of the controller to the
//! DMA controller. The last byte of the DMA count asserts the terminal count
//! input of the uPD765A. A request that no channel serves leaves the byte in the
//! data register, and the command ends with Overrun.

use common::TraceSink;
use device::upd765a_fdc::FdcCommand;

use super::Pc88VaBus;

/// DMA channel of the uPD765A.
const FDC_DMA_CHANNEL: usize = 2;

impl<T: TraceSink> Pc88VaBus<T> {
    /// Serves a byte request of the controller with one DMA cycle. A verify
    /// cycle of a read drops the byte. A verify cycle of a write takes the byte
    /// that is still in the data latch, which is an assumption.
    pub(super) fn transfer_fdc_dma_byte(&mut self) {
        if !self.fdc_dma_mode
            || !self.fdc_dma_enabled
            || !self.dmac.channel_unmasked(FDC_DMA_CHANNEL)
        {
            return;
        }
        let Some(cycle) = self.dmac.transfer_byte(FDC_DMA_CHANNEL) else {
            return;
        };
        if self.fdc.state.active_command == FdcCommand::ReadData {
            let value = self.fdc.read_data();
            if !cycle.verify {
                self.dma_write_byte(cycle.address, value);
            }
        } else {
            let value = if cycle.verify {
                self.fdc.state.data_latch
            } else {
                self.dma_read_byte(cycle.address)
            };
            self.fdc.write_data(value);
        }
        if cycle.terminal_count {
            self.fdc.signal_terminal_count();
        }
    }

    /// Reads one byte from main memory as the DMA controller. The graphics access
    /// controller answers for the graphics window.
    fn dma_read_byte(&mut self, address: u32) -> u8 {
        if let Some(offset) = self.memory.dma_graphics_window_offset(address) {
            self.gactrlva
                .gvram_read(self.memory.graphics_vram(), offset)
        } else {
            self.memory.dma_read_byte(address)
        }
    }

    /// Writes one byte to main memory as the DMA controller. The graphics access
    /// controller takes the writes to the graphics window.
    fn dma_write_byte(&mut self, address: u32, value: u8) {
        if let Some(offset) = self.memory.dma_graphics_window_offset(address) {
            self.gactrlva
                .gvram_write(self.memory.graphics_vram_mut(), offset, value);
        } else {
            self.memory.dma_write_byte(address, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use common::Bus;
    use device::{floppy::D88MediaType, upd765a_fdc::FdcPhase};

    use super::FDC_DMA_CHANNEL;
    use crate::bus::floppy_test_support::{
        ABNORMAL, DMA_BUFFER, MAIN_CONTROL, MODE_2D, MODE_2DD, MODE_2HD, Path, SECTOR_BYTES,
        TestBus, data_command, disk, disk_from_tracks, disk_with_media, dma_address,
        finish_dma_command, open_dma, program_dma, read_data, read_result, ready_bus,
        ready_bus_in_mode, run_command, run_milliseconds, run_to_byte, run_until, sector,
        sector_value, start_dma_command, take_drive_statuses, write_fdc_command,
    };

    /// Bank port of the CPU: graphics VRAM in the window.
    const GRAPHICS_WINDOW: (u16, u8) = (0x153, 0x44);

    /// First address of the graphics window.
    const WINDOW_START: u32 = 0xA_0000;

    /// Vector of IRQ 11: IR3 of the slave.
    const FDC_IRQ_VECTOR: u8 = 0x13;

    /// Builds a bus of the V30 with a ready disk whose sector 1 counts up.
    fn counting_bus() -> TestBus {
        let data = (0..SECTOR_BYTES).map(|index| index as u8).collect();
        let track = vec![sector(0, 0, 1, 1, data)];
        ready_bus(
            Path::Main,
            disk_from_tracks(D88MediaType::Disk2D, vec![Some(track)]),
        )
    }

    /// Runs READ DATA or WRITE DATA of sector 1 with the DMA address `address`.
    fn transfer_sector(bus: &mut TestBus, command: u8, address: u32) {
        program_dma(bus, address, SECTOR_BYTES);
        open_dma(bus, command);
        write_fdc_command(bus, &data_command(command, 1, 1, 0xFF));
        run_until(bus, |bus| bus.fdc.state.phase == FdcPhase::Result);
        assert_eq!(read_result(bus)[..3], [0, 0, 0]);
    }

    #[test]
    fn read_reaches_graphics_vram_through_the_cpu_bank() {
        let mut bus = counting_bus();
        bus.io_write(GRAPHICS_WINDOW.0, GRAPHICS_WINDOW.1);
        transfer_sector(&mut bus, 0x46, WINDOW_START + 0x3_0002);
        for index in 0..SECTOR_BYTES {
            assert_eq!(bus.memory.graphics_vram()[0x3_0002 + index], index as u8);
        }
    }

    #[test]
    fn write_reads_graphics_vram_through_the_cpu_bank() {
        let mut bus = counting_bus();
        bus.io_write(GRAPHICS_WINDOW.0, GRAPHICS_WINDOW.1);
        let data: [u8; SECTOR_BYTES] =
            std::array::from_fn(|index| 0xC0u8.wrapping_add(index as u8));
        for (address, value) in (WINDOW_START + 0x1_0000..).zip(data) {
            bus.write_byte(address, value);
        }
        transfer_sector(&mut bus, 0x45, WINDOW_START + 0x1_0000);
        let image = bus.mounted_floppy_image(0).unwrap();
        assert_eq!(image.sector_at_index(0, 0).unwrap().data, data);
    }

    /// Port 0x180 selects the bank of the DMA controller while its bit 7 is set.
    #[test]
    fn dma_bank_port_selects_the_window_of_the_dma() {
        for (bank, text_vram) in [(0x81, true), (0x01, false)] {
            let mut bus = counting_bus();
            bus.io_write(GRAPHICS_WINDOW.0, GRAPHICS_WINDOW.1);
            bus.io_write(0x180, bank);
            transfer_sector(&mut bus, 0x46, WINDOW_START);
            let sector = [0, 1, 2, 3];
            let expected = if text_vram {
                (sector, [0; 4])
            } else {
                ([0; 4], sector)
            };
            assert_eq!(bus.memory.text_vram()[..4], expected.0);
            assert_eq!(bus.memory.graphics_vram()[..4], expected.1);
        }
    }

    #[test]
    fn read_follows_the_write_planes_of_the_access_controller() {
        let mut bus = counting_bus();
        bus.io_write(GRAPHICS_WINDOW.0, GRAPHICS_WINDOW.1);
        bus.io_write(0x510, 0x01); // extended access mode
        bus.io_write(0x516, 0x0A); // planes 1 and 3 are protected
        bus.io_write(0x518, 0x10); // the written data goes to the planes
        transfer_sector(&mut bus, 0x46, WINDOW_START);
        let sector = [0, 1, 2, 3];
        for (plane, expected) in [sector, [0; 4], sector, [0; 4]].into_iter().enumerate() {
            let start = plane * 0x1_0000;
            assert_eq!(
                bus.memory.graphics_vram()[start..start + 4],
                expected,
                "plane {plane}"
            );
        }
    }

    /// The bytes arrive one at a time at the data rate. The terminal count of the
    /// channel ends the command.
    #[test]
    fn bytes_arrive_at_the_data_rate() {
        for (media_type, mode, bytes_per_second) in [
            (D88MediaType::Disk2D, MODE_2D, 37_500),
            (D88MediaType::Disk2DD, MODE_2DD, 37_500),
            (D88MediaType::Disk2HD, MODE_2HD, 62_500),
        ] {
            let mut bus = ready_bus_in_mode(Path::Main, disk_with_media(media_type, 2), mode);
            start_dma_command(&mut bus, &data_command(0x46, 1, 1, 0xFF), &[], SECTOR_BYTES);
            let mut cycles = Vec::new();
            for count in 1..=SECTOR_BYTES as u32 {
                run_until(&mut bus, |bus| dma_address(bus) == DMA_BUFFER + count);
                assert_eq!(bus.read_byte(DMA_BUFFER + count - 1), sector_value(0, 0, 1));
                cycles.push(bus.current_cycle);
            }
            assert_ne!(
                bus.io_read(0x16B).0 & 1 << FDC_DMA_CHANNEL,
                0,
                "terminal count"
            );
            let expected =
                (SECTOR_BYTES as u64 - 1) * u64::from(bus.clocks.main_clock_hz) / bytes_per_second;
            assert!((cycles[SECTOR_BYTES - 1] - cycles[0]).abs_diff(expected) <= 2);
            assert_eq!(finish_dma_command(&mut bus).result[..3], [0, 0, 0]);
        }
    }

    /// A request that no channel serves ends with Overrun: a masked channel, a
    /// clear DMAE bit and a channel with word transfers.
    #[test]
    fn unserved_request_ends_with_overrun() {
        const MASK_ALL: (u16, u8) = (0x16F, 0xFF);
        const DMAE_OFF: (u16, u8) = (MAIN_CONTROL, 0x00);
        const WORD_TRANSFERS: (u16, u8) = (0x16A, 0x05);

        for (port, value) in [MASK_ALL, DMAE_OFF, WORD_TRANSFERS] {
            for command in [0x46, 0x45, 0x51] {
                let mut bus = ready_bus(Path::Main, disk(2));
                program_dma(&mut bus, DMA_BUFFER, SECTOR_BYTES);
                open_dma(&mut bus, command);
                bus.io_write(port, value);
                write_fdc_command(&mut bus, &data_command(command, 1, 1, 1));
                let transfer = finish_dma_command(&mut bus);
                assert_eq!(
                    transfer.result[..2],
                    [ABNORMAL, 0x10],
                    "{port:03X} {command:02X}"
                );
                assert_eq!(transfer.byte_count, 0);
            }
        }
    }

    /// The mask of the channel stops a running transfer.
    #[test]
    fn channel_mask_during_a_transfer_ends_with_overrun() {
        let mut bus = ready_bus(Path::Main, disk(2));
        start_dma_command(&mut bus, &data_command(0x46, 1, 1, 0xFF), &[], SECTOR_BYTES);
        run_until(&mut bus, |bus| dma_address(bus) == DMA_BUFFER + 10);
        bus.io_write(0x16F, 0xFF);
        let transfer = finish_dma_command(&mut bus);
        assert_eq!(transfer.result[..2], [ABNORMAL, 0x10]);
        assert_eq!(transfer.byte_count, 10);
    }

    /// Verify cycles count the bytes and keep the memory unchanged.
    #[test]
    fn verify_cycles_leave_the_memory_unchanged() {
        const VERIFY: u8 = 0x00;

        let mut bus = ready_bus(Path::Main, disk(2));
        start_dma_command(
            &mut bus,
            &data_command(0x46, 1, 1, 0xFF),
            &[0xEE],
            SECTOR_BYTES,
        );
        bus.io_write(0x16A, VERIFY);
        let transfer = finish_dma_command(&mut bus);
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.data, [0xEE; SECTOR_BYTES]);
    }

    /// FORMAT TRACK takes the IDs from the memory up to the DMA count.
    #[test]
    fn format_track_stops_at_the_programmed_count() {
        let mut bus = ready_bus(Path::Main, disk(2));
        let identifiers = [0, 0, 5, 1, 0, 0, 6, 1, 0, 0, 7, 1];
        let command = [0x4D, 0, 1, 3, 0x36, 0xE5];
        let transfer = run_command(&mut bus, &command, &identifiers, Some(8));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.byte_count, 8);
        let image = bus.mounted_floppy_image(0).unwrap();
        let first = [0, 1].map(|slot| image.sector_at_index(0, slot).unwrap().record);
        assert_eq!(first, [5, 6]);
    }

    /// Each end of a command and of a seek requests IRQ 11 once. The acknowledge
    /// and the read of the status leave no second request.
    #[test]
    fn end_of_a_command_and_of_a_seek_request_irq_11_once() {
        let mut bus = ready_bus(Path::Main, disk(2));
        bus.pic.acknowledge();
        for command in [&[0x0F, 0x00, 0x02][..], &[0x07, 0x00], &[0x4A, 0x00]] {
            assert!(!bus.pic.has_pending_irq());
            write_fdc_command(&mut bus, command);
            assert!(!bus.pic.has_pending_irq());
            run_until(&mut bus, |bus| bus.pic.has_pending_irq());
            assert_eq!(bus.pic.acknowledge(), FDC_IRQ_VECTOR);
            assert!(!bus.sub_irq_pending());
            if bus.fdc.state.phase == FdcPhase::Result {
                read_result(&mut bus);
            } else {
                assert_eq!(take_drive_statuses(&mut bus).len(), 1);
            }
            bus.io_write(0x188, 0x20);
            bus.io_write(0x184, 0x20);
        }
        run_milliseconds(&mut bus, 100);
        assert!(!bus.pic.has_pending_irq());
    }

    /// The V30 also works without the DMA controller. Each byte then requests IRQ
    /// 11.
    #[test]
    fn non_dma_transfer_requests_irq_11_for_each_byte() {
        let mut bus = ready_bus(Path::Main, disk(2));
        write_fdc_command(&mut bus, &[0x03, 0xDF, 0x03]);
        write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
        for _ in 0..SECTOR_BYTES {
            assert!(!bus.fdc_irq_active);
            assert!(run_to_byte(&mut bus));
            assert!(bus.fdc_irq_active);
            assert_eq!(read_data(&mut bus), sector_value(0, 0, 1));
        }
        assert!(!run_to_byte(&mut bus));
        assert_eq!(read_result(&mut bus)[..3], [ABNORMAL, 0x80, 0]);
    }
}
