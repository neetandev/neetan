//! Transfer of single bytes through the data register.
//!
//! The controller requests each byte with its DRQ line. The disk keeps turning
//! during the transfer. A byte that the host does not service in time is lost.

use super::{PendingTransfer, STATUS_LOST_DATA, WD17XX_PLATFORM_MSX, Wd17xxFdc};

/// Byte periods the host has to service the first data request of Write Sector.
const WRITE_SECTOR_START_WINDOW_BYTES: u64 = 8;
/// Byte periods the host has to service the first data request of Write Track.
pub(super) const WRITE_TRACK_START_WINDOW_BYTES: u64 = 3;

impl<const PLATFORM: u8> Wd17xxFdc<PLATFORM> {
    /// The current DRQ (data-request) line level for the PIO transfer path.
    pub fn drq(&self) -> bool {
        self.drq
    }

    /// Samples the DRQ line at `now`, re-asserting it when the current
    /// data-rate slot has arrived. This is the wired line the X1 turbo feeds
    /// into the Z80 DMA ready input.
    pub fn drq_line(&mut self, now: u64) -> bool {
        self.assert_due_drq(now);
        self.drq
    }

    /// Whether a read transfer still holds bytes for the host.
    pub(super) fn pio_read_active(&self) -> bool {
        self.pio_read_index < self.pio_read_buffer.len()
    }

    /// Whether a write transfer still expects bytes from the host.
    pub(super) fn pio_write_active(&self) -> bool {
        self.pio_write_accum.len() < self.pio_write_expected
    }

    /// Whether a transfer still delivers or expects bytes.
    fn pio_active(&self) -> bool {
        self.pio_read_active() || self.pio_write_active()
    }

    /// The cycle of the next data-request slot while a transfer is staged.
    pub fn next_drq_cycle(&self) -> Option<u64> {
        if self.pio_active() {
            self.data_request_cycle(0)
        } else {
            None
        }
    }

    /// The cycle at which the current byte is lost unless the host services its
    /// data request.
    pub(super) fn lost_data_cycle(&self) -> Option<u64> {
        if !self.pio_active() {
            return None;
        }
        let window_bytes = if self.pio_write_active() && self.pio_write_accum.is_empty() {
            match self.pending {
                PendingTransfer::WriteTrack => WRITE_TRACK_START_WINDOW_BYTES,
                _ => WRITE_SECTOR_START_WINDOW_BYTES,
            }
        } else {
            1
        };
        self.data_request_cycle(window_bytes)
    }

    /// Cycle of the next PIO assertion or lost-data deadline on the MSX.
    pub fn next_pio_event_cycle(&self) -> Option<u64> {
        if PLATFORM != WD17XX_PLATFORM_MSX {
            return None;
        }
        if self.drq {
            self.lost_data_cycle()
        } else {
            self.next_drq_cycle()
        }
    }

    /// Advances an MSX PIO request or expires an unserviced request.
    pub fn run_pio_event(&mut self, now: u64) {
        self.advance_pio(now);
    }

    /// Brings a PIO transfer up to `now`: unserviced bytes are lost and DRQ
    /// asserts for the byte of the current data-rate slot.
    pub(super) fn advance_pio(&mut self, now: u64) {
        self.expire_unserviced_drq(now);
        self.assert_due_drq(now);
    }

    /// Asserts DRQ once the data-rate slot of the current byte has arrived. Until
    /// then DRQ stays clear and status polls observe the gap.
    fn assert_due_drq(&mut self, now: u64) {
        if self.next_drq_cycle().is_some_and(|slot| now >= slot) {
            self.drq = true;
        }
    }

    /// Drops every byte whose service window ended by `now` and flags LOST DATA.
    /// The disk keeps rotating: a read delivers the following bytes, a write
    /// records a zero byte, and the command ends with the last byte of the data
    /// field. A write whose first byte is missing ends at once and leaves the
    /// disk unchanged.
    pub(super) fn expire_unserviced_drq(&mut self, now: u64) {
        while let Some(deadline) = self.lost_data_cycle() {
            if now < deadline {
                break;
            }
            if self.pio_read_active() {
                self.status |= STATUS_LOST_DATA;
                self.take_read_byte(deadline);
            } else if self.pio_write_accum.is_empty() {
                self.complete_error(STATUS_LOST_DATA, deadline);
            } else {
                self.status |= STATUS_LOST_DATA;
                self.accept_write_byte(0);
            }
        }
    }

    /// Transfers the current byte of a read into the data register and drops DRQ
    /// until the next slot. The last byte completes the sector.
    fn take_read_byte(&mut self, now: u64) -> u8 {
        let byte = self.pio_read_buffer[self.pio_read_index];
        self.pio_read_index += 1;
        self.data_reg = byte;
        self.drq = false;
        if !self.pio_read_active() {
            let length = self.pio_read_buffer.len();
            self.pio_read_buffer.clear();
            self.pio_read_index = 0;
            self.on_read_dma_complete(now, length);
        }
        byte
    }

    /// Appends a byte to a write transfer and drops DRQ until the next slot. The
    /// last byte commits the buffered data.
    fn accept_write_byte(&mut self, value: u8) {
        self.pio_write_accum.push(value);
        self.drq = false;
        if !self.pio_write_active() {
            let data = core::mem::take(&mut self.pio_write_accum);
            self.pio_write_expected = 0;
            self.on_write_dma_complete(&data);
        }
    }

    /// Reads the data register over the PIO path. A byte of a running read
    /// transfer is delivered once DRQ has asserted for its data-rate slot.
    pub fn read_data_pio(&mut self, now: u64) -> u8 {
        self.advance_pio(now);
        if self.drq && self.pio_read_active() {
            self.take_read_byte(now)
        } else {
            self.data_reg
        }
    }

    /// Writes the data register over the PIO path. The byte is always latched
    /// into the data register (a Type I SEEK reads its target track from here).
    /// A write transfer accepts it once DRQ has asserted for its data-rate slot.
    pub fn write_data_pio(&mut self, value: u8, now: u64) {
        self.data_reg = value;
        self.advance_pio(now);
        if self.drq && self.pio_write_active() {
            self.accept_write_byte(value);
        }
    }

    /// Clears staged PIO data and the DRQ line.
    pub(super) fn clear_pio(&mut self) {
        self.drq = false;
        self.pio_read_buffer.clear();
        self.pio_read_index = 0;
        self.pio_write_accum.clear();
        self.pio_write_expected = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            STATUS_BUSY, STATUS_DRQ, WD17XX_PLATFORM_X1,
            test_support::{
                BYTE, ByteFdc, INDEX_PULSE, controller, disk, run_to_end, run_to_transfer, sector,
            },
        },
        *,
    };
    use crate::floppy::d88::D88MediaType;

    /// Command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;
    /// Command byte of WRITE SECTOR.
    const COMMAND_WRITE_SECTOR: u8 = 0xA0;

    /// Returns the data of the sector: each byte holds its offset.
    fn counting_data() -> Vec<u8> {
        (0..=255).collect()
    }

    /// Runs `command` on a 256-byte sector up to the start of its data transfer.
    /// Returns the controller and the cycle of the start.
    fn transfer(command: u8) -> (ByteFdc, u64) {
        let mut counting = sector(0, 1, 256);
        counting.data = counting_data();
        let mounted = disk(D88MediaType::Disk2D, vec![vec![counting]]);
        let mut fdc = controller::<WD17XX_PLATFORM_X1>(mounted);
        fdc.set_irq_enable(true);
        fdc.write_command(command, INDEX_PULSE);
        let start = run_to_transfer(&mut fdc);
        (fdc, start)
    }

    /// Returns the data of the sector on the disk.
    fn recorded_data(fdc: &ByteFdc) -> &[u8] {
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        &image.sector_at_index(0, 0).expect("the sector exists").data
    }

    #[test]
    fn a_late_read_keeps_the_time_of_the_next_request() {
        let (mut fdc, start) = transfer(COMMAND_READ_SECTOR);
        let first = start + BYTE;
        assert_eq!(fdc.read_status(start) & STATUS_DRQ, 0);
        assert_eq!(fdc.read_status(first - 1) & STATUS_DRQ, 0);
        assert_ne!(fdc.read_status(first) & STATUS_DRQ, 0);

        let late = first + BYTE / 2;
        assert_eq!(fdc.read_data_pio(late), 0);
        assert_eq!(fdc.read_status(late) & STATUS_DRQ, 0);

        let second = first + BYTE;
        assert_eq!(fdc.read_status(second - 1) & STATUS_DRQ, 0);
        assert_ne!(fdc.read_status(second) & STATUS_DRQ, 0);
        assert_eq!(fdc.read_data_pio(second), 1);
    }

    #[test]
    fn an_unserviced_read_ends_with_lost_data_after_the_sector() {
        let (mut fdc, start) = transfer(COMMAND_READ_SECTOR);
        assert_eq!(fdc.next_task_cycle(), Some(start + 2 * BYTE));
        let end = run_to_end(&mut fdc);
        assert_eq!(end, start + 258 * BYTE);
        assert!(fdc.irq_line());
        assert_eq!(fdc.read_status(end), STATUS_LOST_DATA);
    }

    #[test]
    fn a_late_read_loses_only_the_bytes_that_passed() {
        let (mut fdc, start) = transfer(COMMAND_READ_SECTOR);
        let now = start + 5 * BYTE;
        assert_eq!(fdc.read_data_pio(now), 4);
        assert_eq!(fdc.pio_read_index, 5);
        assert_eq!(fdc.read_status(now), STATUS_BUSY | STATUS_LOST_DATA);
    }

    #[test]
    fn a_write_without_its_first_byte_leaves_the_sector_unchanged() {
        let (mut fdc, request) = transfer(COMMAND_WRITE_SECTOR);
        let deadline = request + WRITE_SECTOR_START_WINDOW_BYTES * BYTE;
        assert_eq!(run_to_end(&mut fdc), deadline);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
        assert_eq!(recorded_data(&fdc), counting_data());
    }

    #[test]
    fn a_write_records_zeros_for_the_bytes_the_host_misses() {
        let (mut fdc, request) = transfer(COMMAND_WRITE_SECTOR);
        fdc.write_data_pio(0xAA, request + 2 * BYTE);
        let second = fdc.next_drq_cycle().expect("the data field starts");
        fdc.write_data_pio(0xBB, second);
        run_to_end(&mut fdc);

        assert_eq!(fdc.status, STATUS_LOST_DATA);
        let data = recorded_data(&fdc);
        assert_eq!(data[..2], [0xAA, 0xBB]);
        assert!(data[2..].iter().all(|&byte| byte == 0));
    }
}
