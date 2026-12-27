//! Sound board integration tests: OPNA FM synthesis and the Timer A interrupt
//! gated by the FM interrupt mask, driven through the public bus surface.

use common::{Bus, Machine};
use device::opn_fm::{OpnChip, Ym2608};
use machine_88va::Pc88VaMachine;
use step_synthesis::Delay;
use test_support::{
    fm::{
        OPN_HOLD, OPN_MUTE, OPN_RESTART, OPN_TONE, OPN_UNMUTE, assert_crossfade_changes_the_sound,
    },
    sound::{assert_common_delay, step_delay, stream_edge},
};

#[path = "common/harness.rs"]
mod harness;
use harness::*;

/// Writes one OPNA low-bank register through ports 0x044/0x045.
fn opn_write(machine: &mut Pc88VaMachine, register: u8, value: u8) {
    machine.bus.io_write_byte(0x044, register);
    machine.bus.io_write_byte(0x045, value);
}

#[test]
fn fm_register_sequence_produces_non_silent_audio() {
    let mut machine = machine();
    // A minimal FM key-on on channel 0: set an operator total level and key it.
    opn_write(&mut machine, 0x30, 0x00); // DT/MULT
    opn_write(&mut machine, 0x40, 0x00); // TL = 0 (loudest)
    opn_write(&mut machine, 0x5C, 0x1F); // RR
    opn_write(&mut machine, 0xA0, 0x00); // F-number low
    opn_write(&mut machine, 0xA4, 0x22); // block / F-number high
    opn_write(&mut machine, 0x28, 0xF0); // key on, channel 0, all operators

    // Advance so the chip accrues samples, then render a buffer.
    machine.run_for(200_000);
    let mut output = vec![0.0f32; 2048];
    let written = machine.generate_audio_samples(1.0, &mut output);
    assert_eq!(written, output.len());
    assert!(
        output.iter().any(|sample| sample.abs() > 0.0),
        "the FM voice should produce non-silent output"
    );
}

#[test]
fn opna_timer_a_raises_irq12_when_unmasked() {
    let mut machine = machine();

    // Unmask the cascade (master IR7) and the sound line (slave IR4).
    machine.bus.io_write_byte(0x18A, 0x7F);
    machine.bus.io_write_byte(0x186, 0xEF);
    // FM interrupt mask open: system port 0x032 bit 7 clear (the reset default).

    // Timer A: shortest period (NA = 0x3FF), load + enable timer A IRQ.
    opn_write(&mut machine, 0x24, 0xFF);
    opn_write(&mut machine, 0x25, 0x03);
    opn_write(&mut machine, 0x27, 0x05);

    let mut cycle = machine.bus.current_cycle();
    let limit = cycle + 5_000_000;
    let mut fired = false;
    while cycle < limit {
        cycle += 64;
        machine.bus.set_current_cycle(cycle);
        if machine.bus.has_irq() {
            fired = true;
            break;
        }
    }
    assert!(fired, "timer A should raise the OPNA interrupt");
    // Slave IR4 acknowledges as vector 0x14.
    assert_eq!(machine.bus.acknowledge_irq(), 0x14);
}

#[test]
fn fm_interrupt_mask_gates_irq12() {
    let mut machine = machine();
    machine.bus.io_write_byte(0x18A, 0x7F);
    machine.bus.io_write_byte(0x186, 0xEF);
    // Mask the FM interrupt (port 0x032 bit 7 set).
    machine.bus.io_write_byte(0x032, 0x80);

    opn_write(&mut machine, 0x24, 0xFF);
    opn_write(&mut machine, 0x25, 0x03);
    opn_write(&mut machine, 0x27, 0x05);

    let mut cycle = machine.bus.current_cycle();
    for _ in 0..20_000 {
        cycle += 64;
        machine.bus.set_current_cycle(cycle);
    }
    assert!(
        !machine.bus.has_irq(),
        "a masked FM interrupt must not surface"
    );
    // Opening the mask now surfaces the pending timer interrupt.
    machine.bus.io_write_byte(0x032, 0x00);
    assert!(machine.bus.has_irq());
    assert_eq!(machine.bus.acknowledge_irq(), 0x14);
}

/// Input clock of the YM2608 in Hz.
const OPNA_INPUT_CLOCK_HZ: u64 = 7_987_200;

/// Applies the register writes at their cycles and returns the left side of the sound up to `end`.
/// The host reads the sound every 5 ms.
fn play_writes(machine: &mut Pc88VaMachine, changes: &[(u64, &[(u8, u8)])], end: u64) -> Vec<f32> {
    let block_cycles = u64::from(machine.bus.clock_config().main_clock_hz) / 200;
    let mut left = Vec::new();
    let mut read = |machine: &mut Pc88VaMachine, cycle: u64| {
        machine.bus.set_current_cycle(cycle);
        let mut output = [0.0; 4_096];
        let count = machine.generate_audio_samples(1.0, &mut output);
        left.extend(output[..count].iter().step_by(2));
    };
    let mut next_read = block_cycles;
    for &(cycle, writes) in changes.iter().chain(&[(end, &[][..])]) {
        while next_read <= cycle {
            read(machine, next_read);
            next_read += block_cycles;
        }
        machine.bus.set_current_cycle(cycle);
        for &(register, value) in writes {
            opn_write(machine, register, value);
        }
    }
    read(machine, end);
    left
}

#[test]
fn all_sources_have_the_common_delay() {
    let delay = Delay::default().frames();
    let mut machine = machine();
    let main_clock_hz = u64::from(machine.bus.clock_config().main_clock_hz);
    let millisecond = main_clock_hz / 1_000;
    let [fm_start, ssg_start] = [20 * millisecond + 5, 40 * millisecond + 11];
    let changes: [(u64, &[(u8, u8)]); 7] = [
        (0, &OPN_TONE),
        (0, &[(0x07, 0x3F)]),
        (10 * millisecond, &OPN_HOLD),
        (fm_start, &OPN_UNMUTE),
        (30 * millisecond, &OPN_MUTE),
        (ssg_start, &[(0x08, 0x0F)]),
        (50 * millisecond, &[(0x08, 0x00)]),
    ];
    let left = play_writes(&mut machine, &changes, 80 * millisecond);
    let fm_edge = stream_edge(
        fm_start,
        main_clock_hz,
        u64::from(<Ym2608 as OpnChip>::FIRST_SAMPLE_CLOCKS),
        u64::from(Ym2608::new().sample_clocks()),
        OPNA_INPUT_CLOCK_HZ,
    );
    let ssg_edge = ssg_start as f64 * 48_000.0 / main_clock_hz as f64;
    let delays = [
        ("FM", step_delay(&left, fm_edge, delay)),
        ("SSG", step_delay(&left, ssg_edge, delay)),
    ];
    assert_common_delay(&delays, delay);
}

/// Verifies that the machine passes the key-on crossfade to its FM chip.
#[test]
fn the_crossfade_reaches_the_fm_chip() {
    assert_crossfade_changes_the_sound("FM", |enabled| {
        let mut machine = machine();
        machine.set_fm_crossfade(enabled);
        let clock_hz = machine.cpu_clock_hz();
        OPN_RESTART.play(
            &mut machine,
            clock_hz,
            |machine, cycle, (register, value)| {
                machine.bus.set_current_cycle(cycle);
                opn_write(machine, register, value);
            },
            |machine, cycle, output| {
                machine.bus.set_current_cycle(cycle);
                machine.generate_audio_samples(1.0, output)
            },
        )
    });
}
