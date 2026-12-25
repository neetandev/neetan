//! Constants of the floppy drive models.

use super::DriveModel;

/// NEC FD1155D 5.25-inch dual mode drive.
///
/// - Revolution: the median measured on a PC-9801VM2 (360.01 rpm).
/// - Spin-up 500 ms and coast-down 1 s: assumed typical values of a
///   5.25-inch drive.
/// - Rotor step time 2.9 ms: fitted to a PC-9801VM2. Steps 3 ms apart arrive.
///   From rest, 40 steps 2 ms apart end after 29 cylinders and 40 steps 1 ms
///   apart outward after 15 cylinders. Inward at 1 ms the PC-9801VM2 ends
///   after 11 cylinders and the model after 15.
/// - Phase count 4: assumed. It sets the pull-out limit to a lag of 2 steps.
///   The run-on after the loss of synchronism and the restart from the stop
///   position are a rule fitted to the measured end cylinders.
/// - One step per cylinder: assumed.
/// - Step settle 15 ms: assumed. A PC-9801VM2 reads 19 ms after the last
///   step, which bounds it from above.
/// - Head load settle 12 ms: bounded by a PC-9801VM2 with HLT=01h. Its first
///   READ ID after a seek misses an ID 11.1 ms after the start of the head
///   load and reads an ID 12.9 ms after it.
/// - Last cylinder 83: an assumption.
pub const FD1155D: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 166_666_000,
    double_density_revolution_nanoseconds: 166_666_000,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 1_000_000_000,
    high_density_bits_per_second: 500_000,
    double_density_bits_per_second: 300_000,
    rotor_step_time_nanoseconds: 2_900_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 15_000_000,
    head_load_settle_nanoseconds: 12_000_000,
    last_cylinder: 83,
};

/// [`FD1155D`] mechanism with two spindle speeds. High density turns the disk
/// at 360 rpm for 500 kbit/s in MFM. Double density turns it at 300 rpm for
/// 250 kbit/s in MFM, and one revolution then holds 6250 bytes.
pub const FD1155D_DUAL_SPEED: DriveModel = DriveModel {
    double_density_revolution_nanoseconds: 200_000_000,
    double_density_bits_per_second: 250_000,
    ..FD1155D
};
