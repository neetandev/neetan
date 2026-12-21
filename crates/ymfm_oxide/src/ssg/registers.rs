//! Register file of the SSG with its two parallel I/O ports.

use super::{REGISTER_ENVELOPE_SHAPE, REGISTER_MIXER, SSG_GENERATOR_REGISTERS};

/// Number of registers of the SSG with the ports.
pub const SSG_REGISTERS: usize = 0x10;

/// Register of parallel port A. Port B has the register after it.
const REGISTER_PORT_A: u8 = 0x0E;
/// Direction bit of parallel port A in the mixer register. A set bit selects the output. Port B
/// has the bit after it.
const MIXER_PORT_A_OUTPUT: u8 = 0x40;

save_state::runtime_state! {
/// Register file of an SSG and the inputs of its two parallel I/O ports.
///
/// A read returns a register as it was written. A port register that is an input returns the
/// external value. Port 0 is A, port 1 is B.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsgRegisters {
    registers: [u8; SSG_REGISTERS],
    port_inputs: [u8; 2],
}}

impl SsgRegisters {
    /// Creates cleared registers with the value 0 at both port inputs.
    pub const fn new() -> Self {
        Self {
            registers: [0; SSG_REGISTERS],
            port_inputs: [0; 2],
        }
    }

    /// Clears all registers. The external values of the ports stay.
    pub fn reset(&mut self) {
        self.registers = [0; SSG_REGISTERS];
    }

    /// Writes a register. Returns whether the write changes the generators.
    pub fn write(&mut self, register: u8, value: u8) -> bool {
        let latch = &mut self.registers[usize::from(register)];
        let has_effect = *latch != value || register == REGISTER_ENVELOPE_SHAPE;
        *latch = value;
        has_effect && usize::from(register) < SSG_GENERATOR_REGISTERS
    }

    /// Reads a register. A port that is an input returns its external value.
    pub fn read(&self, register: u8) -> u8 {
        match Self::port(register) {
            Some(port) if !self.port_is_output(port) => self.port_inputs[usize::from(port)],
            _ => self.latch(register),
        }
    }

    /// Returns the written value of a register.
    pub fn latch(&self, register: u8) -> u8 {
        self.registers[usize::from(register)]
    }

    /// Returns the port of a register.
    pub fn port(register: u8) -> Option<u8> {
        register.checked_sub(REGISTER_PORT_A)
    }

    /// Whether a port is an output.
    pub fn port_is_output(&self, port: u8) -> bool {
        self.latch(REGISTER_MIXER) & (MIXER_PORT_A_OUTPUT << port) != 0
    }

    /// Returns the output latch of a port.
    pub fn port_output(&self, port: u8) -> u8 {
        self.latch(REGISTER_PORT_A + port)
    }

    /// Sets the external value of a port.
    pub fn set_port_input(&mut self, port: u8, value: u8) {
        if let Some(input) = self.port_inputs.get_mut(usize::from(port)) {
            *input = value;
        }
    }
}

impl Default for SsgRegisters {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_read_the_external_value_as_inputs_and_the_latch_as_outputs() {
        let mut registers = SsgRegisters::new();
        for (port, input) in [(0, 0xA5), (1, 0x5A)] {
            let register = REGISTER_PORT_A + port;
            registers.set_port_input(port, input);
            registers.write(REGISTER_MIXER, 0x3F);
            assert!(!registers.write(register, 0x33));
            assert!(!registers.port_is_output(port));
            assert_eq!(registers.read(register), input);
            registers.write(REGISTER_MIXER, MIXER_PORT_A_OUTPUT << port);
            assert!(registers.port_is_output(port) && !registers.port_is_output(port ^ 1));
            assert_eq!(registers.read(register), 0x33);
            assert_eq!(registers.port_output(port), 0x33);
            registers.write(register, 0);
        }
        registers.set_port_input(2, 0xFF);
        registers.reset();
        assert_eq!([registers.read(0x0E), registers.read(0x0F)], [0xA5, 0x5A]);
    }

    #[test]
    fn only_changes_and_envelope_starts_have_an_effect() {
        let mut registers = SsgRegisters::new();
        for register in 0..SSG_REGISTERS as u8 {
            let is_generator = usize::from(register) < SSG_GENERATOR_REGISTERS;
            assert_eq!(registers.write(register, 0xA5), is_generator);
            let starts_envelope = register == REGISTER_ENVELOPE_SHAPE;
            assert_eq!(registers.write(register, 0xA5), starts_envelope);
            assert_eq!(registers.latch(register), 0xA5);
        }
    }
}
