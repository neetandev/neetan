//! Constants of the floppy drive models.

use super::{DriveModel, TrackPitch};

/// NEC FD1155D 5.25-inch dual mode drive. The measured values come from one
/// drive of a PC-9801VM2.
///
/// - Revolution: the measured median (360.01 rpm). High capacity media take the
///   same revolution time.
/// - Disk type sense: none. The host alone selects the speed.
/// - Signal hold 403.5 ms: the measured median of 87 motor starts, which lie
///   between 399.3 and 407.4 ms. The time is the same after a pause of 3 ms and
///   of 3 s. READY, the index and the read data return together.
/// - Spin-up 10 ms and coast-down 1004 ms: the linear ramps that fit the index
///   phase after 80 motor pauses best, with a mean error of 3.7 ms. The
///   measurement gives a coast-down about 1000 ms longer than the spin-up. It
///   bounds the spin-up only by the full speed at the end of the signal hold.
/// - Bit rates: the nominal rates at 360 rpm.
/// - Rotor step time 2.88 ms: measured. The end cylinders of 71 of 72 fast seeks
///   over 1 to 40 cylinders give 2.867 to 2.890 ms. One seek ends one cylinder
///   short of the model.
/// - One step per cylinder: assumed.
/// - Phase count 4: assumed. It fits the measured loss of 4 cylinders after a seek
///   to cylinder 85.
/// - Last cylinder 82: measured. The head returns from seeks to the cylinders 79,
///   81 and 83 without a loss. The value 81 fits the measurement as well.
/// - Step settle 4.15 ms: measured. After a single step the drive misses an ID
///   4.04 ms and reads an ID 4.25 ms after the step pulse.
/// - Index gate after a step: none, measured. Index pulses count from 5.4 ms after
///   a step, the shortest time the measurement covers.
/// - Head load settle 7.1 ms: measured. After a rest with the head unloaded the
///   drive misses an ID 7.06 ms and reads an ID 7.16 ms after the command. After a
///   seek over ten cylinders it already reads an ID 6.11 ms after the command.
/// - Head lift 24 ms: measured. The drive reads at once when the head was unloaded
///   for 20 ms and needs the settle time after 28 ms.
pub const FD1155D: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 166_666_000,
    high_capacity_revolution_nanoseconds: 166_666_000,
    double_density_revolution_nanoseconds: 166_666_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 10_000_000,
    coast_down_nanoseconds: 1_004_000_000,
    signal_hold_nanoseconds: 403_500_000,
    high_density_bits_per_second: 500_000,
    double_density_bits_per_second: 300_000,
    rotor_step_time_nanoseconds: 2_880_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 4_150_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 7_100_000,
    head_lift_nanoseconds: 24_000_000,
    last_cylinder: 82,
    track_pitch: TrackPitch::Narrow,
};

/// [`FD1155D`] mechanism with two spindle speeds. High density turns the disk
/// at 360 rpm for 500 kbit/s in MFM. Double density turns it at 300 rpm for
/// 250 kbit/s in MFM, and one revolution then holds 6250 bytes. The signal hold
/// after a speed change is assumed to last as long as after a motor start.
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
/// - Phase count 2 and one step per cylinder: the data sheet gives a motor with 4
///   phases and 2 steps per cylinder. One step of the model covers both.
/// - Step settle 14.6 ms: measured. The read data returns 14.3 to 14.8 ms after
///   the last step and is free of errors from then on. The data sheet gives
///   15 ms.
/// - Ready signal after the signal hold: section 8.3.13 of the hardware
///   specification. It gives at most 505 ms.
/// - Index gate after a step: sections 8.3.9 and 8.3.10 of the hardware
///   specification. The index and the read data share the seek-complete gate.
///   The index therefore returns with the measured read data.
/// - Head load settle 0 and head lift 0: the inserted disk keeps the heads loaded.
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
    index_waits_for_step_settle: true,
    head_load_settle_nanoseconds: 0,
    head_lift_nanoseconds: 0,
    last_cylinder: 81,
    track_pitch: TrackPitch::Narrow,
};

/// [`FD235HG`] for disks that all have its track pitch. A disk with 40 cylinders
/// uses the first 40 cylinders of the drive.
pub const FD235HG_DISK_PITCH: DriveModel = DriveModel {
    track_pitch: TrackPitch::Disk,
    ..FD235HG
};

/// Y-E Data YD-580 5.25-inch drive with 40 cylinders.
///
/// - Revolution, bit rate, rotor step time 5 ms and step settle 15 ms: catalogue
///   values.
/// - The drive has no high density. Its high density fields have no use and hold
///   the double density values.
/// - Spin-up 400 ms: assumed, the data sheet value of drives of the same class.
/// - Phase count 4 and two steps per cylinder: assumed, the data sheet values of
///   drives of the same class.
/// - Head load settle 12 ms, head lift 0, coast-down 1 s, signal hold 0 and last
///   cylinder 41: assumed.
pub const YD580: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 200_000_000,
    high_capacity_revolution_nanoseconds: 200_000_000,
    double_density_revolution_nanoseconds: 200_000_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 400_000_000,
    coast_down_nanoseconds: 1_000_000_000,
    signal_hold_nanoseconds: 0,
    high_density_bits_per_second: 250_000,
    double_density_bits_per_second: 250_000,
    rotor_step_time_nanoseconds: 5_000_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 2,
    step_settle_nanoseconds: 15_000_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 12_000_000,
    head_lift_nanoseconds: 0,
    last_cylinder: 41,
    track_pitch: TrackPitch::Wide,
};

/// Y-E Data YD-625 3.5-inch drive with 40 cylinders.
///
/// - Revolution, bit rate, rotor step time 5 ms, step settle 30 ms and spin-up
///   400 ms: values of the Y-E Data YD-600 series data sheet.
/// - The drive has no high density. Its high density fields have no use and hold
///   the double density values.
/// - Head load settle 0 and head lift 0: assumed. The data sheet lists no head load
///   solenoid.
/// - Phase count 4, two steps per cylinder, coast-down 60 ms, signal hold 0 and
///   last cylinder 41: assumed.
pub const YD625: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 200_000_000,
    high_capacity_revolution_nanoseconds: 200_000_000,
    double_density_revolution_nanoseconds: 200_000_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 400_000_000,
    coast_down_nanoseconds: 60_000_000,
    signal_hold_nanoseconds: 0,
    high_density_bits_per_second: 250_000,
    double_density_bits_per_second: 250_000,
    rotor_step_time_nanoseconds: 5_000_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 2,
    step_settle_nanoseconds: 30_000_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 0,
    head_lift_nanoseconds: 0,
    last_cylinder: 41,
    track_pitch: TrackPitch::Wide,
};

/// Matsushita JU-312 3.5-inch drive with 40 cylinders.
///
/// - Revolution, bit rate, rotor step time 6 ms, step settle 15 ms and spin-up
///   500 ms: data sheet values.
/// - The drive has no high density. Its high density fields have no use and hold
///   the double density values.
/// - Head load settle 0 and head lift 0: assumed. The data sheet lists no head load
///   time.
/// - Phase count 4, two steps per cylinder, coast-down 60 ms, signal hold 0 and
///   last cylinder 41: assumed.
pub const JU312: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 200_000_000,
    high_capacity_revolution_nanoseconds: 200_000_000,
    double_density_revolution_nanoseconds: 200_000_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 60_000_000,
    signal_hold_nanoseconds: 0,
    high_density_bits_per_second: 250_000,
    double_density_bits_per_second: 250_000,
    rotor_step_time_nanoseconds: 6_000_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 2,
    step_settle_nanoseconds: 15_000_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 0,
    head_lift_nanoseconds: 0,
    last_cylinder: 41,
    track_pitch: TrackPitch::Wide,
};

/// Chinon F-353 3.5-inch drive with 80 cylinders.
///
/// - Revolution, bit rate, rotor step time 3 ms, step settle 15 ms and spin-up
///   500 ms: data sheet values of the Chinon F-354C, a drive of the same series.
/// - The drive has no high density. Its high density fields have no use and hold
///   the double density values.
/// - Phase count 4, one step per cylinder, coast-down 60 ms, head load settle 0,
///   head lift 0, signal hold 0 and last cylinder 81: assumed.
pub const F353: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 200_000_000,
    high_capacity_revolution_nanoseconds: 200_000_000,
    double_density_revolution_nanoseconds: 200_000_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 60_000_000,
    signal_hold_nanoseconds: 0,
    high_density_bits_per_second: 250_000,
    double_density_bits_per_second: 250_000,
    rotor_step_time_nanoseconds: 3_000_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 15_000_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 0,
    head_lift_nanoseconds: 0,
    last_cylinder: 81,
    track_pitch: TrackPitch::Narrow,
};

/// Sony MFD-11W 3.5-inch drive with 80 cylinders.
///
/// - Revolution, bit rate, rotor step time 6 ms and step settle 15 ms: values of
///   the Sony HB-F1XD service guide.
/// - The drive has no high density. Its high density fields have no use and hold
///   the double density values.
/// - Phase count 4, one step per cylinder, spin-up 500 ms, coast-down 60 ms, head
///   load settle 0, head lift 0, signal hold 0 and last cylinder 81: assumed.
pub const MFD11W: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 200_000_000,
    high_capacity_revolution_nanoseconds: 200_000_000,
    double_density_revolution_nanoseconds: 200_000_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 60_000_000,
    signal_hold_nanoseconds: 0,
    high_density_bits_per_second: 250_000,
    double_density_bits_per_second: 250_000,
    rotor_step_time_nanoseconds: 6_000_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 15_000_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 0,
    head_lift_nanoseconds: 0,
    last_cylinder: 81,
    track_pitch: TrackPitch::Narrow,
};

/// TEAC FD-55GFR 5.25-inch drive that turns every disk at 360 rpm.
///
/// - Revolution, phase count 4, one step per cylinder, step settle 15 ms and
///   spin-up 500 ms: data sheet values.
/// - Rotor step time 2.26 ms: assumed from the measured [`FD235HG`]. Both data
///   sheets give 3 ms. The PC-88VA2 steps with 2.56 ms per cylinder in its
///   48 TPI mode.
/// - Bit rates: the nominal rates at 360 rpm.
/// - Signal hold 510 ms: the data sheet average from motor on to ready. The index
///   and the read data stay false until the drive is ready.
/// - Head load settle 0 and head lift 0: the data sheet gives no head load
///   solenoid. The heads load when the door closes.
/// - Coast-down 1 s and last cylinder 83: assumed.
pub const FD55GFR: DriveModel = DriveModel {
    high_density_revolution_nanoseconds: 166_666_000,
    high_capacity_revolution_nanoseconds: 166_666_000,
    double_density_revolution_nanoseconds: 166_666_000,
    senses_disk_type: false,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 1_000_000_000,
    signal_hold_nanoseconds: 510_000_000,
    high_density_bits_per_second: 500_000,
    double_density_bits_per_second: 300_000,
    rotor_step_time_nanoseconds: 2_260_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 15_000_000,
    index_waits_for_step_settle: false,
    head_load_settle_nanoseconds: 0,
    head_lift_nanoseconds: 0,
    last_cylinder: 83,
    track_pitch: TrackPitch::Narrow,
};

/// [`FD55GFR`] mechanism with two spindle speeds. High density turns the disk
/// at 360 rpm for 500 kbit/s in MFM. Double density turns it at 300 rpm for
/// 250 kbit/s in MFM.
///
/// - Signal hold after a speed change: assumed to last the same 510 ms. The
///   data sheet gives 600 ms as its limit.
/// - Spin-up 500 ms: the data sheet value at 360 rpm. It gives 400 ms at
///   300 rpm.
pub const FD55GFR_DUAL_SPEED: DriveModel = DriveModel {
    double_density_revolution_nanoseconds: 200_000_000,
    double_density_bits_per_second: 250_000,
    ..FD55GFR
};
