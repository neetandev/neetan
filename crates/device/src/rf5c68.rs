//! Ricoh RF5C68 8-channel PCM sound generator.
//!
//! Used by the FM TOWNS for sampled sound. Eight independent channels each play
//! 8-bit sign-magnitude samples out of a shared 64 KB wave RAM, with per-channel
//! envelope, stereo pan, frequency step, and a loop point. A `0xFF` byte in the
//! wave RAM is the loop terminator: it rewinds the channel to its loop start and
//! (when it sits at the end of a 4 KB bank) latches a bank interrupt.
//!
//! # Time of the samples
//!
//! The master clock divided by 384 gives one sample of all channels. The samples
//! have exact times on this grid from cycle 0 on. Every access that acts on the
//! sound or depends on it first makes the samples up to its cycle, with the
//! sample at this instant included.
//!
//! # Bank interrupts
//!
//! A sample latches the interrupts of the banks that its channels leave.
//! [`Rf5c68::next_interrupt_cycle`] gives a cycle at or before the next new
//! interrupt. It depends only on the registers. Writes to the wave RAM have no
//! effect on it. A caller that synchronizes the chip there and asks again sees
//! every interrupt at its exact cycle.

use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, OutputTime, Rate, SampleStream, StereoMixer};

/// Sample rate: the 8 MHz master clock divided by 384.
pub const RF5C68_SAMPLE_RATE: Rate = Rate::new(8_000_000, 384);

/// Samples that wait for the end of a block without an allocation.
const RESERVED_SAMPLES: usize = 2048;
/// Number of PCM channels.
const CHANNEL_COUNT: usize = 8;
/// Wave RAM size in bytes.
const WAVE_RAM_SIZE: usize = 65536;
/// Wave RAM address mask.
const WAVE_RAM_MASK: usize = WAVE_RAM_SIZE - 1;
/// Number of address bits below the wave-RAM byte address (the fractional
/// position accumulated from the frequency step).
const ADDRESS_FRACTION_BITS: u32 = 11;
/// Bytes per interrupt bank (`2^12`).
const BANK_SHIFT: u32 = 12;
/// Byte value that terminates a sample / marks a loop point.
const LOOP_TERMINATOR: u8 = 0xFF;

/// Number of interrupt banks.
const BANK_COUNT: u32 = 16;
/// First play position after the wave RAM.
const POSITION_END: u32 = (WAVE_RAM_SIZE as u32) << ADDRESS_FRACTION_BITS;
/// Distance of two wave RAM bytes in play positions.
const POSITIONS_PER_BYTE: u32 = 1 << ADDRESS_FRACTION_BITS;

/// Register offsets within the 04F0-04F8 window.
const REG_ENVELOPE: u8 = 0;
const REG_PAN: u8 = 1;
const REG_FREQUENCY_LOW: u8 = 2;
const REG_FREQUENCY_HIGH: u8 = 3;
const REG_LOOP_START_LOW: u8 = 4;
const REG_LOOP_START_HIGH: u8 = 5;
const REG_START_ADDRESS: u8 = 6;
const REG_CONTROL: u8 = 7;
const REG_CHANNEL_ON_OFF: u8 = 8;

save_state::runtime_state! {
/// A single RF5C68 PCM channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PcmChannel {
    /// Envelope (overall amplitude), 0-255.
    envelope: u8,
    /// Stereo pan: low nibble is the left gain, high nibble the right gain.
    pan: u8,
    /// Start address high byte (the start address is `start_page << 8`).
    start_page: u8,
    /// Frequency step added to `position` each native sample (8.11 fixed point).
    frequency_delta: u16,
    /// Loop-start wave-RAM address.
    loop_start: u16,
    /// Fixed-point play position; the wave-RAM byte address is
    /// `position >> ADDRESS_FRACTION_BITS`.
    position: u32,
}}

impl PcmChannel {
    fn new() -> Self {
        Self {
            envelope: 0xFF,
            pan: 0,
            start_page: 0,
            frequency_delta: 0,
            loop_start: 0,
            position: 0,
        }
    }

    /// Current wave-RAM byte address.
    fn wave_address(&self) -> usize {
        ((self.position >> ADDRESS_FRACTION_BITS) as usize) & WAVE_RAM_MASK
    }

    /// Play position of the loop start.
    fn loop_position(&self) -> u32 {
        u32::from(self.loop_start) << ADDRESS_FRACTION_BITS
    }

    /// Seeds the play position from the start-address register.
    fn rewind_to_start(&mut self) {
        self.position = (self.start_page as u32) << (8 + ADDRESS_FRACTION_BITS);
    }
}

/// Returns the bit of a 4 KB bank in the mask and pending registers. Two banks share a bit.
fn interrupt_bit(bank: u32) -> u8 {
    1 << (bank >> 1)
}

/// Returns the lowest number of samples from `position` until a channel latches the interrupt of
/// one of the `wanted` banks.
///
/// The channel advances by `step` for each sample and wraps at the end of the wave RAM. A loop
/// terminator can sit at every address.
fn samples_until_latch(position: u32, step: u32, wanted: u8) -> Option<u32> {
    let latch_in_bank = |position: u32, bank: u32| {
        let bank_end = (bank + 1) << (BANK_SHIFT + ADDRESS_FRACTION_BITS);
        let last_byte = bank_end - POSITIONS_PER_BYTE;
        let crossing = (bank_end - position).div_ceil(step);
        let terminator = last_byte.saturating_sub(position).div_ceil(step) + 1;
        crossing.min(terminator)
    };
    let is_wanted = |bank: &u32| wanted & interrupt_bit(*bank) != 0;
    let bank = position >> (BANK_SHIFT + ADDRESS_FRACTION_BITS);
    if let Some(bank) = (bank..BANK_COUNT).find(is_wanted) {
        return Some(latch_in_bank(position, bank));
    }
    let wrap = (POSITION_END - position).div_ceil(step);
    (0..bank)
        .find(is_wanted)
        .map(|bank| wrap + latch_in_bank(0, bank))
}

save_state::runtime_state! {
/// Ricoh RF5C68 PCM sound generator.
#[derive(Clone, Debug, PartialEq)]
pub struct Rf5c68 {
    channels: [PcmChannel; CHANNEL_COUNT],
    wave_ram: Box<[u8; WAVE_RAM_SIZE]>,
    /// Channel selected for register writes (control bit 6 path).
    channel_select: u8,
    /// Byte offset of the wave-RAM window into the full 64 KB (control bit 6
    /// clear path).
    wave_bank: usize,
    /// Chip playback enable (control bit 7).
    enabled: bool,
    /// Per-channel on/off, active low: a set bit means the channel is off.
    channel_on_off: u8,
    /// Pending bank interrupts (read/cleared through 04EB).
    interrupt_pending: u8,
    /// Bank-interrupt mask (04EA).
    interrupt_mask: u8,

    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    stream: SampleStream<[f32; 2]>,
    /// First cycle at or after the next sample.
    next_sample_cycle: u64,
    /// Gain of the next samples.
    output_gain: f32,
}}

impl Rf5c68 {
    /// Creates a silent chip with its first sample at cycle 0. `cycle_clock` is the clock of all
    /// cycle parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            channels: [PcmChannel::new(); CHANNEL_COUNT],
            // Wave RAM powers up filled with the loop terminator so silent
            // channels stay silent until a program uploads samples.
            wave_ram: Box::new([LOOP_TERMINATOR; WAVE_RAM_SIZE]),
            channel_select: 0,
            wave_bank: 0,
            enabled: false,
            channel_on_off: 0xFF,
            interrupt_pending: 0,
            interrupt_mask: 0,
            cycle_clock,
            stream: SampleStream::new(RF5C68_SAMPLE_RATE, cycle_clock.time(0), RESERVED_SAMPLES),
            next_sample_cycle: 0,
            output_gain: 1.0,
        }
    }

    /// Validates a captured chip against the clock of this chip.
    pub fn validate_state(&self, state: &Self) -> Result<(), StateValidationError> {
        state.stream.validate_state(&())?;
        if state.cycle_clock != self.cycle_clock
            || state.stream.rate() != RF5C68_SAMPLE_RATE
            || state.next_sample_cycle
                != self
                    .cycle_clock
                    .ticks_before(state.stream.next_sample_time())
            || !state.output_gain.is_finite()
            || state.channel_select as usize >= CHANNEL_COUNT
            || state.wave_bank >= WAVE_RAM_SIZE
            || state
                .channels
                .iter()
                .any(|channel| channel.position >= POSITION_END)
        {
            return Err(StateValidationError::new("RF5C68 state is invalid"));
        }
        Ok(())
    }

    /// Replaces the chip and its waiting samples after the validation of `state`.
    pub fn restore_state(&mut self, state: Self) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.stream.restore_state(state.stream)?;
        self.channels = state.channels;
        self.wave_ram = state.wave_ram;
        self.channel_select = state.channel_select;
        self.wave_bank = state.wave_bank;
        self.enabled = state.enabled;
        self.channel_on_off = state.channel_on_off;
        self.interrupt_pending = state.interrupt_pending;
        self.interrupt_mask = state.interrupt_mask;
        self.next_sample_cycle = state.next_sample_cycle;
        self.output_gain = state.output_gain;
        Ok(())
    }

    /// Resets the chip to its power-on state, preserving wave RAM contents.
    pub fn reset(&mut self, current_cycle: u64) {
        self.sync(current_cycle);
        self.channels = [PcmChannel::new(); CHANNEL_COUNT];
        self.channel_select = 0;
        self.wave_bank = 0;
        self.enabled = false;
        self.channel_on_off = 0xFF;
        self.interrupt_pending = 0;
        self.interrupt_mask = 0;
    }

    /// Sets the gain from the first sample after `current_cycle` on.
    pub fn set_output_gain(&mut self, gain: f32, current_cycle: u64) {
        self.sync(current_cycle);
        self.output_gain = gain;
    }

    /// Writes one of the nine control registers (04F0-04F8, offset 0-8).
    pub fn write_register(&mut self, offset: u8, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        let channel = &mut self.channels[self.channel_select as usize];
        match offset {
            REG_ENVELOPE => channel.envelope = value,
            REG_PAN => channel.pan = value,
            REG_FREQUENCY_LOW => {
                channel.frequency_delta = (channel.frequency_delta & 0xFF00) | value as u16;
            }
            REG_FREQUENCY_HIGH => {
                channel.frequency_delta =
                    (channel.frequency_delta & 0x00FF) | ((value as u16) << 8);
            }
            REG_LOOP_START_LOW => {
                channel.loop_start = (channel.loop_start & 0xFF00) | value as u16;
            }
            REG_LOOP_START_HIGH => {
                channel.loop_start = (channel.loop_start & 0x00FF) | ((value as u16) << 8);
            }
            REG_START_ADDRESS => {
                channel.start_page = value;
                channel.rewind_to_start();
            }
            REG_CONTROL => self.write_control(value),
            REG_CHANNEL_ON_OFF => self.write_channel_on_off(value),
            _ => {}
        }
    }

    fn write_control(&mut self, value: u8) {
        if value & 0x40 != 0 {
            // Bit 6 set: select the channel that register writes address.
            self.channel_select = value & 0x07;
        } else {
            // Bit 6 clear: select the 4 KB wave-RAM window bank.
            self.wave_bank = ((value & 0x0F) as usize) << BANK_SHIFT;
        }
        // Bit 7 is the overall playback enable.
        self.enabled = value & 0x80 != 0;
    }

    fn write_channel_on_off(&mut self, value: u8) {
        // Active low: a channel that transitions between on and off while the
        // chip is enabled restarts from its start address.
        if self.enabled {
            let toggled = self.channel_on_off ^ value;
            for (channel_index, channel) in self.channels.iter_mut().enumerate() {
                if toggled & (1 << channel_index) != 0 {
                    channel.rewind_to_start();
                }
            }
        }
        self.channel_on_off = value;
    }

    /// Reads a byte from the currently banked wave-RAM window (offset 0-0xFFF).
    pub fn read_wave_ram(&self, offset: u16) -> u8 {
        self.wave_ram[(self.wave_bank + offset as usize) & WAVE_RAM_MASK]
    }

    /// Writes a byte into the currently banked wave-RAM window (offset 0-0xFFF).
    pub fn write_wave_ram(&mut self, offset: u16, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.wave_ram[(self.wave_bank + offset as usize) & WAVE_RAM_MASK] = value;
    }

    /// Sets the bank-interrupt mask register (04EA).
    pub fn set_interrupt_mask(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.interrupt_mask = value;
    }

    /// Returns the bank-interrupt mask register (04EA).
    pub fn interrupt_mask(&self) -> u8 {
        self.interrupt_mask
    }

    /// Returns the pending bank interrupts and clears them (04EB read).
    pub fn take_interrupt_pending(&mut self, current_cycle: u64) -> u8 {
        self.sync(current_cycle);
        let pending = self.interrupt_pending;
        self.interrupt_pending = 0;
        pending
    }

    /// Whether the chip asserted its interrupt line at the last synchronization.
    pub fn interrupt_asserted(&self) -> bool {
        self.interrupt_pending != 0
    }

    /// Returns a cycle at or before the next latch of an interrupt that is not pending yet.
    ///
    /// The value is valid from the last synchronization until the next register access.
    pub fn next_interrupt_cycle(&self) -> Option<u64> {
        let wanted = self.interrupt_mask & !self.interrupt_pending;
        if !self.enabled || wanted == 0 {
            return None;
        }
        let samples = self
            .channels
            .iter()
            .enumerate()
            .filter(|(index, channel)| {
                self.channel_on_off & (1 << index) == 0 && channel.frequency_delta != 0
            })
            .flat_map(|(_, channel)| {
                [channel.position, channel.loop_position()].map(|position| {
                    samples_until_latch(position, u32::from(channel.frequency_delta), wanted)
                })
            })
            .flatten()
            .min()?;
        let time = self.stream.time_after(u64::from(samples) - 1);
        Some(self.cycle_clock.ticks_before(time))
    }

    /// Latches a bank interrupt if it is not masked off.
    fn latch_bank_interrupt(&mut self, wave_address: usize) {
        let bank = (wave_address >> BANK_SHIFT) as u32 % BANK_COUNT;
        self.interrupt_pending |= interrupt_bit(bank) & self.interrupt_mask;
    }

    /// Produces one stereo sample, stepping every active
    /// channel. Returns clamped 16-bit `(left, right)`.
    fn step_sample(&mut self) -> (i32, i32) {
        if !self.enabled {
            return (0, 0);
        }

        let mut left = 0i32;
        let mut right = 0i32;

        for channel_index in 0..CHANNEL_COUNT {
            // Active low: a set bit disables the channel.
            if self.channel_on_off & (1 << channel_index) != 0 {
                continue;
            }
            let frequency_delta = self.channels[channel_index].frequency_delta;
            if frequency_delta == 0 {
                continue;
            }

            let mut wave_address = self.channels[channel_index].wave_address();
            let mut sample = self.wave_ram[wave_address];

            // A loop terminator rewinds to the loop start; if it sits at the end
            // of a bank it latches an interrupt. A second terminator right at the
            // loop start means the channel is effectively dead this sample.
            if sample == LOOP_TERMINATOR {
                if wave_address & 0xFFF == 0xFFF {
                    self.latch_bank_interrupt(wave_address);
                }
                self.channels[channel_index].position =
                    self.channels[channel_index].loop_position();
                wave_address = self.channels[channel_index].wave_address();
                sample = self.wave_ram[wave_address];
                if sample == LOOP_TERMINATOR {
                    continue;
                }
            }

            let pan = self.channels[channel_index].pan;
            let envelope = self.channels[channel_index].envelope as i32;
            let magnitude = (sample & 0x7F) as i32;
            let left_gain = (pan & 0x0F) as i32 * envelope;
            let right_gain = ((pan >> 4) & 0x0F) as i32 * envelope;
            let mut channel_left = (magnitude * left_gain) >> 5;
            let mut channel_right = (magnitude * right_gain) >> 5;
            // The MSB is the sign bit: a set bit is a positive sample.
            if sample & 0x80 == 0 {
                channel_left = -channel_left;
                channel_right = -channel_right;
            }
            left += channel_left;
            right += channel_right;

            // Advance the play position. Crossing into a new bank latches an
            // interrupt for the bank we left, and wrapping past the top of wave
            // RAM restarts at zero.
            let previous_bank = (wave_address >> BANK_SHIFT) & 0x0F;
            let next_position = self.channels[channel_index]
                .position
                .wrapping_add(frequency_delta as u32);
            self.channels[channel_index].position = next_position;
            let next_bank = (self.channels[channel_index].wave_address() >> BANK_SHIFT) & 0x0F;
            if previous_bank != next_bank {
                self.latch_bank_interrupt(wave_address);
                if next_bank == 0 {
                    self.channels[channel_index].position = 0;
                }
            }
        }

        (left.clamp(-32768, 32767), right.clamp(-32768, 32767))
    }

    /// Makes all samples up to `current_cycle`.
    pub fn sync(&mut self, current_cycle: u64) {
        if current_cycle >= self.next_sample_cycle {
            self.run_until(self.cycle_clock.time(current_cycle));
        }
    }

    /// Makes all samples up to `time`, with the sample at this instant included.
    fn run_until(&mut self, time: OutputTime) {
        for _ in 0..self.stream.due_samples(time) {
            let (left, right) = self.step_sample();
            let gain = self.output_gain / 32_768.0;
            self.stream
                .extend([[left, right].map(|sample| sample as f32 * gain)]);
        }
        self.next_sample_cycle = self
            .cycle_clock
            .ticks_before(self.stream.next_sample_time());
    }

    /// Writes the sound before the end of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.run_until(mixer.block_end());
        self.stream.write(mixer, [gain; 2]);
    }
}

#[cfg(test)]
mod tests {
    use test_support::{
        allocation::count_allocations,
        encoded_state::overwrite_after,
        sound::{assert_close, measure_aliasing, measure_tone},
    };

    use super::*;

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(16_000_000));
    /// Cycles of one sample.
    const PERIOD: u64 = 768;
    const DELAY: usize = 47;

    /// A register or wave RAM access for the tests with random accesses.
    #[derive(Clone, Copy, Debug)]
    enum Access {
        Register(u8, u8),
        WaveRam(u16, u8),
        InterruptMask(u8),
        TakeInterrupts,
        OutputGain(f32),
    }

    impl Access {
        fn apply(self, chip: &mut Rf5c68, cycle: u64) {
            match self {
                Self::Register(offset, value) => chip.write_register(offset, value, cycle),
                Self::WaveRam(offset, value) => chip.write_wave_ram(offset, value, cycle),
                Self::InterruptMask(value) => chip.set_interrupt_mask(value, cycle),
                Self::TakeInterrupts => {
                    chip.take_interrupt_pending(cycle);
                }
                Self::OutputGain(gain) => chip.set_output_gain(gain, cycle),
            }
        }
    }

    struct Random(u64);

    impl Random {
        /// Returns a number below `limit`.
        fn below(&mut self, limit: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) % limit
        }

        fn access(&mut self) -> Access {
            let value = self.below(256) as u8;
            match self.below(12) {
                0 | 1 => Access::Register(REG_FREQUENCY_HIGH, value),
                2 => Access::Register(REG_FREQUENCY_LOW, value),
                3 => Access::Register(REG_START_ADDRESS, value),
                4 => Access::Register(REG_LOOP_START_HIGH, value | 0x0F),
                5 => Access::Register(REG_LOOP_START_LOW, value | 0xE0),
                6 => Access::Register(REG_CONTROL, value | if value & 7 != 0 { 0x80 } else { 0 }),
                7 => Access::Register(REG_CHANNEL_ON_OFF, value),
                8 => Access::WaveRam(0xFFF, LOOP_TERMINATOR),
                9 => Access::WaveRam(self.below(0x1000) as u16, value),
                10 => Access::InterruptMask(value),
                _ => Access::TakeInterrupts,
            }
        }
    }

    /// A chip with random samples and channels that all play.
    fn random_chip(random: &mut Random) -> Rf5c68 {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        for byte in chip.wave_ram.iter_mut() {
            *byte = random.below(255) as u8;
        }
        for _ in 0..random.below(12) {
            chip.wave_ram[random.below(WAVE_RAM_SIZE as u64) as usize] = LOOP_TERMINATOR;
        }
        for channel in &mut chip.channels {
            channel.pan = 0xFF;
            channel.envelope = random.below(256) as u8;
            channel.start_page = random.below(256) as u8;
            channel.frequency_delta = random.below(0x4000) as u16;
            channel.loop_start = random.below(0x10000) as u16;
            channel.rewind_to_start();
        }
        chip.enabled = true;
        chip.channel_on_off = 0;
        chip.interrupt_mask = 0xFF;
        chip
    }

    fn new_mixer() -> StereoMixer {
        let mut mixer = StereoMixer::default();
        mixer.prepare_rates(&[RF5C68_SAMPLE_RATE]);
        mixer
    }

    fn read_block(chip: &mut Rf5c68, mixer: &mut StereoMixer, end: u64) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end));
        chip.write(mixer, 1.0);
        let mut output = vec![0.0; 1 << 17];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Plays random accesses in blocks of `block_cycles`.
    fn play_random_accesses(block_cycles: u64) -> Vec<f32> {
        const END: u64 = 4_000_000;
        let mut random = Random(3);
        let mut chip = random_chip(&mut random);
        let mut mixer = new_mixer();
        let mut output = Vec::new();
        let (mut cycle, mut block_end) = (0, block_cycles);
        while cycle < END {
            while block_end < cycle {
                output.extend(read_block(&mut chip, &mut mixer, block_end));
                block_end += block_cycles;
            }
            random.access().apply(&mut chip, cycle);
            Access::OutputGain(random.below(3) as f32).apply(&mut chip, cycle);
            cycle += random.below(20_000);
        }
        output.extend(read_block(&mut chip, &mut mixer, END));
        output
    }

    fn upload_sample(chip: &mut Rf5c68, address: u16, bytes: &[u8]) {
        for (index, &byte) in bytes.iter().enumerate() {
            chip.wave_ram[address as usize + index] = byte;
        }
    }

    /// Selects a channel for register access via the control register.
    fn select_channel(chip: &mut Rf5c68, channel: u8) {
        chip.write_register(REG_CONTROL, 0x40 | (channel & 0x07), 0);
    }

    #[test]
    fn control_register_selects_channel_and_bank() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.write_register(REG_CONTROL, 0x40 | 5, 0);
        assert_eq!(chip.channel_select, 5);
        // Bit 6 clear selects the wave-RAM window bank instead.
        chip.write_register(REG_CONTROL, 0x03, 0);
        assert_eq!(chip.wave_bank, 0x3000);
        assert!(!chip.enabled);
        chip.write_register(REG_CONTROL, 0x80, 0);
        assert!(chip.enabled);
    }

    #[test]
    fn wave_ram_window_is_banked() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.write_register(REG_CONTROL, 0x01, 0); // bank 1 -> offset 0x1000
        chip.write_wave_ram(0x010, 0x42, 0);
        assert_eq!(chip.wave_ram[0x1010], 0x42);
        assert_eq!(chip.read_wave_ram(0x010), 0x42);
    }

    #[test]
    fn start_address_seeds_play_position() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        select_channel(&mut chip, 0);
        chip.write_register(REG_START_ADDRESS, 0x20, 0);
        // Start page 0x20 -> wave address 0x2000.
        assert_eq!(chip.channels[0].wave_address(), 0x2000);
    }

    #[test]
    fn steps_positive_and_negative_samples_with_pan() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        // A positive sample (bit 7 set), magnitude 0x40, at address 0x0000.
        // 0xFF is the loop terminator, so avoid it by using 0xC0 = 0x80 | 0x40.
        upload_sample(&mut chip, 0x0000, &[0xC0]);
        select_channel(&mut chip, 0);
        chip.write_register(REG_ENVELOPE, 0xFF, 0);
        chip.write_register(REG_PAN, 0x0F, 0); // full left, zero right
        chip.write_register(REG_FREQUENCY_LOW, 0x00, 0);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0); // step 0x0800 = 1 byte/sample
        chip.write_register(REG_START_ADDRESS, 0x00, 0);
        chip.write_register(REG_CONTROL, 0x80, 0); // enable
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 0); // channel 0 on (active low)

        let (left, right) = chip.step_sample();
        // magnitude 0x40 * left gain (0x0F * 0xFF) >> 5, positive.
        let expected = (0x40 * (0x0F * 0xFF)) >> 5;
        assert_eq!(left, expected);
        assert_eq!(right, 0);
    }

    #[test]
    fn negative_sample_has_inverted_sign() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.wave_ram[0x0000] = 0x40; // bit 7 clear -> negative
        select_channel(&mut chip, 0);
        chip.write_register(REG_ENVELOPE, 0xFF, 0);
        chip.write_register(REG_PAN, 0xF0, 0); // full right
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0);
        chip.write_register(REG_START_ADDRESS, 0x00, 0);
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 0);

        let (left, right) = chip.step_sample();
        let magnitude = (0x40 * (0x0F * 0xFF)) >> 5;
        assert_eq!(left, 0);
        assert_eq!(right, -magnitude);
    }

    #[test]
    fn disabled_channel_and_chip_are_silent() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.wave_ram[0x0000] = 0xC0;
        select_channel(&mut chip, 0);
        chip.write_register(REG_ENVELOPE, 0xFF, 0);
        chip.write_register(REG_PAN, 0xFF, 0);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0);
        chip.write_register(REG_START_ADDRESS, 0x00, 0);
        // Chip not enabled yet.
        assert_eq!(chip.step_sample(), (0, 0));
        // Enable chip but leave all channels off (0xFF active low).
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFF, 0);
        assert_eq!(chip.step_sample(), (0, 0));
    }

    #[test]
    fn loop_terminator_rewinds_to_loop_start() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        // Sample at 0x0000 is a positive value, 0x0001 is the terminator, and the
        // loop start at 0x0000 replays it.
        chip.wave_ram[0x0000] = 0xC0;
        chip.wave_ram[0x0001] = LOOP_TERMINATOR;
        select_channel(&mut chip, 0);
        chip.write_register(REG_ENVELOPE, 0xFF, 0);
        chip.write_register(REG_PAN, 0x0F, 0);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0); // 1 byte/sample
        chip.write_register(REG_LOOP_START_LOW, 0x00, 0);
        chip.write_register(REG_LOOP_START_HIGH, 0x00, 0);
        chip.write_register(REG_START_ADDRESS, 0x00, 0);
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 0);

        let expected = (0x40 * (0x0F * 0xFF)) >> 5;
        // First sample plays byte 0, advances to byte 1.
        assert_eq!(chip.step_sample().0, expected);
        // Second sample hits the terminator at byte 1, rewinds to loop start 0,
        // and plays byte 0 again.
        assert_eq!(chip.step_sample().0, expected);
    }

    #[test]
    fn bank_terminator_latches_masked_interrupt() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        // Playable samples from 0x0F00 up to the last byte of bank 0 (0x0FFF),
        // where a terminator latches interrupt bit 0. The loop start (0x0000)
        // is left as a terminator so the channel goes silent afterwards.
        for address in 0x0F00..0x0FFF {
            chip.wave_ram[address] = 0xC0;
        }
        chip.wave_ram[0x0FFF] = LOOP_TERMINATOR;
        chip.wave_ram[0x0000] = LOOP_TERMINATOR;
        select_channel(&mut chip, 0);
        chip.set_interrupt_mask(0xFF, 0);
        chip.write_register(REG_ENVELOPE, 0xFF, 0);
        chip.write_register(REG_PAN, 0xFF, 0);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0);
        chip.write_register(REG_START_ADDRESS, 0x0F, 0); // start at 0x0F00
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 0);

        // Step until the play pointer reaches 0x0FFF.
        for _ in 0..0x100 {
            chip.step_sample();
            if chip.interrupt_asserted() {
                break;
            }
        }
        assert!(chip.interrupt_asserted());
        assert_eq!(chip.interrupt_mask(), 0xFF);
        assert_eq!(chip.take_interrupt_pending(0) & 0x01, 0x01);
        assert!(!chip.interrupt_asserted());
    }

    #[test]
    fn masked_out_bank_does_not_latch_interrupt() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        for address in 0x0F00..0x0FFF {
            chip.wave_ram[address] = 0xC0;
        }
        chip.wave_ram[0x0FFF] = LOOP_TERMINATOR;
        chip.wave_ram[0x0000] = LOOP_TERMINATOR;
        select_channel(&mut chip, 0);
        chip.set_interrupt_mask(0x00, 0); // all banks masked off
        chip.write_register(REG_ENVELOPE, 0xFF, 0);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0);
        chip.write_register(REG_START_ADDRESS, 0x0F, 0);
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 0);

        for _ in 0..0x100 {
            chip.step_sample();
        }
        assert!(!chip.interrupt_asserted());
    }

    #[test]
    fn samples_have_exact_times() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.wave_ram.fill(0xC0);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0);
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 5 * PERIOD - 1);
        for sample in 5..2_000 {
            chip.sync(sample * PERIOD - 1);
            assert_eq!(chip.channels[0].wave_address() as u64, sample - 5);
            chip.sync(sample * PERIOD);
            assert_eq!(chip.channels[0].wave_address() as u64, sample - 4);
        }
        let hour = 3_600 * 16_000_000;
        assert_eq!(
            chip.stream.due_samples(CYCLE_CLOCK.time(hour)) as u64 + 2_000,
            hour / PERIOD + 1
        );
    }

    #[test]
    fn interrupt_events_find_every_interrupt_at_its_exact_cycle() {
        const END: u64 = 40_000 * PERIOD;
        let mut interrupts = 0;
        for seed in 1..=40 {
            let mut random = Random(seed);
            let mut stepped = random_chip(&mut random);
            let mut driven = stepped.clone();
            let (mut expected, mut found) = (Vec::new(), Vec::new());
            let (mut cycle, mut events) = (0, 0u64);
            while cycle < END {
                let access_cycle = cycle + random.below(2_000 * PERIOD);
                let mut pending = stepped.interrupt_pending;
                for sample in cycle.div_ceil(PERIOD)..=access_cycle / PERIOD {
                    stepped.sync(sample * PERIOD);
                    if stepped.interrupt_pending != pending {
                        pending = stepped.interrupt_pending;
                        expected.push((sample * PERIOD, pending));
                    }
                }
                let mut pending = driven.interrupt_pending;
                while let Some(event) = driven.next_interrupt_cycle() {
                    if event > access_cycle {
                        break;
                    }
                    assert!(event >= cycle);
                    driven.sync(event);
                    events += 1;
                    if driven.interrupt_pending != pending {
                        pending = driven.interrupt_pending;
                        found.push((event, pending));
                    }
                }
                driven.sync(access_cycle);
                assert_eq!(driven.interrupt_pending, pending, "missed interrupt");

                let access = random.access();
                access.apply(&mut stepped, access_cycle);
                access.apply(&mut driven, access_cycle);
                if stepped != driven {
                    panic!("the chips differ after {access:?}");
                }
                cycle = access_cycle + 1;
            }
            assert_eq!(found, expected);
            assert!(events < END / PERIOD / 4, "{events} events");
            interrupts += found.len();
        }
        assert!(interrupts > 500, "{interrupts} interrupts");
    }

    #[test]
    fn interrupt_event_is_exact_without_a_loop() {
        for step in [0x07FF_u32, 0x0800, 0x0801, 0x1234, 0x0001, 0xFFFF] {
            for (position, bank) in [(0, 0), (0x1800 << 11, 1), ((0xFFFF << 11) + 5, 15)] {
                let bank_end = (bank + 1) << 23;
                let samples = samples_until_latch(position, step, interrupt_bit(bank)).unwrap();
                let last_byte = (bank_end - 2_048_u32).saturating_sub(position);
                assert!(samples <= (bank_end - position).div_ceil(step));
                assert!(samples > last_byte / step);
            }
        }
        // The banks 14 and 15 come before the wrap to the wanted bank 4.
        let samples = samples_until_latch(14 << 23, 0x0800, interrupt_bit(4)).unwrap();
        assert_eq!(samples, (2 + 5) * 4_096);
        assert_eq!(samples_until_latch(0, 0x0800, 0), None);
    }

    #[test]
    fn pending_interrupts_need_no_event() {
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.write_register(REG_FREQUENCY_HIGH, 0x08, 0);
        chip.write_register(REG_LOOP_START_LOW, 0xFF, 0);
        chip.write_register(REG_LOOP_START_HIGH, 0x0F, 0);
        chip.write_register(REG_CONTROL, 0x80, 0);
        chip.write_register(REG_CHANNEL_ON_OFF, 0xFE, 0);
        assert_eq!(chip.next_interrupt_cycle(), None);
        // The loop start is a terminator at the end of a bank. Every sample asks for the interrupt.
        chip.set_interrupt_mask(0x01, 0);
        let event = chip.next_interrupt_cycle().unwrap();
        assert_eq!(event, PERIOD);
        chip.sync(event);
        assert!(!chip.interrupt_asserted());
        chip.sync(chip.next_interrupt_cycle().unwrap());
        assert!(chip.interrupt_asserted());
        assert_eq!(chip.next_interrupt_cycle(), None);
        assert_eq!(chip.take_interrupt_pending(10 * PERIOD), 0x01);
        assert_eq!(chip.next_interrupt_cycle(), Some(11 * PERIOD));
    }

    #[test]
    fn tones_have_the_common_delay_full_level_and_no_images() {
        // 64 bytes hold one period. A sample advances by three bytes.
        let frequency = 62_500.0 / 3.0 * 3.0 / 64.0;
        let mut chip = Rf5c68::new(CYCLE_CLOCK);
        chip.channels[0].pan = 0xFF;
        chip.channels[0].frequency_delta = 0x1800;
        for (index, byte) in chip.wave_ram.iter_mut().enumerate() {
            let level = 100.0 * (std::f64::consts::TAU * index as f64 / 64.0).sin();
            *byte = level.abs().round() as u8 | if level >= 0.0 { 0x80 } else { 0 };
        }
        chip.enabled = true;
        chip.channel_on_off = 0xFE;
        let output = read_block(&mut chip, &mut new_mixer(), 8_000_000);
        let left: Vec<f32> = output.iter().step_by(2).copied().collect();
        let amplitude = 100.0 * 15.0 * 255.0 / 32.0 / 32_768.0;
        let tone = measure_tone(&left, frequency, amplitude, DELAY);
        assert!(tone.gain.abs() < 0.05, "{tone:?}");
        assert!((tone.delay - DELAY as f64).abs() < 1e-3, "{tone:?}");
        let aliasing = measure_aliasing(&left, &[frequency]);
        assert!(aliasing < -55.0, "{aliasing}");
    }

    #[test]
    fn output_is_equal_for_every_block_split() {
        let expected = play_random_accesses(4_000_000);
        assert!(expected.iter().any(|sample| sample.abs() > 0.1));
        for block_cycles in [80_000, 7_919, 333] {
            assert_close(&play_random_accesses(block_cycles), &expected, 1e-6);
        }
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 160_000;
        let mut random = Random(5);
        let mut mixer = new_mixer();
        let mut chip = random_chip(&mut random);
        let mut output = vec![0.0; 4_096];
        let mut play = |chip: &mut Rf5c68, blocks: std::ops::Range<u64>| {
            for block in blocks {
                for step in 0..8 {
                    let cycle = block * BLOCK_CYCLES + step * 20_000;
                    random.access().apply(chip, cycle);
                }
                mixer.open_block(CYCLE_CLOCK.time((block + 1) * BLOCK_CYCLES));
                chip.write(&mut mixer, 1.0);
                mixer.read(1.0, &mut output);
            }
        };
        let (allocations, ()) = count_allocations(|| play(&mut chip, 0..20));
        assert_eq!(allocations, 0);
        let mut restored = Rf5c68::new(CYCLE_CLOCK);
        restored.restore_state(chip.clone()).unwrap();
        let (allocations, ()) = count_allocations(|| play(&mut restored, 20..40));
        assert_eq!(allocations, 0);
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        let mut random = Random(9);
        let mut chip = random_chip(&mut random);
        for step in 0..50 {
            random.access().apply(&mut chip, step * 10_000);
        }
        chip.set_output_gain(0.5, 490_100);
        let encoded = save_state::encode_runtime_state(&chip);
        let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        let mut restored = Rf5c68::new(CYCLE_CLOCK);
        restored.restore_state(decoded).unwrap();
        assert!(restored == chip);
        for step in 50..100 {
            let access = random.access();
            access.apply(&mut chip, step * 10_000);
            access.apply(&mut restored, step * 10_000);
        }
        assert_eq!(restored.next_interrupt_cycle(), chip.next_interrupt_cycle());
        assert_eq!(
            read_block(&mut restored, &mut new_mixer(), 2_000_000),
            read_block(&mut chip, &mut new_mixer(), 2_000_000)
        );
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = Rf5c68::new(CYCLE_CLOCK);
        let valid = target.clone();
        let invalid: [fn(&mut Rf5c68); 9] = [
            |state| state.cycle_clock = Clock::new(Rate::from_hertz(1)),
            |state| state.channel_select = 8,
            |state| state.wave_bank = WAVE_RAM_SIZE,
            |state| state.channels[7].position = POSITION_END,
            |state| state.channels[0].position = u32::MAX,
            |state| state.next_sample_cycle = 1,
            |state| state.output_gain = f32::NAN,
            |state| state.stream.set_rate(Rate::from_hertz(20_000)),
            |state| state.stream.extend([[f32::INFINITY; 2]]),
        ];
        for change in invalid {
            let mut state = valid.clone();
            change(&mut state);
            assert!(target.restore_state(state).is_err());
            assert!(target == valid);
        }
    }

    #[test]
    fn states_with_broken_clocks_are_rejected() {
        let mut target = Rf5c68::new(CYCLE_CLOCK);
        let valid = save_state::encode_runtime_state(&target);
        // The clock of the stream follows the cycle clock. A clock starts with its numerator and its
        // denominator.
        let cycle_clock = save_state::encode_runtime_state(&CYCLE_CLOCK);
        for distance in [0, 4, cycle_clock.len(), cycle_clock.len() + 4] {
            let mut encoded = valid.clone();
            overwrite_after(&mut encoded, &cycle_clock, distance, &[0; 4]);
            let state = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
            assert!(target.restore_state(state).is_err(), "{distance}");
        }
    }
}
