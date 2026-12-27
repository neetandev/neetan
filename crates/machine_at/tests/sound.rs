//! Sound test of the FM chip of the Sound Blaster 16.

#[path = "common/harness.rs"]
mod harness;

use common::{Bus, Machine};
use harness::machine_for_model;
use machine_at::AtModel;
use test_support::fm::{OPL_RESTART, assert_crossfade_changes_the_sound};

/// Verifies that the machine passes the key-on crossfade to its FM chip.
#[test]
fn the_crossfade_reaches_the_fm_chip() {
    assert_crossfade_changes_the_sound("FM", |enabled| {
        let mut machine = machine_for_model(AtModel::At486Dx50);
        machine.set_fm_crossfade(enabled);
        let clock_hz = machine.cpu_clock_hz();
        OPL_RESTART.play(
            &mut machine,
            clock_hz,
            |machine, cycle, (register, value)| {
                machine.bus.set_current_cycle(cycle);
                machine.bus.io_write_byte(0x388, register);
                machine.bus.io_write_byte(0x389, value);
            },
            |machine, cycle, output| {
                machine.bus.set_current_cycle(cycle);
                machine.generate_audio_samples(1.0, output)
            },
        )
    });
}
