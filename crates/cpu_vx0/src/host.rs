//! Interface between the core and the system bus it drives.

use crate::BusStatus;

/// System side of the CPU pins.
///
/// The core calls these methods from `NecVx0::clock` in a fixed order. One call to `clock` is
/// one CPU clock and starts with `tick`.
pub trait Host {
    /// Advances the system by one CPU clock. Called first in every clock.
    fn tick(&mut self);

    /// Sets the LOCK output. Called after `tick` in every clock with the level of the LOCK
    /// prefix and the interrupt acknowledge lock, and again in T2 of every interrupt
    /// acknowledge cycle.
    fn set_lock(&mut self, locked: bool);

    /// Reports the passive or halt bus status. Called after `set_lock` in every clock, with
    /// true while the bus is idle or the CPU is halted.
    fn set_passive_or_halt(&mut self, passive: bool);

    /// Returns the INTR input. Called after `set_passive_or_halt` in every clock.
    fn interrupt_pending(&mut self) -> bool;

    /// Returns the READY input. Called in T3 and TWait. A low READY inserts a wait state. A
    /// clock that captures a cycle snapshot also samples it in T1, T2 and T4.
    fn ready(&mut self) -> bool;

    /// Starts a bus cycle. Called in T1 with the 20-bit address (16-bit for I/O), the bus
    /// status of the cycle and the transfer width in bytes (1, or 2 for an aligned V30 word).
    fn start_access(&mut self, address: u32, status: BusStatus, width: u8);

    /// Drives the write data of a memory or I/O write cycle. Called in T2 when the data is
    /// ready and in T3 and TWait before READY is sampled. A byte transfer carries its value in
    /// the low half.
    fn drive_write_data(&mut self, value: u16);

    /// Reads the data of a fetch, memory read or I/O read cycle. Called once in the T3 or
    /// TWait clock that samples READY high, with the address, status and width of the cycle.
    fn read(&mut self, address: u32, status: BusStatus, width: u8) -> u16;

    /// Writes the data of a memory or I/O write cycle. Called once in the T3 or TWait clock
    /// that samples READY high, with the address, status and width of the cycle.
    fn write(&mut self, address: u32, value: u16, status: BusStatus, width: u8);

    /// Returns the data of an interrupt acknowledge cycle. Called once in the T3 or TWait
    /// clock that samples READY high. The vector is in the low byte.
    fn acknowledge(&mut self) -> u16;

    /// Returns true to keep the loader from starting the next instruction or interrupt, and a
    /// halted CPU from waking up. Called after `interrupt_pending` in a clock between
    /// instructions, which includes each clock of a halted CPU, and before each execution unit
    /// step. The prefetcher keeps running while the hold lasts.
    fn hold_instruction_start(&mut self) -> bool {
        false
    }
}
