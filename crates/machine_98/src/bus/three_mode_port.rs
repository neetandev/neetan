//! Port 04BEh, the access mode control of the floppy drives that take 1.44 MB,
//! 1 MB and 640 KB disks.
//!
//! A write selects a drive. With the change bit set it also selects the access
//! mode of that drive. A read returns the state of the selected drive. The
//! 1.44 MB mode needs the 1 MB interface mode of port BEh.
//! Ref: undoc98 `io_fdd.txt`

use device::floppy_drive::disk_access::AccessMode;
use save_state::StateValidationError;

/// Bit position of the drive select field of a write.
const DRIVE_SELECT_SHIFT: u8 = 5;

/// Largest value of the drive select field.
const DRIVE_SELECT_MASK: u8 = 0x03;

/// Write bit that applies the access mode bit to the selected drive.
const MODE_CHANGE: u8 = 0x10;

/// Access mode bit: 1.44 MB when set, 1 MB or 640 KB when clear.
const MODE_1440K: u8 = 0x01;

/// Read bit of a drive with 1.44 MB access.
const DRIVE_TAKES_1440K: u8 = 0x10;

/// Read bits that are always set.
const READ_FIXED_BITS: u8 = 0xEE;

/// Built-in drives with 1.44 MB access, one bit per drive.
const BUILT_IN_DRIVES: u8 = 0x03;

save_state::runtime_state! {
/// State of port 04BEh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ThreeModePortState {
    /// Drive that a read reports.
    selected_drive: u8,
    /// Drives in the 1.44 MB access mode, one bit per drive.
    high_capacity_drives: u8,
}}

impl ThreeModePortState {
    /// Checks the drive number and the drives in the 1.44 MB access mode.
    pub(super) fn validate(&self) -> Result<(), StateValidationError> {
        if self.selected_drive > DRIVE_SELECT_MASK
            || self.high_capacity_drives & !BUILT_IN_DRIVES != 0
        {
            return Err(StateValidationError::new(
                "PC-98 state has an invalid 1.44 MB access mode",
            ));
        }
        Ok(())
    }
}

/// Port 04BEh with the access modes of the built-in drives.
#[derive(Default)]
pub(super) struct ThreeModePort {
    /// State for save and restore.
    pub(super) state: ThreeModePortState,
}

impl ThreeModePort {
    /// Selects drive 0 and the 1 MB and 640 KB access mode of all drives.
    pub(super) fn reset(&mut self) {
        self.state = ThreeModePortState::default();
    }

    /// Writes the port.
    pub(super) fn write(&mut self, value: u8) {
        self.state.selected_drive = value >> DRIVE_SELECT_SHIFT & DRIVE_SELECT_MASK;
        if value & MODE_CHANGE != 0 {
            let mode = if value & MODE_1440K != 0 {
                AccessMode::HighCapacity
            } else {
                AccessMode::Standard
            };
            self.set_access_mode(usize::from(self.state.selected_drive), mode);
        }
    }

    /// Reads the port. No drive has 1.44 MB access outside the 1 MB interface
    /// mode.
    pub(super) fn read(&self, interface_is_1mb: bool) -> u8 {
        let drive = usize::from(self.state.selected_drive);
        let mut value = READ_FIXED_BITS;
        if interface_is_1mb && Self::drive_mask(drive) != 0 {
            value |= DRIVE_TAKES_1440K;
        }
        match self.access_mode(drive, interface_is_1mb) {
            AccessMode::HighCapacity => value | MODE_1440K,
            AccessMode::Standard => value,
        }
    }

    /// Selects the access mode of a drive. A drive without 1.44 MB access
    /// keeps its mode.
    pub(super) fn set_access_mode(&mut self, drive: usize, mode: AccessMode) {
        let mask = Self::drive_mask(drive);
        match mode {
            AccessMode::HighCapacity => self.state.high_capacity_drives |= mask,
            AccessMode::Standard => self.state.high_capacity_drives &= !mask,
        }
    }

    /// Returns the access mode of a drive.
    pub(super) fn access_mode(&self, drive: usize, interface_is_1mb: bool) -> AccessMode {
        if interface_is_1mb && self.state.high_capacity_drives & Self::drive_mask(drive) != 0 {
            AccessMode::HighCapacity
        } else {
            AccessMode::Standard
        }
    }

    /// Returns the bit of a built-in drive, or zero for any other drive.
    fn drive_mask(drive: usize) -> u8 {
        1u8.checked_shl(drive as u32).unwrap_or(0) & BUILT_IN_DRIVES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_changes_the_mode_of_the_selected_drive_with_the_change_bit() {
        let mut port = ThreeModePort::default();
        assert_eq!(port.read(true), 0xFE);

        port.write(0x31);
        assert_eq!(port.read(true), 0xFF);
        assert_eq!(port.access_mode(0, true), AccessMode::Standard);
        assert_eq!(port.access_mode(1, true), AccessMode::HighCapacity);

        port.write(0x00);
        assert_eq!(port.read(true), 0xFE);
        port.write(0x20);
        assert_eq!(port.read(true), 0xFF);
        port.write(0x30);
        assert_eq!(port.read(true), 0xFE);
    }

    #[test]
    fn mode_needs_the_1mb_interface_and_a_built_in_drive() {
        let mut port = ThreeModePort::default();
        port.write(0x11);
        assert_eq!(port.read(false), 0xEE);
        assert_eq!(port.access_mode(0, false), AccessMode::Standard);
        assert_eq!(port.read(true), 0xFF);

        port.write(0x51);
        assert_eq!(port.read(true), 0xEE);
        assert_eq!(port.access_mode(2, true), AccessMode::Standard);
    }

    #[test]
    fn state_validation_rejects_unknown_drives() {
        for (selected_drive, high_capacity_drives, valid) in
            [(3, 0x03, true), (4, 0x00, false), (0, 0x04, false)]
        {
            let state = ThreeModePortState {
                selected_drive,
                high_capacity_drives,
            };
            assert_eq!(
                state.validate().is_ok(),
                valid,
                "{selected_drive} {high_capacity_drives:#04X}"
            );
        }
    }
}
