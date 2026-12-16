//! Drive access reporting: the activity per drive type and a sticky access flag.

use core::{
    cell::Cell,
    ops::{BitOr, BitOrAssign},
};

/// The drive types with a guest data transfer in a polling interval.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DriveActivity {
    /// A floppy disk drive transferred data.
    pub floppy: bool,
    /// A hard disk drive transferred data.
    pub hard_disk: bool,
    /// A CD-ROM drive transferred data.
    pub cdrom: bool,
}

impl DriveActivity {
    /// Returns `true` when no drive type transferred data.
    pub const fn is_idle(self) -> bool {
        !self.floppy && !self.hard_disk && !self.cdrom
    }
}

impl BitOr for DriveActivity {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self {
            floppy: self.floppy || other.floppy,
            hard_disk: self.hard_disk || other.hard_disk,
            cdrom: self.cdrom || other.cdrom,
        }
    }
}

impl BitOrAssign for DriveActivity {
    fn bitor_assign(&mut self, other: Self) {
        *self = *self | other;
    }
}

/// Sticky access flag of a device for one drive type.
///
/// A data transfer records the flag, also from a shared reference. A poll
/// takes and clears it. The flag is host-side bookkeeping and stays out of
/// the save state.
#[derive(Debug, Default)]
pub struct DriveAccessFlag(Cell<bool>);

impl DriveAccessFlag {
    /// Creates a cleared flag.
    pub const fn new() -> Self {
        Self(Cell::new(false))
    }

    /// Records a data transfer.
    pub fn record(&self) {
        self.0.set(true);
    }

    /// Returns whether a data transfer happened since the last take and
    /// clears the flag.
    pub fn take(&self) -> bool {
        self.0.replace(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_activity_is_idle() {
        assert!(DriveActivity::default().is_idle());
    }

    #[test]
    fn activity_of_any_drive_type_is_not_idle() {
        let floppy = DriveActivity {
            floppy: true,
            ..DriveActivity::default()
        };
        let hard_disk = DriveActivity {
            hard_disk: true,
            ..DriveActivity::default()
        };
        let cdrom = DriveActivity {
            cdrom: true,
            ..DriveActivity::default()
        };
        assert!(!floppy.is_idle());
        assert!(!hard_disk.is_idle());
        assert!(!cdrom.is_idle());
    }

    #[test]
    fn merge_keeps_every_active_drive_type() {
        let mut activity = DriveActivity {
            floppy: true,
            ..DriveActivity::default()
        };
        activity |= DriveActivity {
            cdrom: true,
            ..DriveActivity::default()
        };
        assert_eq!(
            activity,
            DriveActivity {
                floppy: true,
                hard_disk: false,
                cdrom: true,
            }
        );
    }

    #[test]
    fn flag_is_cleared_after_take() {
        let flag = DriveAccessFlag::new();
        assert!(!flag.take());
        flag.record();
        flag.record();
        assert!(flag.take());
        assert!(!flag.take());
    }
}
