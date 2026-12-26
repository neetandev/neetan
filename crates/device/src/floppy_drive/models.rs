//! Constants of the floppy drive models.

use super::DriveModel;

/// NEC FD1155D 5.25-inch dual mode drive.
///
/// - Revolution: the median measured on a PC-9801VM2 (360.01 rpm). High
///   capacity media take the same revolution time.
/// - Spin-up 500 ms and coast-down 1 s: assumed typical values of a
///   5.25-inch drive.
/// - Disk type sense: none. The host alone selects the speed.
/// - Signal hold 0: assumed.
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
    high_capacity_revolution_nanoseconds: 166_666_000,
    double_density_revolution_nanoseconds: 166_666_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 1_000_000_000,
    signal_hold_nanoseconds: 0,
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

/// TEAC FD-235HG 3.5-inch 3-mode drive, measured on one drive.
///
/// - Revolution: nominal values. A 2HD disk measures 361.33 rpm in the 360 rpm
///   mode and 301.11 rpm in the 300 rpm mode. A 2DD disk measures 301.0 to
///   301.1 rpm in both modes.
/// - Disk type sense: measured. The drive turns at 360 rpm only with a 2HD disk.
/// - Signal hold 484.2 ms: the measured median from a motor start to the first
///   index and read data signals. A speed change holds them back as long. The
///   disk has full speed when they return.
/// - Spin-up 47 ms and coast-down 60 ms: derived from the index phase after a
///   restart, which is known only modulo one revolution. Half of the restarts
///   lie within 5 ms of these linear ramps and most others start later.
///   Coast-down times from 40 to 70 ms fit nearly as well with a spin-up about
///   14 ms shorter than the coast-down.
/// - Bit rates: data sheet values.
/// - Rotor step time 2.26 ms: measured. 40 steps from rest arrive at 2.27 ms
///   and slower, and in 7 of 8 runs at 2.26 ms. The data sheet gives 3 ms.
/// - Faster steps deviate from the model. The end of 40 steps varies at 2.23
///   to 2.25 ms. The drive ends after 2 to 6 cylinders at 2.0 to 2.2 ms, after
///   10 to 15 at 1.6 ms, after 2 to 4 at 1.65 to 1.7 ms and 1.05 to 1.1 ms, and
///   after 1 to 8 at 0.8 to 0.9 ms. At most other periods from 0.95 to 1.95 ms
///   it ends after 20. The model ends after 36 at 2 ms and after 19 at 1 ms.
/// - Phase count 2 and one step per cylinder: a choice. Seeks at 2.1 ms support
///   it. They end on cylinder 1 after an odd and on cylinder 2 after an even
///   number of steps. Seeks at 2.0 and 1.5 ms do not follow this rule.
/// - Step settle 14.6 ms: measured. The read data returns 14.3 to 14.8 ms after
///   the last step and is free of errors from then on. The data sheet gives
///   15 ms.
/// - Head load settle 0: the inserted disk keeps the heads loaded.
/// - Last cylinder 81: measured.
pub const FD235HG: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 166_666_000,
    high_capacity_revolution_nanoseconds: 200_000_000,
    double_density_revolution_nanoseconds: 200_000_000,
    senses_disk_type: true,
    spin_up_nanoseconds: 47_000_000,
    coast_down_nanoseconds: 60_000_000,
    signal_hold_nanoseconds: 484_200_000,
    high_density_bits_per_second: 500_000,
    double_density_bits_per_second: 250_000,
    rotor_step_time_nanoseconds: 2_260_000,
    stepper_phase_count: 2,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 14_600_000,
    head_load_settle_nanoseconds: 0,
    last_cylinder: 81,
};
