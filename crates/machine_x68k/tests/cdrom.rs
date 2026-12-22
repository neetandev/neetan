//! Integration tests for the internal SCSI CD-ROM at ID 6 on the SUPER/XVI:
//! insertion through the machine interface, SCSI command dispatch through
//! the SPC, CDDA playback mixed into the motherboard audio with the delay of
//! all other sound sources, and media-change sense reporting.

#[path = "common/harness.rs"]
mod harness;
#[path = "common/spc.rs"]
mod spc;

use std::f64::consts::PI;

use common::{Bus, Machine, temporary::TemporaryFolder};
use device::opn_fm::{OpnChip, Ym2151};
use harness::{machine, write_byte};
use machine_x68k::{X68kMachine, X68kModel};
use spc::{read_data_in, read_status_and_message, select, send_command};
use step_synthesis::Delay;
use test_support::{
    fm::{OPM_KEY_OFF, OPM_TONES, OPM_UNMUTE},
    sound::{assert_common_delay, gated_tone_delay, rise_frame, step_delay, stream_edge},
};

/// SCSI status: command completed successfully.
const STATUS_GOOD: u8 = 0x00;
/// SCSI status: sense data is pending.
const STATUS_CHECK_CONDITION: u8 = 0x02;
/// Sense key: the drive has no medium.
const SENSE_KEY_NOT_READY: u8 = 0x02;
/// Sense key: the medium changed or the drive was reset.
const SENSE_KEY_UNIT_ATTENTION: u8 = 0x06;
/// Additional sense code: medium not present.
const ASC_MEDIUM_NOT_PRESENT: u8 = 0x3A;

/// Sectors in the MODE1 data track (LBA 0 to 15).
const DATA_TRACK_SECTORS: usize = 16;
/// Sectors in the audio track starting at LBA 16.
const AUDIO_TRACK_SECTORS: usize = 75;

/// Highest number of output frames between a sound and its end in the output.
const MAXIMUM_DELAY_FRAMES: usize = 96;

/// File name of the CUE sheet of the mixed-mode disc.
const DISC_CUE_FILE_NAME: &str = "disc.cue";

/// Writes a mixed-mode CUE/BIN disc into a new temporary folder and returns the folder. The data
/// track stamps each sector's first byte with its number plus one. The audio track holds a
/// constant nonzero PCM level.
fn write_mixed_cd(test_name: &str) -> TemporaryFolder {
    let directory = TemporaryFolder::new(&format!("x68k_cdrom_{test_name}"));
    let mut bin = vec![0u8; DATA_TRACK_SECTORS * 2048 + AUDIO_TRACK_SECTORS * 2352];
    for sector in 0..DATA_TRACK_SECTORS {
        bin[sector * 2048] = sector as u8 + 1;
    }
    for byte in &mut bin[DATA_TRACK_SECTORS * 2048..] {
        *byte = 0x40;
    }
    directory.write_file("disc.bin", &bin);
    let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:00:16\n";
    directory.write_file(DISC_CUE_FILE_NAME, cue.as_bytes());
    directory
}

/// Builds the SUPER machine with the mixed-mode disc inserted at SCSI ID 6.
fn super_machine_with_cdrom(test_name: &str) -> X68kMachine {
    let mut machine = machine(X68kModel::X68000Super);
    let description = machine
        .insert_cdrom(&write_mixed_cd(test_name).path().join(DISC_CUE_FILE_NAME))
        .unwrap();
    assert!(!description.is_empty());
    machine
}

/// Reads the 18-byte sense data, returning it after a GOOD status.
fn request_sense(machine: &mut X68kMachine) -> Vec<u8> {
    select(machine, 6);
    send_command(machine, &[0x03, 0, 0, 0, 18, 0]);
    let sense = read_data_in(machine, 18);
    assert_eq!(read_status_and_message(machine), STATUS_GOOD);
    sense
}

/// Acknowledges the insertion unit attention with TEST UNIT READY plus
/// REQUEST SENSE.
fn acknowledge_unit_attention(machine: &mut X68kMachine) {
    select(machine, 6);
    send_command(machine, &[0x00, 0, 0, 0, 0, 0]);
    assert_eq!(read_status_and_message(machine), STATUS_CHECK_CONDITION);
    let sense = request_sense(machine);
    assert_eq!(sense[2] & 0x0F, SENSE_KEY_UNIT_ATTENTION);
}

/// Advances the bus by `cycles` and returns the audio up to the new cycle.
fn play_for(machine: &mut X68kMachine, cycles: u64) -> Vec<f32> {
    let end_cycle = machine.bus.current_cycle() + cycles;
    machine.bus.set_current_cycle(end_cycle);
    let mut output = vec![0.0f32; 8192];
    let written = machine.generate_audio_samples(1.0, &mut output);
    output.truncate(written);
    output
}

#[test]
fn plain_x68000_rejects_cdrom_insertion() {
    let mut machine = machine(X68kModel::X68000);
    let error = machine
        .insert_cdrom(
            &write_mixed_cd("sasi_reject")
                .path()
                .join(DISC_CUE_FILE_NAME),
        )
        .unwrap_err();
    assert!(error.contains("CD-ROM"), "{error}");
    machine.eject_cdrom();
}

#[test]
fn first_test_unit_ready_reports_unit_attention_then_good() {
    let mut machine = super_machine_with_cdrom("unit_attention");
    acknowledge_unit_attention(&mut machine);

    select(&mut machine, 6);
    send_command(&mut machine, &[0x00, 0, 0, 0, 0, 0]);
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
}

#[test]
fn inquiry_at_id_6_reports_a_removable_cdrom() {
    let mut machine = super_machine_with_cdrom("inquiry");
    acknowledge_unit_attention(&mut machine);

    select(&mut machine, 6);
    send_command(&mut machine, &[0x12, 0, 0, 0, 36, 0]);
    let data = read_data_in(&mut machine, 36);
    assert_eq!(data[0], 0x05, "CD-ROM device type");
    assert_ne!(data[1] & 0x80, 0, "removable medium");
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
}

#[test]
fn read_toc_lists_both_tracks_and_the_lead_out() {
    let mut machine = super_machine_with_cdrom("read_toc");
    acknowledge_unit_attention(&mut machine);

    select(&mut machine, 6);
    send_command(&mut machine, &[0x43, 0, 0, 0, 0, 0, 0, 0, 28, 0]);
    let toc = read_data_in(&mut machine, 28);
    assert_eq!(toc[2], 1, "first track");
    assert_eq!(toc[3], 2, "last track");
    assert_eq!(toc[4 + 1], 0x14, "track 1 is a data track");
    assert_eq!(toc[4 + 2], 1);
    assert_eq!(toc[12 + 1], 0x10, "track 2 is an audio track");
    assert_eq!(toc[12 + 2], 2);
    assert_eq!(toc[20 + 2], 0xAA, "lead-out entry");
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
}

#[test]
fn read_10_returns_the_stamped_data_sector() {
    let mut machine = super_machine_with_cdrom("read_10");
    acknowledge_unit_attention(&mut machine);

    select(&mut machine, 6);
    send_command(&mut machine, &[0x28, 0, 0, 0, 0, 2, 0, 0, 1, 0]);
    let data = read_data_in(&mut machine, 2048);
    assert_eq!(data[0], 3, "sector 2 carries its stamp");
    assert!(data[1..].iter().all(|&byte| byte == 0));
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
}

#[test]
fn play_audio_mixes_cdda_and_pause_silences_it() {
    let mut machine = super_machine_with_cdrom("play_audio");
    acknowledge_unit_attention(&mut machine);

    // PLAY AUDIO(10) over the whole audio track.
    select(&mut machine, 6);
    send_command(&mut machine, &[0x45, 0, 0, 0, 0, 16, 0, 0, 75, 0]);
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);

    // READ SUB-CHANNEL reports audio playback in the audio track.
    select(&mut machine, 6);
    send_command(&mut machine, &[0x42, 0, 0x40, 0x01, 0, 0, 0, 0, 16, 0]);
    let sub_channel = read_data_in(&mut machine, 16);
    assert_eq!(sub_channel[1], 0x11, "audio status: playing");
    assert_eq!(sub_channel[6], 2, "track number");
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);

    // The playing track mixes nonzero CDDA into the motherboard output.
    let output = play_for(&mut machine, 200_000);
    assert!(output.iter().any(|&sample| sample != 0.0));

    // PAUSE stops the mix. The sound before it leaves the mixer with the common delay.
    select(&mut machine, 6);
    send_command(&mut machine, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
    let output = play_for(&mut machine, 200_000);
    let silence = &output[2 * MAXIMUM_DELAY_FRAMES..];
    assert!(!silence.is_empty());
    assert!(silence.iter().all(|&sample| sample == 0.0));
}

/// Returns the audio status and the absolute sector of the sub-channel.
fn read_position(machine: &mut X68kMachine) -> (u8, u8) {
    select(machine, 6);
    send_command(machine, &[0x42, 0, 0x40, 0x01, 0, 0, 0, 0, 16, 0]);
    let sub_channel = read_data_in(machine, 16);
    assert_eq!(read_status_and_message(machine), STATUS_GOOD);
    (sub_channel[1], sub_channel[11])
}

#[test]
fn cdda_plays_in_time_and_ends_without_a_collection_of_the_audio() {
    let mut machine = super_machine_with_cdrom("play_time");
    acknowledge_unit_attention(&mut machine);
    let start = 1_234_567;
    machine.bus.set_current_cycle(start);
    select(&mut machine, 6);
    send_command(&mut machine, &[0x45, 0, 0, 0, 0, 16, 0, 0, 60, 0]);
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
    assert_eq!(machine.bus.current_cycle(), start);

    let mut output = vec![0.0f32; 1 << 15];
    machine.bus.set_current_cycle(start + 1_000_000);
    let count = machine.generate_audio_samples(1.0, &mut output);
    let left: Vec<f32> = output[..count].iter().step_by(2).copied().collect();
    // The edge of the level lies half a sample period before the first sample.
    let expected = (start as f64 / 10_000_000.0 - 0.5 / 44_100.0) * 48_000.0;
    let rise = rise_frame(&left, f64::from(0x4040) / 32_768.0, 47);
    assert!((rise - expected).abs() < 0.05, "{rise} {expected}");

    for (cycles, position) in [
        (5_000_000, (0x11, 16 + 37)),
        (7_999_990, (0x11, 16 + 59)),
        (8_000_010, (0x15, 16 + 60)),
    ] {
        machine.bus.set_current_cycle(start + cycles);
        assert_eq!(read_position(&mut machine), position);
    }
}

#[test]
fn eject_and_reinsert_signal_media_change() {
    let mut machine = super_machine_with_cdrom("media_change");
    acknowledge_unit_attention(&mut machine);

    machine.eject_cdrom();
    select(&mut machine, 6);
    send_command(&mut machine, &[0x00, 0, 0, 0, 0, 0]);
    assert_eq!(
        read_status_and_message(&mut machine),
        STATUS_CHECK_CONDITION
    );
    let sense = request_sense(&mut machine);
    assert_eq!(sense[2] & 0x0F, SENSE_KEY_NOT_READY);
    assert_eq!(sense[12], ASC_MEDIUM_NOT_PRESENT);

    machine
        .insert_cdrom(
            &write_mixed_cd("media_change")
                .path()
                .join(DISC_CUE_FILE_NAME),
        )
        .unwrap();
    acknowledge_unit_attention(&mut machine);
    select(&mut machine, 6);
    send_command(&mut machine, &[0x00, 0, 0, 0, 0, 0]);
    assert_eq!(read_status_and_message(&mut machine), STATUS_GOOD);
}

/// Input clock of the YM2151 in Hz.
const OPM_INPUT_CLOCK_HZ: u64 = 4_000_000;

/// Address of the encoded ADPCM bytes in RAM.
const ADPCM_SOURCE: u32 = 0x2000;

/// Number of encoded ADPCM bytes. They last 51 ms at the highest rate.
const ADPCM_BYTES: u16 = 400;

/// Encoded ADPCM byte with two of the largest positive steps. The level reaches its highest value
/// and stays there.
const ADPCM_RISE: u8 = 0x77;

/// Writes that select the 8 MHz clock divided by 512 and both output lines of the ADPCM, and that
/// program DMAC channel 3 for the encoded bytes.
const ADPCM_SETUP: [(u32, u8); 16] = [
    (0xE9A007, 0x92),
    (0xE9A005, 0x08),
    (0xE840C4, 0x80),
    (0xE840C5, 0x02),
    (0xE840C6, 0x04),
    (0xE840CA, (ADPCM_BYTES >> 8) as u8),
    (0xE840CB, ADPCM_BYTES as u8),
    (0xE840CC, 0x00),
    (0xE840CD, 0x00),
    (0xE840CE, (ADPCM_SOURCE >> 8) as u8),
    (0xE840CF, ADPCM_SOURCE as u8),
    (0xE840D4, 0x00),
    (0xE840D5, 0xE9),
    (0xE840D6, 0x20),
    (0xE840D7, 0x03),
    (0xE840C7, 0x80),
];

/// Change of the sound at a cycle.
#[derive(Clone, Copy)]
enum SoundChange {
    /// Writes of OPM registers.
    Opm(&'static [(u8, u8)]),
    /// Start of the ADPCM playback.
    AdpcmStart,
    /// PLAY AUDIO of 60 sectors of the audio track.
    CdPlay,
    /// PAUSE of the CD.
    CdPause,
}

/// Advances the bus through its events up to `cycle`. A CPU would take the wait cycles.
fn run_events_until(machine: &mut X68kMachine, cycle: u64) {
    while let Some(event_cycle) = machine.bus.next_event_cycle() {
        if event_cycle > cycle {
            break;
        }
        machine.bus.set_current_cycle(event_cycle);
        machine.bus.process_due_events();
        let _ = machine.bus.drain_wait_cycles();
    }
    machine.bus.set_current_cycle(cycle);
}

/// Applies the changes at their cycles and returns both sides of the sound up to `end`. The host
/// reads the sound every 5 ms.
fn play_changes(
    machine: &mut X68kMachine,
    changes: &[(u64, SoundChange)],
    end: u64,
) -> [Vec<f32>; 2] {
    let block_cycles = machine.cpu_clock_hz() as u64 / 200;
    let mut sides = [Vec::new(), Vec::new()];
    let mut read = |machine: &mut X68kMachine, cycle: u64| {
        run_events_until(machine, cycle);
        let mut output = [0.0; 4_096];
        let count = machine.generate_audio_samples(1.0, &mut output);
        for frame in output[..count].chunks(2) {
            sides[0].push(frame[0]);
            sides[1].push(frame[1]);
        }
    };
    let mut next_read = block_cycles;
    for &(cycle, change) in changes.iter().chain(&[(end, SoundChange::Opm(&[]))]) {
        while next_read <= cycle {
            read(machine, next_read);
            next_read += block_cycles;
        }
        run_events_until(machine, cycle);
        match change {
            SoundChange::Opm(writes) => {
                for &(register, value) in writes {
                    write_byte(machine, 0xE90001, register);
                    write_byte(machine, 0xE90003, value);
                }
            }
            SoundChange::AdpcmStart => write_byte(machine, 0xE92001, 0x02),
            SoundChange::CdPlay => {
                select(machine, 6);
                send_command(machine, &[0x45, 0, 0, 0, 0, 16, 0, 0, 60, 0]);
                assert_eq!(read_status_and_message(machine), STATUS_GOOD);
            }
            SoundChange::CdPause => {
                select(machine, 6);
                send_command(machine, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                assert_eq!(read_status_and_message(machine), STATUS_GOOD);
            }
        }
        let _ = machine.bus.drain_wait_cycles();
    }
    read(machine, end);
    sides
}

/// Sampling rate of the ADPCM in Hz: the 8 MHz clock divided by 512.
const ADPCM_SAMPLE_HERTZ: f64 = 15_625.0;

/// Samples of the ADPCM before the first decoded nibble. A playback starts with a decode tick
/// without a byte, and this tick holds the silent level for two samples.
const ADPCM_SILENT_SAMPLES: usize = 2;

/// Samples of the fade of the output lines from the start of a playback. The fade has 1024 steps
/// and advances by 4 steps for each sample at 15.625 kHz. Its gain follows half a cosine period.
const ADPCM_FADE_SAMPLES: usize = 256;

/// Frames of the measurement of the ADPCM rise from the cycle of its command.
const ADPCM_RISE_FRAMES: usize = 1_300;

/// Frames at the end of the ADPCM rise that give its final level. The output of a constant level
/// at 15.625 kHz repeats its ripple below -100 dB every 125 samples or 384 frames.
const ADPCM_LEVEL_FRAMES: usize = 384;

/// Levels of the first nibbles of [`ADPCM_RISE`] in the 12-bit signal domain. Each nibble adds
/// 1.75 and one eighth of the step size of the OKI ADPCM, and its step index rises by 8. The sixth
/// level clips at the highest value.
const ADPCM_RISE_LEVELS: [f64; 6] = [30.0, 93.0, 229.0, 522.0, 1_153.0, 2_047.0];

#[test]
fn all_sound_sources_have_the_common_delay() {
    let delay = Delay::default().frames();
    let mut machine = super_machine_with_cdrom("common_delay");
    acknowledge_unit_attention(&mut machine);
    for index in 0..u32::from(ADPCM_BYTES) {
        write_byte(&mut machine, ADPCM_SOURCE + index, ADPCM_RISE);
    }
    for (address, value) in ADPCM_SETUP {
        write_byte(&mut machine, address, value);
    }
    let _ = machine.bus.drain_wait_cycles();
    let cpu_clock_hz = machine.cpu_clock_hz() as u64;
    let frame = |cycle: u64| cycle as f64 * 48_000.0 / cpu_clock_hz as f64;
    let millisecond = cpu_clock_hz / 1_000;
    // The tone of 9.66 Hz has its peak 25.9 ms after the key-on.
    let [opm_start, cd_start, adpcm_start] = [
        26 * millisecond - 1_000,
        60 * millisecond + 7,
        90 * millisecond + 3,
    ];
    let changes = [
        (0, SoundChange::Opm(&OPM_TONES)),
        (opm_start, SoundChange::Opm(&OPM_UNMUTE)),
        (36 * millisecond, SoundChange::Opm(&OPM_KEY_OFF)),
        (cd_start, SoundChange::CdPlay),
        (70 * millisecond, SoundChange::CdPause),
        (adpcm_start, SoundChange::AdpcmStart),
    ];
    let end = 130 * millisecond;
    let [left, right] = play_changes(&mut machine, &changes, end);

    let opm_edge = stream_edge(
        opm_start,
        cpu_clock_hz,
        u64::from(<Ym2151 as OpnChip>::FIRST_SAMPLE_CLOCKS),
        u64::from(Ym2151::new().sample_clocks()),
        OPM_INPUT_CLOCK_HZ,
    );
    // The edge of the CD lies half a sample period before its first sample.
    let cd_edge = frame(cd_start) - 0.5 * 48_000.0 / 44_100.0;
    // The rise of the ADPCM spans the decoded levels and the fade of the output lines. Its center
    // lies half a sample period before the first sample, and each sample below the final level adds
    // its missing part of a period.
    let adpcm_period = 48_000.0 / ADPCM_SAMPLE_HERTZ;
    let final_level = ADPCM_RISE_LEVELS[ADPCM_RISE_LEVELS.len() - 1];
    let missing_samples: f64 = (0..2 * ADPCM_FADE_SAMPLES)
        .map(|sample| {
            let level = match sample.checked_sub(ADPCM_SILENT_SAMPLES) {
                None => 0.0,
                Some(nibble) => ADPCM_RISE_LEVELS[nibble.min(ADPCM_RISE_LEVELS.len() - 1)],
            };
            let fade =
                (sample.min(ADPCM_FADE_SAMPLES) as f64 / ADPCM_FADE_SAMPLES as f64 * PI).cos();
            1.0 - level / final_level * (0.5 - 0.5 * fade)
        })
        .sum();
    let adpcm_center = frame(adpcm_start) + (missing_samples - 0.5) * adpcm_period;
    let adpcm_frame = frame(adpcm_start) as usize;
    let adpcm_rise = &left[adpcm_frame..adpcm_frame + ADPCM_RISE_FRAMES];
    let adpcm_level = adpcm_rise[ADPCM_RISE_FRAMES - ADPCM_LEVEL_FRAMES..]
        .iter()
        .map(|sample| f64::from(*sample))
        .sum::<f64>()
        / ADPCM_LEVEL_FRAMES as f64;
    let adpcm_delay = adpcm_frame as f64 + rise_frame(adpcm_rise, adpcm_level, 0) - adpcm_center;
    let delays = [
        ("OPM", gated_tone_delay(&right, &left, opm_edge, delay)),
        ("CD", step_delay(&left, cd_edge, delay)),
        ("ADPCM", adpcm_delay),
    ];
    assert_common_delay(&delays, delay);
}
