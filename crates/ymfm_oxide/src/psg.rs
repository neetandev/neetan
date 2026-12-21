//! AY-3-8910 and YM2149 programmable sound generators.

use crate::{
    YmfmOutput3,
    ssg::{
        PSG_TICK_CLOCKS, SSG_REGISTERS, SSG_VARIANT_AY_3_8910, SSG_VARIANT_YM2149, Ssg,
        SsgRegisters,
    },
};

save_state::runtime_state! {
/// PSG family authoritative state and emulator.
///
/// `VARIANT` selects the chip and with it the levels. The AY-3-8910 has 16 levels, its envelope
/// holds each level for two steps. The YM2149 has 32 envelope levels. The counters, the registers
/// and the ports are the same.
#[derive(Clone)]
pub struct PsgFamily<const VARIANT: u8> {
    registers: SsgRegisters,
    ssg: Ssg<VARIANT>,
    address: u8,
    io_output: [Option<u8>; 2],
}}

/// General Instrument AY-3-8910 (PSG).
pub type Ay38910 = PsgFamily<SSG_VARIANT_AY_3_8910>;
/// Yamaha YM2149 (SSG).
pub type Ym2149 = PsgFamily<SSG_VARIANT_YM2149>;

impl<const VARIANT: u8> PsgFamily<VARIANT> {
    /// Creates a new PSG instance.
    ///
    /// The chip is not automatically reset; call [`reset`](Self::reset)
    /// before first use.
    pub fn new() -> Self {
        Self {
            registers: SsgRegisters::new(),
            ssg: Ssg::new(),
            address: 0,
            io_output: [None; 2],
        }
    }

    /// Captures the complete chip state.
    pub fn capture_state(&self) -> Self {
        self.clone()
    }

    /// Restores the complete chip state.
    pub fn restore_state(&mut self, state: Self) -> Result<(), save_state::StateValidationError> {
        save_state::restore_root(self, state, &())
    }

    /// Resets the registers and the generators. The address latch keeps its value.
    pub fn reset(&mut self) {
        self.registers.reset();
        self.ssg = Ssg::new();
    }

    /// Returns the input clocks of one output sample.
    pub const fn sample_clocks(&self) -> u32 {
        PSG_TICK_CLOCKS
    }

    /// Sets the value read back from a parallel I/O port when that port is
    /// configured as an input. Port 0 is A, port 1 is B.
    pub fn set_io_input(&mut self, port: u8, value: u8) {
        self.registers.set_port_input(port, value);
    }

    /// Returns and clears the last value written to a parallel I/O port that
    /// is configured as an output. Port 0 is A, port 1 is B.
    pub fn take_io_output(&mut self, port: u8) -> Option<u8> {
        self.io_output.get_mut(port as usize).and_then(Option::take)
    }

    /// Reads the currently addressed register.
    pub fn read_data(&mut self) -> u8 {
        self.registers.read(self.selected_register())
    }

    /// Reads through the bus interface. Offset bits 1 and 0 are BC2 and BC1.
    pub fn read(&mut self, offset: u32) -> u8 {
        match offset & 3 {
            3 => self.read_data(),
            _ => 0xFF,
        }
    }

    /// Latches the register address for a subsequent
    /// [`write_data`](Self::write_data) or [`read_data`](Self::read_data).
    pub fn write_address(&mut self, data: u8) {
        self.address = data;
    }

    /// Writes a value to the previously addressed register.
    pub fn write_data(&mut self, data: u8) {
        let register = self.selected_register();
        if self.registers.write(register, data) {
            self.ssg.write(register, data);
        }
        if let Some(port) = SsgRegisters::port(register)
            && self.registers.port_is_output(port)
        {
            self.io_output[port as usize] = Some(data);
        }
    }

    /// Writes through the bus interface. Offset bits 1 and 0 are BC2 and BC1.
    pub fn write(&mut self, offset: u32, data: u8) {
        match offset & 3 {
            0 | 3 => self.write_address(data),
            2 => self.write_data(data),
            _ => {}
        }
    }

    /// Generates audio samples into `output`, one for each tick of the generators.
    ///
    /// Each sample holds the three unmixed channels `[A, B, C]`.
    pub fn generate(&mut self, output: &mut [YmfmOutput3]) {
        for sample in output {
            sample.data = self.ssg.clock();
        }
    }

    /// Returns the addressed register. The chip decodes the low four bits.
    fn selected_register(&self) -> u8 {
        self.address & (SSG_REGISTERS as u8 - 1)
    }
}

impl<const VARIANT: u8> Default for PsgFamily<VARIANT> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const VARIANT: u8> save_state::ValidateState for PsgFamily<VARIANT> {
    fn validate_state(&self, _context: &()) -> Result<(), save_state::StateValidationError> {
        Ok(())
    }
}

impl<const VARIANT: u8> save_state::AfterRestore for PsgFamily<VARIANT> {
    fn after_restore(&mut self) {}
}

impl<const VARIANT: u8> save_state::RestoreTarget for PsgFamily<VARIANT> {
    type State = Self;
    type ValidationContext = ();

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_state_replays_exact_samples<const VARIANT: u8>() {
        let mut chip = PsgFamily::<VARIANT>::new();
        chip.reset();
        for (address, data) in [
            (0x00, 0x21),
            (0x06, 0x07),
            (0x07, 0x30),
            (0x08, 0x0F),
            (0x09, 0x10),
            (0x0A, 0x09),
            (0x0B, 0x05),
            (0x0D, 0x0E),
        ] {
            chip.write_address(address);
            chip.write_data(data);
        }
        chip.generate(&mut [YmfmOutput3 { data: [0; 3] }; 77]);

        let encoded = save_state::encode_runtime_state(&chip.capture_state());
        let decoded =
            save_state::decode_runtime_state::<PsgFamily<VARIANT>>(&encoded, 1 << 20).unwrap();
        let mut restored = PsgFamily::<VARIANT>::new();
        restored.restore_state(decoded).unwrap();

        let mut expected = [YmfmOutput3 { data: [0; 3] }; 256];
        let mut actual = [YmfmOutput3 { data: [0; 3] }; 256];
        chip.generate(&mut expected);
        restored.generate(&mut actual);
        assert!(expected.iter().any(|sample| sample.data != [0; 3]));
        assert!(
            expected
                .iter()
                .zip(actual)
                .all(|(expected, actual)| expected.data == actual.data)
        );
    }

    #[test]
    fn state_replays_exact_samples() {
        assert_state_replays_exact_samples::<SSG_VARIANT_AY_3_8910>();
        assert_state_replays_exact_samples::<SSG_VARIANT_YM2149>();
    }
}
