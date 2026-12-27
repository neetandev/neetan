//! Integration tests for the FM Towns sound path: the OPN2 FM chip mixing into
//! the audio buffer, and the RF5C68 PCM banked wave-RAM window.

#[path = "common/harness.rs"]
mod harness;

use common::{Bus, Machine};
use harness::machine_mx;
use test_support::fm::{OPN_RESTART, assert_crossfade_changes_the_sound};

/// The RF5C68 wave-RAM window base in the 32-bit memory map.
const PCM_WAVE_WINDOW: u32 = 0xC220_0000;
/// RF5C68 control register (bit 6 clear selects the wave-RAM window bank).
const PCM_CONTROL_PORT: u16 = 0x04F7;

/// Sound mute latch. Bit 1 gates the FM chip.
const SOUND_MUTE_PORT: u16 = 0x04D5;
/// Audio output control register. Bit 6 is the master enable.
const AUDIO_CONTROL_PORT: u16 = 0x04EC;

/// Programs a maximal-attack 4-operator tone on OPN2 channel 0 through the sound
/// ports and keys it on.
fn play_fm_tone(bus: &mut impl Bus) {
    let mut fm_write = |register: u8, data: u8| {
        bus.io_write_byte(0x04D8, register);
        bus.io_write_byte(0x04DA, data);
    };
    fm_write(0xB0, 0x07); // algorithm 7 (all operators carriers)
    for op_offset in [0x00u8, 0x04, 0x08, 0x0C] {
        fm_write(0x30 + op_offset, 0x01); // DT=0, MUL=1
        fm_write(0x40 + op_offset, 0x00); // TL=0 (max volume)
        fm_write(0x50 + op_offset, 0x1F); // KS=0, AR=31
        fm_write(0x60 + op_offset, 0x00);
        fm_write(0x70 + op_offset, 0x00);
        fm_write(0x80 + op_offset, 0x0F); // SL=0, RR=15
        fm_write(0x90 + op_offset, 0x00);
    }
    fm_write(0xA4, 0x22); // block 4, F-num high
    fm_write(0xA0, 0x69); // F-num low
    fm_write(0xB4, 0xC0); // pan L+R
    fm_write(0x28, 0xF0); // key on all operators, channel 0
}

/// Confirms that a keyed tone mixes into the audio output. Exercises the whole
/// path: I/O dispatch (0x04D8/0x04DA) -> OpnFm -> the bus audio mixer.
#[test]
fn fm_tone_mixes_into_output() {
    let mut machine = machine_mx();

    // Enable the output path like real software does: audio-out master enable
    // (0x04EC bit 6) and the FM side of the mute latch (0x04D5 bit 1).
    machine.bus.io_write_byte(AUDIO_CONTROL_PORT, 0x40);
    machine.bus.io_write_byte(SOUND_MUTE_PORT, 0x03);
    play_fm_tone(&mut machine.bus);

    // Advance time so the keyed tone rings, then mix an audio frame.
    machine.run_for(2_000_000);
    let mut output = vec![0.0f32; 960];
    let written = machine.generate_audio_samples(1.0, &mut output);
    assert_eq!(written, output.len());
    assert!(
        output.iter().any(|&sample| sample.abs() > 1.0e-4),
        "the keyed FM tone produced no audible samples"
    );
}

/// Both gates of the FM sound act at the cycle of their write, also inside of an audio block. The FM
/// chip is silent until both gates are open.
#[test]
fn fm_gates_act_at_the_cycle_of_the_write() {
    const PART_CYCLES: u64 = 400_000;
    /// Common delay of all sound sources and the length of a transition around it in frames.
    const DELAY: usize = 47;
    const TRANSITION: usize = 48;
    let mut machine = machine_mx();
    play_fm_tone(&mut machine.bus);
    let start_cycle = machine.bus.current_cycle();
    let writes = [
        (AUDIO_CONTROL_PORT, 0x40, false),
        (SOUND_MUTE_PORT, 0x02, true),
        (SOUND_MUTE_PORT, 0x01, false),
        (SOUND_MUTE_PORT, 0x03, true),
        (AUDIO_CONTROL_PORT, 0x00, false),
    ];
    let cycles_per_frame = machine.cpu_clock_hz() / 48_000.0;
    let frame_of = |cycle: u64| (cycle as f64 / cycles_per_frame) as usize;
    let mut parts = vec![(frame_of(start_cycle), false)];
    for (port, value, is_audible) in writes {
        machine.run_for(PART_CYCLES);
        parts.push((frame_of(machine.bus.current_cycle()), is_audible));
        machine.bus.io_write_byte(port, value);
    }
    machine.run_for(PART_CYCLES);
    parts.push((frame_of(machine.bus.current_cycle()) - DELAY, false));

    let mut output = vec![0.0f32; 96_000];
    machine.generate_audio_samples(1.0, &mut output);
    for part in parts.windows(2) {
        let [(start, is_audible), (end, _)] = part else {
            unreachable!()
        };
        let frames = &output[2 * (start + DELAY + TRANSITION)..2 * (end + DELAY - TRANSITION)];
        let peak = frames
            .iter()
            .fold(0.0, |peak: f32, sample| peak.max(sample.abs()));
        assert_eq!(peak > 0.1, *is_audible, "{part:?}: {peak}");
        assert!(*is_audible || peak < 1.0e-6, "{part:?}: {peak}");
    }
}

/// The RF5C68 wave RAM is reached through a 4 KB memory-mapped window whose bank
/// is selected by the control register. Writing and reading the window round-trips
/// per bank, and switching banks exposes independent storage: this covers the
/// bus's memory-mapped PCM window interception and the chip's bank latch.
#[test]
fn pcm_wave_ram_window_round_trips_per_bank() {
    let mut machine = machine_mx();

    // Bank 0: write a pattern through the window and read it back.
    machine.bus.io_write_byte(PCM_CONTROL_PORT, 0x00);
    for offset in 0..16u32 {
        machine
            .bus
            .write_byte(PCM_WAVE_WINDOW + offset, (offset as u8) ^ 0x3C);
    }
    for offset in 0..16u32 {
        assert_eq!(
            machine.bus.read_byte(PCM_WAVE_WINDOW + offset),
            (offset as u8) ^ 0x3C
        );
    }

    // Bank 1 is independent storage: writing it does not disturb bank 0.
    machine.bus.io_write_byte(PCM_CONTROL_PORT, 0x01);
    machine.bus.write_byte(PCM_WAVE_WINDOW, 0xA5);
    assert_eq!(machine.bus.read_byte(PCM_WAVE_WINDOW), 0xA5);

    // Back to bank 0: the original pattern (offset ^ 0x3C) survived the switch.
    machine.bus.io_write_byte(PCM_CONTROL_PORT, 0x00);
    for offset in 0..16u32 {
        assert_eq!(
            machine.bus.read_byte(PCM_WAVE_WINDOW + offset),
            (offset as u8) ^ 0x3C
        );
    }
}

/// Verifies that the machine passes the key-on crossfade to its FM chip.
#[test]
fn the_crossfade_reaches_the_fm_chip() {
    assert_crossfade_changes_the_sound("FM", |enabled| {
        let mut machine = machine_mx();
        machine.bus.io_write_byte(AUDIO_CONTROL_PORT, 0x40);
        machine.bus.io_write_byte(SOUND_MUTE_PORT, 0x03);
        machine.set_fm_crossfade(enabled);
        let clock_hz = machine.cpu_clock_hz();
        OPN_RESTART.play(
            &mut machine,
            clock_hz,
            |machine, cycle, (register, value)| {
                machine.bus.set_current_cycle(cycle);
                machine.bus.io_write_byte(0x04D8, register);
                machine.bus.io_write_byte(0x04DA, value);
            },
            |machine, cycle, output| {
                machine.bus.set_current_cycle(cycle);
                machine.generate_audio_samples(1.0, output)
            },
        )
    });
}
