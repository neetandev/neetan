//! Bus-level tests for the AT Sound Blaster 16 wiring: DSP detection at the
//! standard 0x220 ports, the AT mixer IRQ/DMA register mapping, and DMA
//! playback on the 8-bit channel 1 and the 16-bit channel 5 verified by an FFT
//! of the mixed audio output.

use common::Bus;
use machine_at::{AtBus, LoadedRoms};
use test_support::sound::{SampleFormat, find_peak_frequency};

const OUTPUT_SAMPLE_RATE: u32 = 48_000;
const CPU_CLOCK_HZ: u32 = 50_000_000;
const TONE_FREQ: f64 = 1000.0;

// SB16 standard AT port map (base 0x220).
const SB16_MIXER_ADDR: u16 = 0x0224;
const SB16_MIXER_DATA: u16 = 0x0225;
const SB16_DSP_RESET: u16 = 0x0226;
const SB16_DSP_READ: u16 = 0x022A;
const SB16_DSP_WRITE: u16 = 0x022C;

const RAM_BASE: u32 = 0x2_0000;

const SKIP: usize = 256;
const FFT_SIZE: usize = 4096;

fn build_bus() -> AtBus {
    let roms = LoadedRoms {
        system_bios: vec![0u8; 0x1_0000],
        vga_bios: vec![0u8; 0x8000],
        hle: false,
    };
    let mut bus = AtBus::new(CPU_CLOCK_HZ, 16 << 20, roms, OUTPUT_SAMPLE_RATE);
    bus.io_write_byte(0xD4, 0x00); // unmask the cascade channel 4
    bus
}

fn dsp_reset(bus: &mut AtBus) {
    bus.io_write_byte(SB16_DSP_RESET, 0x01);
    bus.io_write_byte(SB16_DSP_RESET, 0x00);
    assert_eq!(
        bus.io_read_byte(SB16_DSP_READ),
        0xAA,
        "DSP did not return the ready byte after reset"
    );
}

fn dsp_write(bus: &mut AtBus, value: u8) {
    bus.io_write_byte(SB16_DSP_WRITE, value);
}

fn dsp_set_sample_rate(bus: &mut AtBus, rate: u16) {
    dsp_write(bus, 0x41);
    dsp_write(bus, (rate >> 8) as u8);
    dsp_write(bus, (rate & 0xFF) as u8);
}

fn mixer_write(bus: &mut AtBus, register: u8, value: u8) {
    bus.io_write_byte(SB16_MIXER_ADDR, register);
    bus.io_write_byte(SB16_MIXER_DATA, value);
}

fn mixer_read(bus: &mut AtBus, register: u8) -> u8 {
    bus.io_write_byte(SB16_MIXER_ADDR, register);
    bus.io_read_byte(SB16_MIXER_DATA)
}

fn write_pcm_to_ram(bus: &mut AtBus, address: u32, data: &[u8]) {
    for (index, &byte) in data.iter().enumerate() {
        bus.write_byte(address + index as u32, byte);
    }
}

/// Programs 8-bit DMA channel 1 for a memory-to-device transfer of `count`
/// bytes at `address`.
fn program_dma_channel1(bus: &mut AtBus, address: u32, count: u16) {
    let count = count - 1;
    bus.io_write_byte(0x0B, 0x49); // single, read, increment, channel 1
    bus.io_write_byte(0x0C, 0x00); // clear flip-flop
    bus.io_write_byte(0x02, address as u8);
    bus.io_write_byte(0x02, (address >> 8) as u8);
    bus.io_write_byte(0x83, (address >> 16) as u8); // channel 1 page register
    bus.io_write_byte(0x0C, 0x00);
    bus.io_write_byte(0x03, count as u8);
    bus.io_write_byte(0x03, (count >> 8) as u8);
    bus.io_write_byte(0x0A, 0x01); // unmask channel 1
}

/// Programs 16-bit DMA channel 5 for a memory-to-device transfer of `words`
/// 16-bit words at the byte `address`.
fn program_dma_channel5(bus: &mut AtBus, address: u32, words: u16) {
    let word_address = (address >> 1) as u16;
    let count = words - 1;
    bus.io_write_byte(0xD6, 0x49); // single, read, increment, local channel 1
    bus.io_write_byte(0xD8, 0x00); // clear flip-flop
    bus.io_write_byte(0xC4, word_address as u8);
    bus.io_write_byte(0xC4, (word_address >> 8) as u8);
    bus.io_write_byte(0x8B, (address >> 16) as u8); // channel 5 page register
    bus.io_write_byte(0xD8, 0x00);
    bus.io_write_byte(0xC6, count as u8);
    bus.io_write_byte(0xC6, (count >> 8) as u8);
    bus.io_write_byte(0xD4, 0x01); // unmask local channel 1 (channel 5)
}

fn advance_clock_with_events(bus: &mut AtBus, target_cycle: u64) {
    while bus.current_cycle() < target_cycle {
        let step = bus
            .next_event_cycle()
            .unwrap_or(target_cycle)
            .clamp(bus.current_cycle() + 1, target_cycle);
        bus.set_current_cycle(step);
    }
}

fn setup_voice(bus: &mut AtBus) {
    mixer_write(bus, 0x30, 0xF8); // master left
    mixer_write(bus, 0x31, 0xF8); // master right
    mixer_write(bus, 0x32, 0xF8); // voice left
    mixer_write(bus, 0x33, 0xF8); // voice right
    dsp_reset(bus);
    dsp_write(bus, 0xD1); // speaker on
}

fn left_channel(output: &[f32]) -> Vec<f32> {
    output.iter().step_by(2).copied().collect()
}

#[test]
fn at_sb16_dsp_reset_and_version() {
    let mut bus = build_bus();
    dsp_reset(&mut bus);
    dsp_write(&mut bus, 0xE1);
    assert_eq!(bus.io_read_byte(SB16_DSP_READ), 4);
    assert_eq!(bus.io_read_byte(SB16_DSP_READ), 12);
}

#[test]
fn at_sb16_mixer_irq_and_dma_defaults() {
    let mut bus = build_bus();
    // Power-on defaults: IRQ 5 (0x02), 8-bit DMA 1 + 16-bit DMA 5 (0x22).
    assert_eq!(mixer_read(&mut bus, 0x80), 0x02);
    assert_eq!(mixer_read(&mut bus, 0x81), 0x22);

    mixer_write(&mut bus, 0x80, 0x04); // IRQ 7
    assert_eq!(mixer_read(&mut bus, 0x80), 0x04);
    mixer_write(&mut bus, 0x81, 0x0A); // 8-bit DMA 3 + 16-bit DMA 7
    assert_eq!(mixer_read(&mut bus, 0x81), 0x0A);
}

#[test]
fn at_sb16_8bit_mono_1khz_on_channel_1() {
    let pcm_rate = 22_050u32;
    let num_frames = 8192;
    let pcm = SampleFormat::Unsigned8.tone(1, num_frames, TONE_FREQ, pcm_rate as f64);

    let mut bus = build_bus();
    setup_voice(&mut bus);
    dsp_set_sample_rate(&mut bus, pcm_rate as u16);
    write_pcm_to_ram(&mut bus, RAM_BASE, &pcm);
    program_dma_channel1(&mut bus, RAM_BASE, pcm.len() as u16);

    // 0xC0 = 8-bit output, single transfer. Mode 0x00 = unsigned mono.
    let transfer_length = (num_frames - 1) as u16;
    dsp_write(&mut bus, 0xC0);
    dsp_write(&mut bus, 0x00);
    dsp_write(&mut bus, transfer_length as u8);
    dsp_write(&mut bus, (transfer_length >> 8) as u8);

    let cycles_needed = (num_frames as u64 * CPU_CLOCK_HZ as u64).div_ceil(pcm_rate as u64);
    advance_clock_with_events(&mut bus, cycles_needed);

    // The end of a single transfer raises the 8-bit IRQ.
    assert_eq!(mixer_read(&mut bus, 0x82) & 0x01, 0x01, "8-bit IRQ pending");

    let mut output = vec![0.0f32; 10_000 * 2];
    bus.generate_audio_samples(1.0, &mut output);
    let left = left_channel(&output);
    let (peak_freq, peak_mag) = find_peak_frequency(&left[SKIP..SKIP + FFT_SIZE]);
    assert!(
        (peak_freq - TONE_FREQ).abs() < 15.0,
        "expected a peak near {TONE_FREQ} Hz, got {peak_freq:.1} Hz"
    );
    assert!(peak_mag > 0.01, "peak magnitude too low: {peak_mag:.6}");
}

#[test]
fn at_sb16_16bit_mono_1khz_on_channel_5() {
    let pcm_rate = 44_100u32;
    let num_frames = 8192;
    let pcm = SampleFormat::Signed16Little.tone(1, num_frames, TONE_FREQ, pcm_rate as f64);

    let mut bus = build_bus();
    setup_voice(&mut bus);
    dsp_set_sample_rate(&mut bus, pcm_rate as u16);
    write_pcm_to_ram(&mut bus, RAM_BASE, &pcm);
    program_dma_channel5(&mut bus, RAM_BASE, num_frames as u16);

    // 0xB0 = 16-bit output, single transfer. Mode 0x10 = signed mono.
    let transfer_length = (num_frames - 1) as u16;
    dsp_write(&mut bus, 0xB0);
    dsp_write(&mut bus, 0x10);
    dsp_write(&mut bus, transfer_length as u8);
    dsp_write(&mut bus, (transfer_length >> 8) as u8);

    let cycles_needed = (num_frames as u64 * CPU_CLOCK_HZ as u64).div_ceil(pcm_rate as u64);
    advance_clock_with_events(&mut bus, cycles_needed);

    // The end of a single transfer raises the 16-bit IRQ.
    assert_eq!(
        mixer_read(&mut bus, 0x82) & 0x02,
        0x02,
        "16-bit IRQ pending"
    );

    let mut output = vec![0.0f32; 10_000 * 2];
    bus.generate_audio_samples(1.0, &mut output);
    let left = left_channel(&output);
    let (peak_freq, peak_mag) = find_peak_frequency(&left[SKIP..SKIP + FFT_SIZE]);
    assert!(
        (peak_freq - TONE_FREQ).abs() < 15.0,
        "expected a peak near {TONE_FREQ} Hz, got {peak_freq:.1} Hz"
    );
    assert!(peak_mag > 0.01, "peak magnitude too low: {peak_mag:.6}");
}

#[test]
fn at_sb16_dma_counter_follows_the_played_samples() {
    const FRAMES: u16 = 4_096;
    let mut bus = build_bus();
    setup_voice(&mut bus);
    dsp_set_sample_rate(&mut bus, 44_100);
    program_dma_channel5(&mut bus, RAM_BASE, FRAMES);
    let [length_low, length_high] = (FRAMES - 1).to_le_bytes();
    for value in [0xB0, 0x10, length_low, length_high] {
        dsp_write(&mut bus, value);
    }
    for sample in 0..u64::from(FRAMES) - 1 {
        // The middle between two samples.
        let cycle = (2 * sample + 1) * u64::from(CPU_CLOCK_HZ) / (2 * 44_100);
        bus.set_current_cycle(cycle);
        bus.io_write_byte(0xD8, 0x00);
        let count = [(); 2].map(|()| bus.io_read_byte(0xC6));
        assert_eq!(
            u64::from(u16::from_le_bytes(count)),
            u64::from(FRAMES) - 1 - sample
        );
    }
}

/// Sample rate of the block tests in Hz.
const BLOCK_SAMPLE_RATE: u16 = 22_050;

/// Writes a transfer command with a mode byte and the length of `samples` samples.
fn dsp_start_transfer(bus: &mut AtBus, command: u8, mode: u8, samples: u16) {
    let [length_low, length_high] = (samples - 1).to_le_bytes();
    for value in [command, mode, length_low, length_high] {
        dsp_write(bus, value);
    }
}

/// Advances the bus to the middle between the sample `sample` and the next one.
fn advance_past_sample(bus: &mut AtBus, sample: u64) {
    let cycle = (2 * sample + 1) * u64::from(CPU_CLOCK_HZ) / (2 * u64::from(BLOCK_SAMPLE_RATE));
    bus.set_current_cycle(cycle);
}

/// Returns whether the interrupt controller has a request of the default SB16 line IRQ 5.
fn is_irq_requested(bus: &mut AtBus) -> bool {
    bus.io_write_byte(0x20, 0x0A); // select the request register
    bus.io_read_byte(0x20) & 0x20 != 0
}

/// Plays up to `last_sample` and returns the samples that raised an interrupt. Every interrupt
/// is acknowledged.
fn interrupt_samples(bus: &mut AtBus, last_sample: u64) -> Vec<u64> {
    let mut samples = Vec::new();
    for sample in 1..=last_sample {
        advance_past_sample(bus, sample);
        if is_irq_requested(bus) {
            samples.push(sample);
            bus.io_read_byte(0x022E);
            bus.io_read_byte(0x022F);
            assert!(!is_irq_requested(bus));
        }
    }
    samples
}

#[test]
fn at_sb16_reset_clears_a_pending_interrupt() {
    for command in [0xF2, 0xF3] {
        let mut bus = build_bus();
        dsp_write(&mut bus, command);
        assert!(is_irq_requested(&mut bus));
        bus.io_write_byte(SB16_DSP_RESET, 0x01);
        assert!(!is_irq_requested(&mut bus));
        assert_eq!(mixer_read(&mut bus, 0x82) & 0x03, 0x00);
    }
}

#[test]
fn at_sb16_recording_stores_the_silence_of_the_mode() {
    for (command, mode, silence) in [
        (0xC8, 0x00, [0x80, 0x80]),
        (0xC8, 0x10, [0x00, 0x00]),
        (0xB8, 0x00, [0x00, 0x80]),
        (0xB8, 0x10, [0x00, 0x00]),
    ] {
        let mut bus = build_bus();
        setup_voice(&mut bus);
        write_pcm_to_ram(&mut bus, RAM_BASE, &[0xAA; 100]);
        program_dma_channel1(&mut bus, RAM_BASE, 100);
        bus.io_write_byte(0x0B, 0x45); // single, write, increment, channel 1
        program_dma_channel5(&mut bus, RAM_BASE, 50);
        bus.io_write_byte(0xD6, 0x45); // single, write, increment, local channel 1
        dsp_start_transfer(&mut bus, command, mode, 100);
        advance_past_sample(&mut bus, 200);
        for (index, expected) in (0..100).zip(silence.into_iter().cycle()) {
            assert_eq!(bus.read_byte(RAM_BASE + index), expected);
        }
    }
}

#[test]
fn at_sb16_block_ends_after_the_count_of_the_dsp() {
    for (command, mode) in [(0xC0, 0x00), (0xB0, 0x10)] {
        let start = |controller_samples, auto_init_bit: u8, dsp_samples, command| {
            let mut bus = build_bus();
            setup_voice(&mut bus);
            dsp_set_sample_rate(&mut bus, BLOCK_SAMPLE_RATE);
            program_dma_channel1(&mut bus, RAM_BASE, controller_samples);
            bus.io_write_byte(0x0B, 0x49 | auto_init_bit);
            program_dma_channel5(&mut bus, RAM_BASE, controller_samples);
            bus.io_write_byte(0xD6, 0x49 | auto_init_bit);
            dsp_start_transfer(&mut bus, command, mode, dsp_samples);
            bus
        };
        let auto_init = command | 0x04;
        let mut bus = start(100, 0x00, 100, command);
        assert_eq!(interrupt_samples(&mut bus, 500), [100]);
        let mut bus = start(100, 0x10, 100, auto_init);
        assert_eq!(interrupt_samples(&mut bus, 450), [100, 200, 300, 400]);
        let mut bus = start(100, 0x10, 250, auto_init);
        assert_eq!(interrupt_samples(&mut bus, 600), [250, 500]);
        let mut bus = start(100, 0x00, 100, auto_init);
        assert_eq!(interrupt_samples(&mut bus, 500), [100]);
    }
}

#[test]
fn at_sb16_holds_the_last_sample_after_the_end_of_the_controller() {
    let mut bus = build_bus();
    setup_voice(&mut bus);
    dsp_set_sample_rate(&mut bus, BLOCK_SAMPLE_RATE);
    write_pcm_to_ram(&mut bus, RAM_BASE, &[0xC0; 100]);
    write_pcm_to_ram(&mut bus, RAM_BASE + 100, &[0x20; 1_000]);
    program_dma_channel1(&mut bus, RAM_BASE, 100);
    dsp_start_transfer(&mut bus, 0xC0, 0x00, 200);
    assert!(interrupt_samples(&mut bus, 1_000).is_empty());
    let mut output = vec![0.0f32; 2_000 * 2];
    let count = bus.generate_audio_samples(1.0, &mut output);
    let level = output[count - 1];
    assert!(level > 0.1);
    assert!(
        output[2 * 200..count]
            .iter()
            .all(|sample| (sample - level).abs() < 1e-4)
    );

    program_dma_channel1(&mut bus, RAM_BASE, 100);
    advance_past_sample(&mut bus, 1_099);
    assert!(!is_irq_requested(&mut bus));
    advance_past_sample(&mut bus, 1_100);
    assert!(is_irq_requested(&mut bus));
}
