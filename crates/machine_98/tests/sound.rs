//! Common delay of all sound sources of the PC-98 with every sound board that fits into one machine.

use std::f64::consts::TAU;

use common::{Bus, CpuMode, Machine, MachineModel, NoTrace};
use device::{
    cdrom::CdImage,
    opn_fm::{OpnChip, Ym2203, Ym2608, Ymf262},
};
use machine_98::{Pc98Machine, Pc9801Bus, pc9801vm_cpu};
use step_synthesis::Delay;
use test_support::{
    fm::{
        OPL_HOLD, OPL_MUTE, OPL_RESTART, OPL_TONE, OPL_UNMUTE, OPN_HOLD, OPN_MUTE, OPN_RESTART,
        OPN_TONE, OPN_UNMUTE, RestartedNote, assert_crossfade_changes_the_sound,
    },
    sound::{assert_common_delay, square_wave_delay, step_delay, stream_edge, time_shift},
};

/// Input clock of the YM2608 of the PC-9801-86 in Hz.
const OPNA_INPUT_CLOCK_HZ: u64 = 7_987_200;

/// Input clock of the YM2203 of the PC-9801-26K in Hz.
const OPN_INPUT_CLOCK_HZ: u64 = 3_993_600;

/// Input clock of the YMF262 of the Sound Blaster 16 in Hz.
const OPL3_INPUT_CLOCK_HZ: u64 = 14_318_181;

/// Sample rate of the PCM86 and the DSP in Hz.
const PCM_SAMPLE_RATE: f64 = 44_100.0;

/// Address of the DSP samples in RAM.
const DSP_SAMPLES_ADDRESS: u32 = 0x1_0000;

/// Number of DSP samples. They last 23 ms.
const DSP_SAMPLES: u16 = 1_000;

/// Number of PCM86 frames in the FIFO. They last 23 ms.
const PCM86_FRAMES: usize = 1_000;

/// Writes that set the full volume of the voice, switch the speaker of the DSP on, set its sample
/// rate and program DMA channel 3 for the samples.
const DSP_SETUP: [(u16, u8); 20] = [
    (0x24D2, 0x30),
    (0x25D2, 0xF8),
    (0x24D2, 0x31),
    (0x25D2, 0xF8),
    (0x24D2, 0x32),
    (0x25D2, 0xF8),
    (0x24D2, 0x33),
    (0x25D2, 0xF8),
    (0x2CD2, 0xD1),
    (0x2CD2, 0x41),
    (0x2CD2, (PCM_SAMPLE_RATE as u16 >> 8) as u8),
    (0x2CD2, PCM_SAMPLE_RATE as u16 as u8),
    (0x19, 0x00),
    (0x0D, DSP_SAMPLES_ADDRESS as u8),
    (0x0D, (DSP_SAMPLES_ADDRESS >> 8) as u8),
    (0x19, 0x00),
    (0x0F, (DSP_SAMPLES - 1) as u8),
    (0x0F, ((DSP_SAMPLES - 1) >> 8) as u8),
    (0x25, (DSP_SAMPLES_ADDRESS >> 16) as u8),
    (0x17, 0x43),
];

/// Writes of a single transfer of 8-bit unsigned mono samples after the unmask of DMA channel 3.
const DSP_TRANSFER: [(u16, u8); 5] = [
    (0x15, 0x03),
    (0x2CD2, 0xC0),
    (0x2CD2, 0x00),
    (0x2CD2, (DSP_SAMPLES - 1) as u8),
    (0x2CD2, ((DSP_SAMPLES - 1) >> 8) as u8),
];

/// Writes that set the full PCM86 volume, reset the FIFO, select 16-bit stereo frames and unmute.
const PCM86_SETUP: [(u16, u8); 5] = [
    (0xA466, 0xA0),
    (0xA468, 0x08),
    (0xA468, 0x00),
    (0xA46A, 0x30),
    (0xA66E, 0x00),
];

/// Writes that load the longest count into timer channel 1 of the beeper in mode 3. Its high part
/// lasts 27 ms.
const BEEPER_COUNT: [(u16, u8); 3] = [(0x77, 0x76), (0x73, 0x00), (0x73, 0x00)];

/// Writes of the mixer registers of the first two AMD-98 PSGs. Their port B drives the third PSG.
const AMD98_SETUP: [(u16, u8); 4] = [(0xD8, 0x07), (0xDA, 0xBF), (0xD9, 0x07), (0xDB, 0xBF)];

/// Change of the sound at a cycle.
#[derive(Clone)]
enum SoundChange {
    /// Writes to I/O ports.
    Ports(Vec<(u16, u8)>),
    /// Writes of registers of the YM2608 of the PC-9801-86.
    Opna(&'static [(u8, u8)]),
    /// Writes of registers of the YM2203 of the PC-9801-26K.
    Opn(&'static [(u8, u8)]),
    /// Writes of registers of the YMF262 of the Sound Blaster 16.
    Opl3(&'static [(u8, u8)]),
    /// Writes to the ports of the AMD-98.
    Amd98(Vec<(u16, u8)>),
    /// PLAY AUDIO of 2 sectors of the audio disc from sector 10 on. It starts 1024 cycles later.
    Cd,
}

/// Writes of a register of the third AMD-98 PSG through the parallel ports of the other two.
fn third_psg(register: u8, value: u8) -> Vec<(u16, u8)> {
    let mut writes = Vec::new();
    for (data, strobe) in [(register, 0x43), (value, 0x41)] {
        writes.extend([(0xD8, 0x0F), (0xDA, data)]);
        for control in [0x40, strobe, 0x40] {
            writes.extend([(0xD9, 0x0F), (0xDB, control)]);
        }
    }
    writes
}

/// Writes of register pairs to an address and a data port.
fn register_writes(writes: &[(u8, u8)], [address, data]: [u16; 2]) -> Vec<(u16, u8)> {
    writes
        .iter()
        .flat_map(|&(register, value)| [(address, register), (data, value)])
        .collect()
}

/// Sends an ATAPI PACKET command to the CD-ROM. The command acts 1024 cycles after the call.
fn send_atapi_packet(bus: &mut Pc9801Bus<NoTrace>, packet: &[u8; 12]) {
    for (port, value) in [(0x0648, 0xFE), (0x064A, 0xFF), (0x064E, 0xA0)] {
        bus.io_write_byte(port, value);
    }
    bus.set_current_cycle(bus.current_cycle() + 1_024);
    for pair in packet.as_chunks::<2>().0 {
        bus.io_write_word(0x0640, u16::from_le_bytes(*pair));
    }
}

/// Inserts an audio disc with a constant level and clears the unit attention of the insertion.
fn insert_audio_disc(bus: &mut Pc9801Bus<NoTrace>) {
    let cue = "FILE \"audio.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
    bus.insert_cdrom(CdImage::from_cue(cue, vec![0x20; 2_352 * 100]).unwrap());
    bus.io_write_byte(0x0432, 0x01);
    send_atapi_packet(bus, &[0x00; 12]);
    bus.set_current_cycle(bus.current_cycle() + 1_024);
    send_atapi_packet(bus, &[0x03, 0, 0, 0, 18, 0, 0, 0, 0, 0, 0, 0]);
    bus.set_current_cycle(bus.current_cycle() + 1_024);
    for _ in 0..9 {
        bus.io_read_word(0x0640);
    }
}

/// Applies the changes at their cycles and returns the left side of the sound up to `end`. The host
/// reads the sound every 5 ms.
fn play_changes(
    bus: &mut Pc9801Bus<NoTrace>,
    changes: &[(u64, SoundChange)],
    end: u64,
) -> Vec<f32> {
    let block_cycles = u64::from(bus.cpu_clock_hz()) / 200;
    let mut left = Vec::new();
    let mut read = |bus: &mut Pc9801Bus<NoTrace>, cycle: u64| {
        bus.set_current_cycle(cycle);
        let mut output = [0.0; 4_096];
        let count = bus.generate_audio_samples(1.0, &mut output);
        left.extend(output[..count].iter().step_by(2));
    };
    let mut next_read = block_cycles;
    let last = (end, SoundChange::Ports(Vec::new()));
    for (cycle, change) in changes.iter().chain([&last]) {
        while next_read <= *cycle {
            read(bus, next_read);
            next_read += block_cycles;
        }
        bus.set_current_cycle(*cycle);
        let writes = match change {
            SoundChange::Ports(writes) | SoundChange::Amd98(writes) => writes.clone(),
            SoundChange::Opna(writes) => register_writes(writes, [0x0188, 0x018A]),
            SoundChange::Opn(writes) => register_writes(writes, [0x0088, 0x008A]),
            SoundChange::Opl3(writes) => register_writes(writes, [0x20D2, 0x21D2]),
            SoundChange::Cd => {
                send_atapi_packet(bus, &[0x45, 0, 0, 0, 0, 10, 0, 0, 2, 0, 0, 0]);
                Vec::new()
            }
        };
        for (port, value) in writes {
            bus.io_write_byte(port, value);
        }
        bus.drain_wait_cycles();
    }
    read(bus, end);
    left
}

/// Frequency of the bass drum of the AMD-98 in Hz.
const BASS_DRUM_HERTZ: f64 = 50.3;

/// Decay time constant of the bass drum of the AMD-98 in seconds.
const BASS_DRUM_TIME_CONSTANT_SECONDS: f64 = 0.1;

/// Bass drum with a peak of 1 at `frames` after its trigger.
fn bass_drum(frames: f64) -> f64 {
    if frames < 0.0 {
        return 0.0;
    }
    let seconds = frames / 48_000.0;
    (-seconds / BASS_DRUM_TIME_CONSTANT_SECONDS).exp() * (TAU * BASS_DRUM_HERTZ * seconds).sin()
}

#[test]
fn all_sources_of_a_pc9821ap_with_four_boards_have_the_common_delay() {
    let delay = Delay::default().frames();
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48_000);
    bus.install_soundboard_86(None, false);
    bus.install_soundboard_26k(true);
    bus.install_sound_blaster_16();
    bus.install_soundboard_amd98();
    insert_audio_disc(&mut bus);
    for index in 0..u32::from(DSP_SAMPLES) {
        bus.write_byte(DSP_SAMPLES_ADDRESS + index, 0xC0);
    }
    bus.io_write_byte(0x26D2, 0x01);
    bus.io_write_byte(0x26D2, 0x00);
    assert_eq!(bus.io_read_byte(0x2AD2), 0xAA);
    let cpu_clock_hz = bus.cpu_clock_hz();
    let frame = |cycle: u64| cycle as f64 * 48_000.0 / f64::from(cpu_clock_hz);
    let millisecond = u64::from(cpu_clock_hz) / 1_000;
    let setup = 10 * millisecond;
    let [beeper_start, opna_start, opn_start, opl3_start] = [
        20 * millisecond + 7,
        40 * millisecond + 5,
        60 * millisecond + 11,
        80 * millisecond + 3,
    ];
    let [opna_ssg_start, opn_ssg_start, psg_start, pcm86_start] = [
        100 * millisecond + 13,
        120 * millisecond + 1,
        140 * millisecond + 9,
        160 * millisecond + 17,
    ];
    let [dsp_start, cd_command, drum_start] = [
        200 * millisecond + 5,
        240 * millisecond + 3,
        280 * millisecond + 7,
    ];
    let pcm86_frames = [0x40, 0x00, 0x40, 0x00].repeat(PCM86_FRAMES);
    let mut setup_writes = [&DSP_SETUP[..], &PCM86_SETUP, &BEEPER_COUNT].concat();
    setup_writes.extend(pcm86_frames.iter().map(|&byte| (0xA46C, byte)));
    let changes = [
        (setup, SoundChange::Ports(setup_writes)),
        (setup, SoundChange::Opna(&OPN_TONE)),
        (setup, SoundChange::Opna(&[(0x07, 0x3F)])),
        (setup, SoundChange::Opn(&OPN_TONE)),
        (setup, SoundChange::Opn(&[(0x07, 0x3F)])),
        (setup, SoundChange::Opl3(&OPL_TONE)),
        (setup, SoundChange::Amd98(AMD98_SETUP.to_vec())),
        (setup, SoundChange::Amd98(third_psg(0x07, 0xBF))),
        (15 * millisecond, SoundChange::Opna(&OPN_HOLD)),
        (15 * millisecond, SoundChange::Opn(&OPN_HOLD)),
        (15 * millisecond, SoundChange::Opl3(&OPL_HOLD)),
        (beeper_start, SoundChange::Ports(vec![(0x37, 0x06)])),
        (30 * millisecond, SoundChange::Ports(vec![(0x37, 0x07)])),
        (opna_start, SoundChange::Opna(&OPN_UNMUTE)),
        (50 * millisecond, SoundChange::Opna(&OPN_MUTE)),
        (opn_start, SoundChange::Opn(&OPN_UNMUTE)),
        (70 * millisecond, SoundChange::Opn(&OPN_MUTE)),
        (opl3_start, SoundChange::Opl3(&OPL_UNMUTE)),
        (90 * millisecond, SoundChange::Opl3(&OPL_MUTE)),
        (opna_ssg_start, SoundChange::Opna(&[(0x08, 0x0F)])),
        (110 * millisecond, SoundChange::Opna(&[(0x08, 0x00)])),
        (opn_ssg_start, SoundChange::Opn(&[(0x08, 0x0F)])),
        (130 * millisecond, SoundChange::Opn(&[(0x08, 0x00)])),
        (
            psg_start,
            SoundChange::Amd98(vec![(0xD8, 0x08), (0xDA, 0x0F)]),
        ),
        (
            150 * millisecond,
            SoundChange::Amd98(vec![(0xD8, 0x08), (0xDA, 0x00)]),
        ),
        (pcm86_start, SoundChange::Ports(vec![(0xA468, 0x80)])),
        (dsp_start, SoundChange::Ports(DSP_TRANSFER.to_vec())),
        (cd_command, SoundChange::Cd),
        (drum_start, SoundChange::Amd98(third_psg(0x0F, 0x01))),
    ];
    let end = 400 * millisecond;
    let left = play_changes(&mut bus, &changes, end);

    let cpu_clock = u64::from(cpu_clock_hz);
    let opna_edge = stream_edge(
        opna_start,
        cpu_clock,
        u64::from(<Ym2608 as OpnChip>::FIRST_SAMPLE_CLOCKS),
        u64::from(Ym2608::new().sample_clocks()),
        OPNA_INPUT_CLOCK_HZ,
    );
    let opn_edge = stream_edge(
        opn_start,
        cpu_clock,
        u64::from(<Ym2203 as OpnChip>::FIRST_SAMPLE_CLOCKS),
        u64::from(Ym2203::new().sample_clocks()),
        OPN_INPUT_CLOCK_HZ,
    );
    let opl3_edge = stream_edge(
        opl3_start,
        cpu_clock,
        u64::from(<Ymf262 as OpnChip>::FIRST_SAMPLE_CLOCKS),
        u64::from(Ymf262::new().sample_clocks()),
        OPL3_INPUT_CLOCK_HZ,
    );
    // The first frame of the PCM86 and of the DSP comes one period after the start. The edge of
    // the CD lies half a sample period before its first sample.
    let half_period = 0.5 * 48_000.0 / PCM_SAMPLE_RATE;
    let pcm86_edge = frame(pcm86_start) + half_period;
    let dsp_edge = frame(dsp_start) + half_period;
    let cd_edge = frame(cd_command + 1_024) - half_period;
    // The bass drum starts at the cycle of its trigger. The held levels of the DSP and of the CD
    // lie below it. A least squares fit gives the level of the drum.
    let drum_frame = frame(drum_start);
    let first_frame = drum_frame as usize;
    let held_level = f64::from(left[first_frame]);
    let drums: Vec<f64> = left[first_frame..]
        .iter()
        .map(|sample| f64::from(*sample) - held_level)
        .collect();
    let ideal: Vec<f64> = (first_frame..left.len())
        .map(|output_frame| bass_drum(output_frame as f64 - delay as f64 - drum_frame))
        .collect();
    let drum_level = drums
        .iter()
        .zip(&ideal)
        .map(|(drum, ideal)| drum * ideal)
        .sum::<f64>()
        / ideal.iter().map(|ideal| ideal * ideal).sum::<f64>();
    assert!(drum_level > 0.05, "{drum_level}");
    let drums: Vec<f32> = drums.iter().map(|drum| *drum as f32).collect();
    let reference: Vec<f32> = ideal
        .iter()
        .map(|ideal| (ideal * drum_level) as f32)
        .collect();
    let drum_delay = delay as f64 + time_shift(&drums, &reference);
    let delays = [
        ("beeper", step_delay(&left, frame(beeper_start), delay)),
        ("-86 FM", step_delay(&left, opna_edge, delay)),
        ("-26K FM", step_delay(&left, opn_edge, delay)),
        ("SB16 OPL3", step_delay(&left, opl3_edge, delay)),
        ("-86 SSG", step_delay(&left, frame(opna_ssg_start), delay)),
        ("-26K SSG", step_delay(&left, frame(opn_ssg_start), delay)),
        ("AMD-98 PSG", step_delay(&left, frame(psg_start), delay)),
        ("PCM86", step_delay(&left, pcm86_edge, delay)),
        ("SB16 DSP", step_delay(&left, dsp_edge, delay)),
        ("CD", step_delay(&left, cd_edge, delay)),
        ("AMD-98 drums", drum_delay),
    ];
    assert_common_delay(&delays, delay);
}

#[test]
fn pc9801_14_has_the_common_delay() {
    /// Clock of the edges of the TMS3631 in Hz: both edges of its 1.9968 MHz input clock.
    const TICK_HERTZ: f64 = 2.0 * 1_996_800.0;
    /// Ticks in half a period of the 2' foot of the lowest key: 478 * 2^3.
    const HALF_PERIOD_TICKS: u64 = 478 * 8;
    let delay = Delay::default().frames();
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
    bus.install_soundboard_14();
    let mut writes = vec![(0x008C, 0x00), (0x008C, 0x80)];
    for value in [0x81, 0xC1, 0x81] {
        writes.push((0x008C, value));
    }
    writes.push((0x0188, 0x01));
    let end = u64::from(bus.cpu_clock_hz()) / 2;
    let left = play_changes(&mut bus, &[(0, SoundChange::Ports(writes))], end);
    // The first channel plays the 2' foot alone. The dividers run from tick 0 on, and the last
    // tick of a half period has the edge. The first high part starts at the last tick of the first
    // half period.
    let first_high_tick = HALF_PERIOD_TICKS - 1;
    let wave_delay = square_wave_delay(
        &left,
        TICK_HERTZ,
        2 * HALF_PERIOD_TICKS,
        HALF_PERIOD_TICKS,
        delay,
    );
    let first_high_frame = first_high_tick as f64 * 48_000.0 / TICK_HERTZ;
    assert_common_delay(&[("-14", wave_delay - first_high_frame)], delay);
}

/// First bytes of the vector header in the sound BIOS ROM: one entry for INT D2h.
const SOUND_BIOS_HEADER: [u8; 6] = [0x01, 0x00, 0x00, 0x00, 0xD2, 0x00];

fn sound_bios_header(bus: &mut Pc9801Bus<NoTrace>) -> [u8; 6] {
    std::array::from_fn(|index| bus.read_byte(0xCEE00 + index as u32))
}

#[test]
fn a_machine_maps_the_sound_bios_only_with_a_board_that_holds_one() {
    let new_bus = || Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48_000);

    let mut bus = new_bus();
    assert_eq!(sound_bios_header(&mut bus), [0xFF; 6], "no board");
    bus.install_sound_blaster_16();
    assert_eq!(sound_bios_header(&mut bus), [0xFF; 6], "Sound Blaster 16");
    bus.install_soundboard_amd98();
    assert_eq!(sound_bios_header(&mut bus), [0xFF; 6], "AMD-98");

    let mut bus = new_bus();
    bus.install_soundboard_14();
    assert_eq!(sound_bios_header(&mut bus), SOUND_BIOS_HEADER, "PC-9801-14");
    let mut bus = new_bus();
    bus.install_soundboard_26k(false);
    assert_eq!(
        sound_bios_header(&mut bus),
        SOUND_BIOS_HEADER,
        "PC-9801-26K"
    );
    let mut bus = new_bus();
    bus.install_soundboard_86(None, true);
    assert_eq!(sound_bios_header(&mut bus), SOUND_BIOS_HEADER, "PC-9801-86");
}

/// Verifies that the machine passes the key-on crossfade to the FM chips of all sound boards.
#[test]
fn the_crossfade_reaches_every_sound_board() {
    let boards: [(&str, RestartedNote, [u16; 2]); 3] = [
        ("26K", OPN_RESTART, [0x0088, 0x008A]),
        ("86", OPN_RESTART, [0x0188, 0x018A]),
        ("Sound Blaster 16", OPL_RESTART, [0x20D2, 0x21D2]),
    ];
    for (name, note, [address_port, data_port]) in boards {
        assert_crossfade_changes_the_sound(name, |enabled| {
            let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48_000);
            bus.install_soundboard_86(None, false);
            bus.install_soundboard_26k(true);
            bus.install_sound_blaster_16();
            let mut machine = Pc98Machine::new(pc9801vm_cpu(), bus);
            machine.set_fm_crossfade(enabled);
            let clock_hz = machine.cpu_clock_hz();
            note.play(
                &mut machine,
                clock_hz,
                |machine, cycle, (register, value)| {
                    machine.bus.set_current_cycle(cycle);
                    machine.bus.io_write_byte(address_port, register);
                    machine.bus.io_write_byte(data_port, value);
                    machine.bus.drain_wait_cycles();
                },
                |machine, cycle, output| {
                    machine.bus.set_current_cycle(cycle);
                    machine.generate_audio_samples(1.0, output)
                },
            )
        });
    }
}
