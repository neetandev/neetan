//! Interface between the core and the system bus it drives.

use crate::BusStatus;

/// System side of the CPU pins.
///
/// The core calls these methods from `Intel808x::clock` in a fixed order. One call to `clock`
/// is one CPU clock and ends with `tick`.
pub trait Host {
    /// Returns the READY input. Called in every clock after `interrupt_pending`. A low READY in
    /// T3 or TWait inserts a wait state.
    fn ready(&mut self) -> bool;

    /// Starts a bus cycle. Called in T1 with the latched 20-bit address (16-bit for I/O),
    /// the bus status of the cycle and the transfer width in bytes (1, or 2 for an
    /// aligned 8086 word). The halt bus cycle transfers no data and makes no call.
    fn start_access(&mut self, address: u32, status: BusStatus, width: u8);

    /// Drives the write data of a memory or I/O write cycle. Called in T2 before READY is
    /// sampled. On the 8086 the value carries the bytes in the order of the access, the
    /// first byte in the low half.
    fn drive_write_data(&mut self, value: u16);

    /// Reads the data of the current read, fetch or interrupt acknowledge cycle. Called once
    /// in the T3 or TWait clock that samples READY high. A byte transfer returns its value
    /// in the low half.
    fn read(&mut self) -> u16;

    /// Commits the data of a memory or I/O write cycle. Called in T4 with the value that
    /// `drive_write_data` delivered.
    fn write(&mut self, value: u16);

    /// Sets the LOCK output. Called in T2 of each interrupt acknowledge cycle. For a LOCK
    /// prefix it is called with true after the execution unit step and before the loader step
    /// of the clock after the prefix, and with false after the loader step of the clock in
    /// which the loader starts the next instruction or an interrupt.
    fn set_lock(&mut self, locked: bool);

    /// Reports the passive or halt bus status. Called with true in the clock that
    /// completes a transfer (T3 or TWait with READY high), and with the halt state when the
    /// BIU schedules the next T1.
    fn set_passive_or_halt(&mut self, passive: bool);

    /// Returns the INTR input. Called first in every clock. The core uses the value in the same
    /// clock.
    fn interrupt_pending(&mut self) -> bool;

    /// Advances the system by one CPU clock. Called last in every clock.
    fn tick(&mut self);

    /// Returns true to keep the loader from starting the next instruction or interrupt, and a
    /// halted CPU from waking up. Called in each clock in which the loader would take the first
    /// byte of an instruction or start an interrupt, and in each clock of a halt state. The
    /// prefetcher keeps running while the hold lasts.
    fn hold_instruction_start(&mut self) -> bool {
        false
    }
}
