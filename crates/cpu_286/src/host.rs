//! Interface between the core and the system bus it drives.

use crate::BusStatus;

/// System side of the CPU pins.
///
/// The core calls these methods from `Intel286::clock` in a fixed order. One call to `clock` is
/// one processor clock (two CLK cycles) and ends with `tick`. RESET is sampled first in every
/// clock. During RESET the core samples INTR and NMI only. Outside RESET the other inputs are
/// sampled once in every clock after `start_cycle` and before the execution unit steps.
pub trait Host {
    /// Returns true while RESET is high. Called first in every clock.
    fn reset_active(&mut self) -> bool;

    /// Starts a bus cycle. Called in the Ts clock after `reset_active` with the 24-bit address,
    /// the status of the cycle and the BHE output (true when active, the pin is low).
    fn start_cycle(&mut self, address: u32, status: BusStatus, bhe_active: bool);

    /// Delivers the data of a memory or I/O write cycle. Called once in the first Tc clock of
    /// the cycle before `ready_active`, with the value that `write` delivers in the Tc that ends
    /// the cycle.
    fn drive_write_data(&mut self, _value: u16) {}

    /// Returns true while READY# is active (pin low). Called once in every clock. A Tc clock
    /// that samples READY# inactive repeats in the next clock. Halt and shutdown cycles end
    /// without READY#.
    fn ready_active(&mut self) -> bool;

    /// Reads the data of a code fetch, memory read, I/O read or interrupt acknowledge cycle.
    /// Called once in the Tc clock that ends the cycle, with the values of `start_cycle`. The
    /// low byte is D7-D0 and the high byte D15-D8.
    fn read(&mut self, address: u32, status: BusStatus, bhe_active: bool) -> u16;

    /// Writes the data of a memory or I/O write cycle. Called once in the Tc clock that ends
    /// the cycle, with the values of `start_cycle`. The low byte is D7-D0 and the high byte
    /// D15-D8.
    fn write(&mut self, address: u32, value: u16, status: BusStatus, bhe_active: bool);

    /// Returns true while the BUSY# input of the processor extension is active (pin low).
    fn busy_active(&mut self) -> bool;

    /// Returns true while the ERROR# input of the processor extension is active (pin low).
    fn error_active(&mut self) -> bool;

    /// Returns true while INTR is high.
    fn interrupt_request(&mut self) -> bool;

    /// Returns true while NMI is high. The rising edge requests the interrupt.
    fn nmi_active(&mut self) -> bool;

    /// Returns true while HOLD is high.
    fn hold_request(&mut self) -> bool;

    /// Returns true to keep the execution unit from starting the next instruction or event and
    /// a halted CPU from waking up. A control input of the emulator. Called once in every clock
    /// outside RESET after the other inputs. The prefetcher and the instruction unit keep
    /// running while the hold lasts.
    fn hold_instruction_start(&mut self) -> bool {
        false
    }

    /// Returns true when a write to the I/O port raises a yield request. A control input of the
    /// emulator. While an I/O write of the execution unit to such a port waits for its first Tc,
    /// the core holds the next instruction start like `hold_instruction_start`.
    fn io_write_raises_yield(&mut self, _port: u16) -> bool {
        false
    }

    /// Advances the system by one processor clock. Called last in every clock.
    fn tick(&mut self);
}
