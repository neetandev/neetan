//! Sound test of the YM2151.

#[path = "common/harness.rs"]
mod harness;

use common::{Bus, Machine};
use harness::{machine, write_byte};
use machine_x68k::X68kModel;
use test_support::fm::{OPM_RESTART, assert_crossfade_changes_the_sound};

/// Verifies that the machine passes the key-on crossfade to its FM chip.
#[test]
fn the_crossfade_reaches_the_fm_chip() {
    assert_crossfade_changes_the_sound("FM", |enabled| {
        let mut machine = machine(X68kModel::X68000);
        machine.set_fm_crossfade(enabled);
        let clock_hz = machine.cpu_clock_hz();
        OPM_RESTART.play(
            &mut machine,
            clock_hz,
            |machine, cycle, (register, value)| {
                machine.bus.set_current_cycle(cycle);
                write_byte(machine, 0xE90001, register);
                write_byte(machine, 0xE90003, value);
            },
            |machine, cycle, output| {
                machine.bus.set_current_cycle(cycle);
                machine.generate_audio_samples(1.0, output)
            },
        )
    });
}
