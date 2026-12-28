//! Extended software DIP switch of the PC-9821Ap, As and Ae.
//!
//! A battery-backed 8 KB store that holds the settings of the system setup menu and the results
//! of the power-on test. Port 046Ch selects one of the 32 pages of 256 bytes and clears the
//! offset. Port 0468h transfers the data and advances the address by one. The address counts
//! across the page boundaries.
//!
//! The layout follows the ITF ROM of the PC-9821As. It clears the store with 100h writes from
//! page 0 and 1E00h writes from page 2. It validates the signature and the checksum of page 2 at
//! every start and asks for the setup menu when one of them is wrong.

use crate::setup_settings::SETTINGS_SIZE;

/// Size of the battery-backed store in bytes.
const STORE_SIZE: usize = 0x2000;
/// Size of a page in bytes.
const PAGE_SIZE: u16 = 0x100;
/// Mask of the page number that port 046Ch sets.
const PAGE_MASK: u8 = 0x1F;

/// Clock code of the CPU in page 0.
const CPU_CLOCK_CODE_OFFSET: usize = 0x002B;
/// Clock code of a CPU with a 33 MHz bus.
const CPU_CLOCK_CODE_33MHZ: u8 = b'o';

/// Settings block of the setup menu in page 2.
const SETTINGS_OFFSET: usize = 0x0200;
/// Settings that the ITF ROM writes into an empty store, with the signature AAh, 55h, the
/// checksum and the two CPU mode bytes.
const DEFAULT_SETTINGS: [u8; SETTINGS_SIZE] = [
    0x00, 0xC1, 0x8C, 0x80, 0x84, 0x00, 0x00, 0x00, 0xAA, 0x55, 0xB0, 0x86, 0x82, 0x00, 0x00, 0x00,
];

/// Settings in page 3.
const PAGE_3_SETTINGS_OFFSET: usize = 0x0300;
/// Default of the settings in page 3.
const DEFAULT_PAGE_3_SETTINGS: u8 = 0x20;

/// Display mode in page 1Fh.
const DISPLAY_MODE_OFFSET: usize = 0x1F00;
/// Display mode bit of the normal mode. The high-resolution mode clears it.
const DISPLAY_MODE_NORMAL: u8 = 0x04;

save_state::runtime_state! {
/// Authoritative extended SDIP state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendedSdipState {
    /// Battery-backed store.
    pub store: Box<[u8; STORE_SIZE]>,
    /// Address of the next data transfer.
    pub address: u16,
}}

/// Extended software DIP switch controller.
pub struct ExtendedSdip {
    /// Embedded state for save/restore.
    pub state: ExtendedSdipState,
}

impl_simple_state_accessors!(ExtendedSdip, ExtendedSdipState);

impl Default for ExtendedSdip {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtendedSdip {
    /// Creates a store with the default settings of the ITF ROM in the normal mode.
    pub fn new() -> Self {
        let mut store = Box::new([0; STORE_SIZE]);
        store[CPU_CLOCK_CODE_OFFSET] = CPU_CLOCK_CODE_33MHZ;
        store[SETTINGS_OFFSET..SETTINGS_OFFSET + SETTINGS_SIZE].copy_from_slice(&DEFAULT_SETTINGS);
        store[PAGE_3_SETTINGS_OFFSET] = DEFAULT_PAGE_3_SETTINGS;
        store[DISPLAY_MODE_OFFSET] = DISPLAY_MODE_NORMAL;
        Self {
            state: ExtendedSdipState { store, address: 0 },
        }
    }

    /// Selects the page of the next data transfer (port 046Ch).
    pub fn write_page(&mut self, value: u8) {
        self.state.address = u16::from(value & PAGE_MASK) * PAGE_SIZE;
    }

    /// Reads the addressed byte and advances the address (port 0468h).
    pub fn read_data(&mut self) -> u8 {
        let value = self.state.store[usize::from(self.state.address)];
        self.advance_address();
        value
    }

    /// Writes the addressed byte and advances the address (port 0468h).
    pub fn write_data(&mut self, value: u8) {
        self.state.store[usize::from(self.state.address)] = value;
        self.advance_address();
    }

    /// Advances the address by one byte and wraps at the end of the store.
    fn advance_address(&mut self) {
        self.state.address = (self.state.address + 1) % STORE_SIZE as u16;
    }

    /// Returns the settings block of the setup menu.
    pub fn settings_mut(&mut self) -> &mut [u8] {
        &mut self.state.store[SETTINGS_OFFSET..SETTINGS_OFFSET + SETTINGS_SIZE]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup_settings;

    #[test]
    fn default_settings_carry_the_signature_and_a_zero_checksum() {
        let mut sdip = ExtendedSdip::new();
        assert_eq!(setup_settings::checksum(sdip.settings_mut()), 0);
        sdip.write_page(0x02);
        let bytes: Vec<u8> = (0..10).map(|_| sdip.read_data()).collect();
        assert_eq!(bytes[8..], [0xAA, 0x55]);
    }

    #[test]
    fn a_page_select_clears_the_offset_and_transfers_advance_it() {
        let mut sdip = ExtendedSdip::new();
        sdip.write_page(0x04);
        for value in [0x12, 0x34, 0x56] {
            sdip.write_data(value);
        }
        sdip.write_page(0x04);
        assert_eq!(
            [sdip.read_data(), sdip.read_data(), sdip.read_data()],
            [0x12, 0x34, 0x56]
        );
    }

    #[test]
    fn transfers_count_across_the_pages_and_wrap_at_the_end() {
        let mut sdip = ExtendedSdip::new();
        sdip.write_page(0x02);
        for _ in 0..0x1E00 {
            sdip.write_data(0x00);
        }
        assert_eq!(sdip.state.address, 0x0000);
        assert!(sdip.state.store[0x0200..].iter().all(|value| *value == 0));
        assert_eq!(
            sdip.state.store[CPU_CLOCK_CODE_OFFSET],
            CPU_CLOCK_CODE_33MHZ
        );
    }
}
