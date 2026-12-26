use super::{CTRL_RESET, Upd765aFdc};

/// X68000 auxiliary command that resets the command engine.
const AUXILIARY_RESET: u8 = 0x36;
/// X68000 auxiliary command that enters standby.
const AUXILIARY_SET_STANDBY: u8 = 0x35;
/// X68000 auxiliary command that leaves standby.
const AUXILIARY_RESET_STANDBY: u8 = 0x34;

/// Command of the X68000 auxiliary command register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuxiliaryCommand {
    /// SOFTWARE RESET.
    SoftwareReset,
    /// SET STANDBY.
    SetStandby,
    /// RESET STANDBY.
    ResetStandby,
}

impl Upd765aFdc {
    /// Writes the X68000 auxiliary command register. SOFTWARE RESET also ends
    /// the standby. Returns the command, or `None` for an unknown value.
    pub fn write_auxiliary_command(&mut self, value: u8) -> Option<AuxiliaryCommand> {
        match value {
            AUXILIARY_RESET => {
                self.write_control(CTRL_RESET);
                self.write_control(0);
                Some(AuxiliaryCommand::SoftwareReset)
            }
            AUXILIARY_SET_STANDBY => {
                self.state.standby = true;
                Some(AuxiliaryCommand::SetStandby)
            }
            AUXILIARY_RESET_STANDBY => {
                self.state.standby = false;
                Some(AuxiliaryCommand::ResetStandby)
            }
            _ => None,
        }
    }

    /// Returns whether the X68000 controller is in standby.
    pub fn standby(&self) -> bool {
        self.state.standby
    }

    /// Updates which X68000 drives report ready.
    pub fn set_drive_ready_mask(&mut self, mask: u8) {
        self.state.drive_has_disk = mask & 0x0F;
    }

    /// Updates which X68000 drives report write-protected media.
    pub fn set_drive_write_protected_mask(&mut self, mask: u8) {
        self.state.drive_write_protected = mask & 0x0F;
    }
}
