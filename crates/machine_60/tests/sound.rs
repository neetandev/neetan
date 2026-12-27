//! Sound tests: the AY-3-8910 on the mkII, the YM2203 (OPN) on the SR, the SR
//! FM timer interrupt path, and the joystick read through the PSG port A.

use common::{JoystickState, Machine};
use device::upd7752::Upd7752;
use machine_60::{Pc6000Bus, Pc6000Model};
use step_synthesis::{Clock, Rate, StereoMixer};
use test_support::fm::{OPN_RESTART, assert_crossfade_changes_the_sound};

mod harness;
use harness::{build_machine, fire_next_event, run_bus_cycles};

/// Programs an SSG square-wave tone on channel A through the address/data pair
/// at `0xA0`/`0xA1` (shared by the AY-3-8910 and the YM2203 SSG block).
fn program_ssg_tone(bus: &mut Pc6000Bus) {
    let tone: [(u8, u8); 4] = [
        (0x00, 0xFE), // channel A period, fine
        (0x01, 0x00), // channel A period, coarse
        (0x07, 0x3E), // mixer: tone A enabled (bit 0 clear), rest off
        (0x08, 0x0F), // channel A amplitude, fixed maximum
    ];
    for (register, value) in tone {
        bus.io_write(0xA0, register);
        bus.io_write(0xA1, value);
    }
}

fn has_audio(bus: &mut Pc6000Bus) -> bool {
    bus.set_current_cycle(400_000);
    let mut output = vec![0.0f32; 1024 * 2];
    bus.generate_audio_samples(1.0, &mut output);
    output.iter().any(|&sample| sample != 0.0)
}

/// Uploads one voiced parameter frame through the uPD7752 ports (0xE0-0xE3).
fn upload_voice_frame(bus: &mut Pc6000Bus) {
    bus.io_write(0xE2, 0x00); // mode: 10 ms/frame, normal speed
    bus.io_write(0xE3, 0xFE); // external-message command
    for byte in [0x08u8, 0x55, 0x55, 0x55, 0x55, 0x55, 0xF4] {
        bus.io_write(0xE0, byte);
    }
}

#[test]
fn ay_ssg_tone_produces_audio() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2);
    program_ssg_tone(&mut machine.bus);
    assert!(has_audio(&mut machine.bus), "AY SSG tone produced silence");
}

#[test]
fn ay_is_silent_when_all_channels_disabled() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2);
    let bus = &mut machine.bus;
    // Disable every tone and noise channel and zero the amplitudes.
    for (register, value) in [(0x07u8, 0xFFu8), (0x08, 0x00), (0x09, 0x00), (0x0A, 0x00)] {
        bus.io_write(0xA0, register);
        bus.io_write(0xA1, value);
    }
    assert!(!has_audio(bus), "a fully disabled AY produced output");
}

#[test]
fn ay_joystick_reads_through_port_a() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2);
    let bus = &mut machine.bus;

    bus.set_joystick(
        0,
        JoystickState {
            left: true,
            ..Default::default()
        },
    );

    // Address SSG register 0x0E (port A), then read it back at the data port.
    bus.io_write(0xA0, 0x0E);
    let value = bus.io_read(0xA2).0;
    assert_eq!(value & 0x04, 0, "left direction reads active-low");
    assert_ne!(value & 0x01, 0, "an unpressed direction stays high");
}

#[test]
fn mk2_voice_synthesizer_produces_audio() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2);
    upload_voice_frame(&mut machine.bus);
    assert!(
        has_audio(&mut machine.bus),
        "the uPD7752 produced no voice audio"
    );
}

#[test]
fn sr_voice_synthesizer_produces_audio() {
    let mut machine = build_machine(Pc6000Model::Pc6601Sr);
    upload_voice_frame(&mut machine.bus);
    assert!(
        has_audio(&mut machine.bus),
        "the uPD7752 produced no voice audio on the SR"
    );
}

/// Parameter frame with impulses and slow changes of the filter.
const SPEECH_FRAME: [u8; 7] = [0x09, 0x55, 0x55, 0x55, 0x55, 0x55, 0xF3];

/// Speaks `frames` frames with a polling host. The host writes each frame 400 cycles after its
/// request. Returns the output of the bus and the cycles of the writes.
fn speak(bus: &mut Pc6000Bus, frames: usize) -> (Vec<f32>, Vec<u64>) {
    /// Cycles between two polls of the status register.
    const POLL_CYCLES: u64 = 50;
    /// Polls in a block of the audio output.
    const BLOCK_POLLS: u64 = 400;
    /// Polls until the host writes a requested frame.
    const LATENCY_POLLS: u64 = 8;
    let mut output = Vec::new();
    let mut writes = Vec::new();
    let mut requested_polls = 0;
    let mut polls = 0;
    while writes.len() < frames {
        if bus.io_read(0xE0).0 & 0x40 != 0 {
            requested_polls += 1;
        }
        if requested_polls > LATENCY_POLLS {
            requested_polls = 0;
            writes.push(bus.current_cycle());
            for byte in SPEECH_FRAME {
                bus.io_write(0xE0, byte);
            }
        }
        run_bus_cycles(bus, POLL_CYCLES);
        polls += 1;
        if polls % BLOCK_POLLS == 0 {
            read_audio(bus, &mut output);
        }
    }
    read_audio(bus, &mut output);
    (output, writes)
}

/// Appends the audio up to the current cycle.
fn read_audio(bus: &mut Pc6000Bus, output: &mut Vec<f32>) {
    let mut buffer = [0.0; 4_096];
    let count = bus.generate_audio_samples(1.0, &mut buffer);
    output.extend_from_slice(&buffer[..count]);
}

#[test]
fn voice_frames_are_continuous_and_exact_in_time() {
    /// Level of the voice in the mix of the machine.
    const VOICE_LEVEL: f32 = 0.4;
    for model in [
        Pc6000Model::Pc6001Mk2,
        Pc6000Model::Pc6601,
        Pc6000Model::Pc6001Mk2Sr,
        Pc6000Model::Pc6601Sr,
    ] {
        let mut machine = build_machine(model);
        let bus = &mut machine.bus;
        bus.set_current_cycle(1_234);
        bus.io_write(0xE2, 0x00);
        bus.io_write(0xE3, 0xFE);
        let (output, writes) = speak(bus, 20);

        // A frame lasts 10 ms. The host needs between 400 and 450 cycles after it.
        let frame_cycles = u64::from(bus.cpu_clock_hz()) / 100;
        for pair in writes.windows(2) {
            let latency = pair[1] - pair[0] - frame_cycles;
            assert!((400..=450).contains(&latency), "{latency}");
        }

        // The output equals a chip that gets the writes at the same cycles.
        let clock = Clock::new(Rate::from_hertz(bus.cpu_clock_hz()));
        let mut voice = Upd7752::new(clock);
        voice.write(2, 0x00, 1_234);
        voice.write(3, 0xFE, 1_234);
        for cycle in writes {
            voice.arm_request();
            for byte in SPEECH_FRAME {
                voice.write(0, byte, cycle);
            }
        }
        let mut mixer = StereoMixer::default();
        mixer.open_block(clock.time(bus.current_cycle()));
        voice.write_sound(&mut mixer, VOICE_LEVEL);
        let mut expected = vec![0.0; output.len()];
        assert_eq!(mixer.read(1.0, &mut expected), output.len());
        for (output, expected) in output.iter().zip(&expected) {
            assert!((output - expected).abs() < 1e-5);
        }

        // The speech has no gap after its first 20 ms.
        let speech = &output[2_000..];
        assert!(speech.iter().any(|sample| *sample > 0.1));
        assert!(
            speech
                .chunks(64)
                .all(|part| part.iter().any(|sample| *sample != 0.0))
        );
    }
}

#[test]
fn restored_machine_continues_the_voice_bit_identically() {
    let mut original = build_machine(Pc6000Model::Pc6001Mk2);
    original.bus.io_write(0xE2, 0x00);
    original.bus.io_write(0xE3, 0xFE);
    speak(&mut original.bus, 5);
    // The state lies in the middle of a frame.
    run_bus_cycles(&mut original.bus, 10_000);
    let snapshot = original.capture_state().expect("the state is captured");

    let mut restored = build_machine(Pc6000Model::Pc6001Mk2);
    restored
        .restore_state(&snapshot)
        .expect("the state is restored");
    let expected = speak(&mut original.bus, 5);
    assert!(expected.0.iter().any(|sample| *sample > 0.1));
    assert_eq!(speak(&mut restored.bus, 5), expected);
}

#[test]
fn stopped_voice_leaves_silence() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2);
    let bus = &mut machine.bus;
    bus.io_write(0xE2, 0x00);
    bus.io_write(0xE3, 0xFE);
    speak(bus, 5);
    bus.io_write(0xE3, 0xFF);
    // The present frame and the delay of the mixer last less than 15 ms.
    run_bus_cycles(bus, 60_000);
    read_audio(bus, &mut Vec::new());
    run_bus_cycles(bus, 60_000);
    let mut output = Vec::new();
    read_audio(bus, &mut output);
    assert!(output.iter().all(|sample| *sample == 0.0));
}

#[test]
fn pc6001_has_no_voice_synthesizer() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    // The base machine has no uPD7752; writing the voice ports does nothing.
    upload_voice_frame(&mut machine.bus);
    assert!(
        !has_audio(&mut machine.bus),
        "the base PC-6001 unexpectedly produced voice audio"
    );
}

#[test]
fn sr_ym2203_ssg_tone_produces_audio() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2Sr);
    program_ssg_tone(&mut machine.bus);
    assert!(
        has_audio(&mut machine.bus),
        "YM2203 SSG tone produced silence"
    );
}

#[test]
fn sr_ym2203_status_read_responds() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2Sr);
    let bus = &mut machine.bus;
    bus.set_current_cycle(400_000);
    // The status port reports the chip is idle (busy bit clear), not open bus.
    assert_eq!(bus.io_read(0xA0).0 & 0x80, 0);
}

#[test]
fn sr_ym2203_joystick_reads_through_the_ssg_port() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2Sr);
    let bus = &mut machine.bus;

    bus.set_joystick(
        0,
        JoystickState {
            trigger1: true,
            ..Default::default()
        },
    );

    bus.io_write(0xA0, 0x0E);
    let value = bus.io_read(0xA2).0;
    assert_eq!(value & 0x10, 0, "trigger 1 reads active-low");
    assert_ne!(value & 0x01, 0, "an unpressed direction stays high");
}

#[test]
fn sr_ym2203_timer_a_overflow_is_status_only_not_an_interrupt() {
    let mut machine = build_machine(Pc6000Model::Pc6001Mk2Sr);
    let bus = &mut machine.bus;

    // Program the sound interrupt vector slot (source index 3 -> port 0xBB) so a
    // stray FM interrupt would surface as this vector if one were ever routed.
    bus.io_write(0xBB, 0x8C);

    // Load YM2203 timer A with a short period and enable its overflow IRQ.
    for (register, value) in [(0x24u8, 0xFFu8), (0x25, 0x03), (0x27, 0x05)] {
        bus.io_write(0xA0, register);
        bus.io_write(0xA1, value);
    }

    // Pump events. The YM2203 /IRQ pin is not wired to the CPU on the PC-6001,
    // so the timer A overflow must never deliver an interrupt.
    for _ in 0..2000 {
        assert_ne!(
            fire_next_event(bus),
            Some(0x8C),
            "the YM2203 timer A overflow was wrongly routed as an interrupt"
        );
    }

    // The overflow is observable only through the status register (bit 0).
    assert_ne!(
        bus.io_read(0xA0).0 & 0x01,
        0,
        "the YM2203 timer A overflow flag was not set in the status register"
    );
}

#[test]
fn psg_port_b_selects_the_joystick() {
    const DIRECTIONS_AND_BUTTONS: u8 = 0x3F;
    const PORT_B_AS_INPUT: u8 = 0x3F;
    const PORT_B_AS_OUTPUT: u8 = 0xBF;

    for model in [Pc6000Model::Pc6001Mk2, Pc6000Model::Pc6001Mk2Sr] {
        let mut machine = build_machine(model);
        let bus = &mut machine.bus;
        bus.set_joystick(
            0,
            JoystickState {
                left: true,
                ..Default::default()
            },
        );
        bus.set_joystick(
            1,
            JoystickState {
                up: true,
                ..Default::default()
            },
        );

        for (mixer, port_b, expected) in [
            (PORT_B_AS_OUTPUT, 0x40, 0x3B),
            (PORT_B_AS_OUTPUT, 0x00, 0x3E),
            (PORT_B_AS_INPUT, 0x00, 0x3B),
        ] {
            for (register, value) in [(0x07, mixer), (0x0F, port_b)] {
                bus.io_write(0xA0, register);
                bus.io_write(0xA1, value);
            }
            bus.io_write(0xA0, 0x0E);
            assert_eq!(
                bus.io_read(0xA2).0 & DIRECTIONS_AND_BUTTONS,
                expected,
                "{model:?} mixer {mixer:#04X} port B {port_b:#04X}"
            );
        }
    }
}

/// Verifies that the machine passes the key-on crossfade to its FM chip.
#[test]
fn the_crossfade_reaches_the_fm_chip() {
    assert_crossfade_changes_the_sound("FM", |enabled| {
        let mut machine = build_machine(Pc6000Model::Pc6001Mk2Sr);
        machine.set_fm_crossfade(enabled);
        let clock_hz = machine.cpu_clock_hz();
        OPN_RESTART.play(
            &mut machine,
            clock_hz,
            |machine, cycle, (register, value)| {
                machine.bus.set_current_cycle(cycle);
                machine.bus.io_write(0xA0, register);
                machine.bus.io_write(0xA1, value);
            },
            |machine, cycle, output| {
                machine.bus.set_current_cycle(cycle);
                machine.generate_audio_samples(1.0, output)
            },
        )
    });
}
