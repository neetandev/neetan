//! OKI MSM6258 ADPCM voice synthesizer.
//!
//! The chip decodes 4-bit OKI ADPCM nibbles in the 12-bit signal domain and
//! plays the result through the built-in DAC at full output swing. One
//! command register starts and stops playback, and one data register accepts
//! an encoded byte holding two nibbles.
//!
//! # Time of the samples
//!
//! The sampling rate is the master clock divided by the divider ratio. The host
//! paces the data with one decode tick per encoded byte. [`Msm6258::next_byte_cycle`]
//! gives the time of the tick. The tick decodes both nibbles, the low nibble
//! first. Without a byte it repeats the held sample with a slow decay. The first
//! sample sounds at the tick and the second one sampling period later. A
//! playback starts with a tick without a byte. A stop continues the decay with
//! one step per sampling period until silence.
//!
//! A change of the clock or the divider scales the rest of the present period.
//! The output lines fade over a fixed time that is independent of the sampling
//! rate.
//!
//! The signal processing follows XEiJ, not MAME: the ADPCM signal is decoded
//! in the full 12-bit domain and played at full output swing, instead of
//! MAME's 10-bit clamp that saturates loud content and plays it at a quarter
//! of the mix scale.

use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, OutputTime, Rate, SampleStream, StereoMixer};

/// High master clock in Hz.
pub const MSM6258_CLOCK_HIGH_HZ: u32 = 8_000_000;
/// Low master clock in Hz.
pub const MSM6258_CLOCK_LOW_HZ: u32 = 4_000_000;

/// All sampling rates of the chip.
pub const MSM6258_SAMPLE_RATES: [Rate; 5] = [
    Rate::new(MSM6258_CLOCK_LOW_HZ, 1024),
    Rate::new(MSM6258_CLOCK_LOW_HZ, 768),
    Rate::new(MSM6258_CLOCK_HIGH_HZ, 1024),
    Rate::new(MSM6258_CLOCK_HIGH_HZ, 768),
    Rate::new(MSM6258_CLOCK_HIGH_HZ, 512),
];

/// Samples that wait for the end of a block without an allocation.
const RESERVED_SAMPLES: usize = 2048;

/// Steps of an output line gain transition per second.
const PAN_FADE_STEPS_PER_SECOND: u32 = 62_500;
/// Number of steps of an output line gain transition.
const PAN_FADE_STEPS: u16 = 1024;

/// Status bit reporting active playback.
const STATUS_PLAYING: u8 = 0x80;
/// Status bits that always read as set.
const STATUS_FIXED: u8 = 0x40;
/// Command bit requesting playback stop.
const COMMAND_STOP: u8 = 0x01;
/// Command bit requesting playback start.
const COMMAND_PLAY: u8 = 0x02;

/// Samples of one encoded byte.
const SAMPLES_PER_BYTE: u64 = 2;

/// Quantizer step sizes indexed by the predictor index: floor(16 * 1.1^p).
const STEP_TABLE: [i32; 49] = [
    16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130,
    143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796,
    876, 963, 1060, 1166, 1282, 1411, 1552,
];

/// Predictor index adjustment indexed by the low three nibble bits.
const PREDICTOR_ADJUSTMENT: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// Decoded samples are held shifted left by four bits so the under-run decay
/// moves in sixteenth steps of one 12-bit unit.
const SAMPLE_SHIFT: i32 = 4;
/// Lower clamp of the 12-bit ADPCM signal in the shifted domain.
const SAMPLE_MINIMUM: i32 = -2048 << SAMPLE_SHIFT;
/// Upper clamp of the 12-bit ADPCM signal in the shifted domain.
const SAMPLE_MAXIMUM: i32 = 2047 << SAMPLE_SHIFT;
/// Scale converting the shifted signal through the 16-bit PCM mix domain.
const SAMPLE_NORMALIZATION: f32 = 32768.0;

/// Playback state change reported by a command write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msm6258Command {
    /// Playback started; the host should begin requesting data.
    Started,
    /// Playback stopped; the host should stop requesting data.
    Stopped,
    /// The command changed nothing.
    Unchanged,
}

save_state::runtime_state_enum! {
/// Sampling-clock divider selected by the X68000 PPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msm6258Divider {
    /// Divide the master clock by 1024.
    Divide1024 = 0,
    /// Divide the master clock by 768.
    Divide768 = 1,
    /// Divide the master clock by 512.
    Divide512 = 2,
    /// Reserved selection that inhibits sample pacing.
    Inhibited = 3,
}}

impl Msm6258Divider {
    /// Decodes the two PPI divider bits.
    const fn from_bits(bits: u8) -> Self {
        match bits & 3 {
            0 => Self::Divide1024,
            1 => Self::Divide768,
            2 => Self::Divide512,
            _ => Self::Inhibited,
        }
    }

    /// Returns the divider ratio, or `None` when pacing is inhibited.
    pub const fn ratio(self) -> Option<u32> {
        match self {
            Self::Divide1024 => Some(1024),
            Self::Divide768 => Some(768),
            Self::Divide512 => Some(512),
            Self::Inhibited => None,
        }
    }
}

save_state::runtime_state! {
/// Gain transition of an output line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PanEnvelope {
    position: u16,
    enabled: bool,
}}

impl PanEnvelope {
    const fn disabled() -> Self {
        Self {
            position: 0,
            enabled: false,
        }
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Returns the gain of the present position and advances it by `steps`.
    fn next_gain(&mut self, steps: u16) -> f32 {
        let gain = match self.position {
            0 => 0.0,
            PAN_FADE_STEPS => 1.0,
            position => {
                let phase = std::f32::consts::PI * f32::from(position) / f32::from(PAN_FADE_STEPS);
                0.5 - 0.5 * phase.cos()
            }
        };
        if self.enabled {
            self.position = self.position.saturating_add(steps).min(PAN_FADE_STEPS);
        } else {
            self.position = self.position.saturating_sub(steps);
        }
        gain
    }
}

save_state::runtime_state! {
/// An OKI MSM6258 ADPCM voice synthesizer.
#[derive(Debug, Clone, PartialEq)]
pub struct Msm6258 {
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    /// Samples of the voice. The clock of the stream is the sampling clock.
    stream: SampleStream<[f32; 2]>,
    playing: bool,
    pending_byte: Option<u8>,
    predictor_index: u8,
    held_sample: i32,
    /// Whether the held sample is the second one of a byte and waits for its time.
    second_sample_waits: bool,
    clock_low: bool,
    divider: Msm6258Divider,
    last_valid_divider: Msm6258Divider,
    left_pan: PanEnvelope,
    right_pan: PanEnvelope,
}}

impl Msm6258 {
    /// Creates a silent chip. `cycle_clock` is the clock of all cycle parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        let rate = Rate::new(MSM6258_CLOCK_HIGH_HZ, 512);
        Self {
            cycle_clock,
            stream: SampleStream::new(rate, cycle_clock.time(0), RESERVED_SAMPLES),
            playing: false,
            pending_byte: None,
            predictor_index: 0,
            held_sample: 0,
            second_sample_waits: false,
            clock_low: false,
            divider: Msm6258Divider::Divide512,
            last_valid_divider: Msm6258Divider::Divide512,
            left_pan: PanEnvelope::disabled(),
            right_pan: PanEnvelope::disabled(),
        }
    }

    /// Validates a captured chip against the clock of this chip.
    pub fn validate_state(&self, state: &Self) -> Result<(), StateValidationError> {
        state.stream.validate_state(&())?;
        if state.cycle_clock != self.cycle_clock
            || state.last_valid_divider == Msm6258Divider::Inhibited
            || (state.divider != Msm6258Divider::Inhibited
                && state.divider != state.last_valid_divider)
            || state.stream.rate() != state.sample_rate()
            || usize::from(state.predictor_index) >= STEP_TABLE.len()
            || !(SAMPLE_MINIMUM..=SAMPLE_MAXIMUM).contains(&state.held_sample)
            || state.left_pan.position > PAN_FADE_STEPS
            || state.right_pan.position > PAN_FADE_STEPS
        {
            return Err(StateValidationError::new("MSM6258 state is invalid"));
        }
        Ok(())
    }

    /// Replaces the voice and its waiting samples after the validation of `state`.
    pub fn restore_state(&mut self, state: Self) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.stream.restore_state(state.stream)?;
        self.playing = state.playing;
        self.pending_byte = state.pending_byte;
        self.predictor_index = state.predictor_index;
        self.held_sample = state.held_sample;
        self.second_sample_waits = state.second_sample_waits;
        self.clock_low = state.clock_low;
        self.divider = state.divider;
        self.last_valid_divider = state.last_valid_divider;
        self.left_pan = state.left_pan;
        self.right_pan = state.right_pan;
        Ok(())
    }

    /// Resets the chip to its power-on state. The sound before `current_cycle` remains.
    pub fn reset(&mut self, current_cycle: u64) {
        self.sync(current_cycle);
        self.playing = false;
        self.pending_byte = None;
        self.predictor_index = 0;
        self.held_sample = 0;
        self.second_sample_waits = false;
        self.clock_low = false;
        self.divider = Msm6258Divider::Divide512;
        self.last_valid_divider = Msm6258Divider::Divide512;
        self.left_pan = PanEnvelope::disabled();
        self.right_pan = PanEnvelope::disabled();
        self.stream.set_rate(self.sample_rate());
    }

    /// Reads the status register.
    pub fn read_status(&self) -> u8 {
        STATUS_FIXED | if self.playing { STATUS_PLAYING } else { 0 }
    }

    /// Writes the command register, reporting the playback state change.
    pub fn write_command(&mut self, value: u8, current_cycle: u64) -> Msm6258Command {
        self.sync(current_cycle);
        if value & COMMAND_STOP != 0 {
            let was_playing = self.playing;
            self.playing = false;
            self.pending_byte = None;
            self.predictor_index = 0;
            if !was_playing {
                return Msm6258Command::Unchanged;
            }
            if self.divider == Msm6258Divider::Inhibited {
                self.start_decay_of_an_inhibited_voice(current_cycle);
            }
            return Msm6258Command::Stopped;
        }
        if value & COMMAND_PLAY != 0 && !self.playing {
            self.playing = true;
            self.pending_byte = None;
            self.second_sample_waits = false;
            if self.divider != Msm6258Divider::Inhibited {
                let start = self.cycle_clock.time(current_cycle);
                self.stream.restart(self.sample_rate(), start);
                self.consume_byte_tick();
            }
            return Msm6258Command::Started;
        }
        Msm6258Command::Unchanged
    }

    /// Lets the held sample decay from `current_cycle` on.
    fn start_decay_of_an_inhibited_voice(&mut self, current_cycle: u64) {
        let start = self.cycle_clock.time(current_cycle);
        if self.stream.due_samples(start) > 0 {
            self.stream.restart(self.sample_rate(), start);
        }
    }

    /// Writes one encoded byte, returning whether playback accepted it.
    pub fn write_data(&mut self, value: u8) -> bool {
        if !self.playing {
            return false;
        }
        self.pending_byte = Some(value);
        true
    }

    /// Selects the master clock (true selects the low 4 MHz clock).
    pub fn set_clock_low(&mut self, low: bool, current_cycle: u64) {
        self.sync(current_cycle);
        self.clock_low = low;
        self.update_sample_rate(current_cycle);
    }

    /// Selects the sampling-rate divider from the two divider bits.
    ///
    /// A valid divider after an inhibited one restarts the pacing with a full
    /// byte period.
    pub fn set_divider(&mut self, bits: u8, current_cycle: u64) {
        self.sync(current_cycle);
        let was_inhibited = self.divider == Msm6258Divider::Inhibited;
        self.divider = Msm6258Divider::from_bits(bits);
        if self.divider == Msm6258Divider::Inhibited {
            return;
        }
        self.last_valid_divider = self.divider;
        if was_inhibited && self.playing {
            let start = self.cycle_clock.time(current_cycle);
            let rate = self.sample_rate();
            let first_sample = Clock::starting_at(rate, start).time(SAMPLES_PER_BYTE);
            self.second_sample_waits = false;
            self.stream.restart(rate, first_sample);
        } else {
            self.update_sample_rate(current_cycle);
        }
    }

    /// Enables or disables the left and right output lines.
    pub fn set_output_enable(&mut self, left: bool, right: bool, current_cycle: u64) {
        self.sync(current_cycle);
        self.left_pan.set_enabled(left);
        self.right_pan.set_enabled(right);
    }

    /// Returns whether playback is active.
    pub fn playing(&self) -> bool {
        self.playing
    }

    /// Returns the selected master clock in Hz.
    pub fn master_clock_hz(&self) -> u32 {
        if self.clock_low {
            MSM6258_CLOCK_LOW_HZ
        } else {
            MSM6258_CLOCK_HIGH_HZ
        }
    }

    /// Returns the selected divider ratio.
    pub fn divider(&self) -> Msm6258Divider {
        self.divider
    }

    /// Returns the selected divider ratio when sample pacing is enabled.
    pub fn divider_ratio(&self) -> Option<u32> {
        self.divider.ratio()
    }

    /// Returns the selected sampling rate in Hz, rounded down.
    pub fn sampling_rate_hz(&self) -> Option<u32> {
        self.divider_ratio()
            .map(|divider| self.master_clock_hz() / divider)
    }

    /// Returns the ratio of the last valid divider.
    fn last_valid_ratio(&self) -> u32 {
        self.last_valid_divider
            .ratio()
            .expect("the remembered divider is valid")
    }

    /// Returns the sampling rate of the last valid divider.
    fn sample_rate(&self) -> Rate {
        Rate::new(self.master_clock_hz(), self.last_valid_ratio())
    }

    /// Returns the steps of an output line gain transition in one sampling period.
    fn pan_fade_steps(&self) -> u16 {
        (PAN_FADE_STEPS_PER_SECOND * self.last_valid_ratio() / self.master_clock_hz()) as u16
    }

    /// Applies the selected sampling rate from `current_cycle` on.
    fn update_sample_rate(&mut self, current_cycle: u64) {
        let rate = self.sample_rate();
        if rate != self.stream.rate() {
            self.stream
                .set_rate_at(rate, self.cycle_clock.time(current_cycle));
        }
    }

    /// Returns whether an encoded byte is already waiting for the next tick.
    pub fn data_pending(&self) -> bool {
        self.pending_byte.is_some()
    }

    /// Returns the first cycle at or after the next decode tick.
    pub fn next_byte_cycle(&self) -> Option<u64> {
        if !self.playing || self.divider == Msm6258Divider::Inhibited {
            return None;
        }
        let time = self.stream.time_after(u64::from(self.second_sample_waits));
        Some(self.cycle_clock.ticks_before(time))
    }

    /// Performs the next decode tick covering one encoded byte (two samples),
    /// returning whether playback continues and wants the next byte.
    pub fn consume_byte_tick(&mut self) -> bool {
        if !self.playing || self.divider == Msm6258Divider::Inhibited {
            return false;
        }
        if self.second_sample_waits {
            self.push_held_sample();
        }
        if let Some(byte) = self.pending_byte.take() {
            let low_nibble = if byte == 0x00 && self.held_sample >= 0 {
                0x08
            } else if byte == 0x88 && self.held_sample < 0 {
                0x00
            } else {
                byte & 0x0F
            };
            self.decode_nibble(low_nibble);
            self.push_held_sample();
            self.decode_nibble(byte >> 4);
        } else {
            self.decay_held_sample();
            self.push_held_sample();
            self.decay_held_sample();
        }
        self.second_sample_waits = true;
        true
    }

    /// Makes all samples up to `current_cycle` that need no decode tick.
    fn sync(&mut self, current_cycle: u64) {
        self.run_until(self.cycle_clock.time(current_cycle));
    }

    /// Makes all samples up to `time` that need no decode tick.
    fn run_until(&mut self, time: OutputTime) {
        let mut due_samples = self.stream.due_samples(time);
        if due_samples > 0 && self.second_sample_waits {
            self.push_held_sample();
            due_samples -= 1;
        }
        while due_samples > 0 && !self.playing && self.held_sample != 0 {
            self.decay_held_sample();
            self.push_held_sample();
            due_samples -= 1;
        }
    }

    /// Decodes one nibble into the held sample and predictor index.
    fn decode_nibble(&mut self, nibble: u8) {
        let step = STEP_TABLE[self.predictor_index as usize];
        let mut magnitude = step >> 3;
        if nibble & 4 != 0 {
            magnitude += step;
        }
        if nibble & 2 != 0 {
            magnitude += step >> 1;
        }
        if nibble & 1 != 0 {
            magnitude += step >> 2;
        }
        let delta = if nibble & 8 != 0 {
            -magnitude
        } else {
            magnitude
        };
        self.held_sample =
            (self.held_sample + (delta << SAMPLE_SHIFT)).clamp(SAMPLE_MINIMUM, SAMPLE_MAXIMUM);
        let adjusted =
            i32::from(self.predictor_index) + PREDICTOR_ADJUSTMENT[(nibble & 7) as usize];
        self.predictor_index = adjusted.clamp(0, 48) as u8;
    }

    /// Lowers the magnitude of the held sample by one shifted unit.
    fn decay_held_sample(&mut self) {
        self.held_sample -= self.held_sample.signum();
    }

    /// Adds the held sample to the stream as the next sample.
    fn push_held_sample(&mut self) {
        let level = self.held_sample as f32 / SAMPLE_NORMALIZATION;
        let steps = self.pan_fade_steps();
        let gains = [&mut self.left_pan, &mut self.right_pan].map(|pan| pan.next_gain(steps));
        self.stream.extend([gains.map(|gain| level * gain)]);
        self.second_sample_waits = false;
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

    /// The cycles are the high master clock.
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(MSM6258_CLOCK_HIGH_HZ));
    const DELAY: usize = 47;
    const RIGHT_OFF: [bool; 2] = [true, false];

    /// The clock and divider selections with the cycles of their sampling period.
    const SELECTIONS: [(bool, u8, u64); 6] = [
        (false, 0, 1024),
        (false, 1, 768),
        (false, 2, 512),
        (true, 0, 2048),
        (true, 1, 1536),
        (true, 2, 1024),
    ];

    /// A chip with the rate of `selection` and complete gain on both sides.
    fn open_chip((clock_low, divider, _): (bool, u8, u64)) -> Msm6258 {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        chip.set_clock_low(clock_low, 0);
        chip.set_divider(divider, 0);
        for pan in [&mut chip.left_pan, &mut chip.right_pan] {
            *pan = PanEnvelope {
                position: PAN_FADE_STEPS,
                enabled: true,
            };
        }
        chip
    }

    fn new_mixer() -> StereoMixer {
        let mut mixer = StereoMixer::default();
        mixer.prepare_rates(&MSM6258_SAMPLE_RATES);
        mixer
    }

    /// Serves all decode ticks up to `end` with the bytes of a counter.
    fn serve_ticks(chip: &mut Msm6258, end: u64) {
        while let Some(cycle) = chip.next_byte_cycle().filter(|cycle| *cycle <= end) {
            chip.write_data((cycle >> 9) as u8);
            chip.consume_byte_tick();
        }
    }

    fn read_block(chip: &mut Msm6258, mixer: &mut StereoMixer, end: u64) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end));
        chip.write(mixer, 1.0);
        let mut output = vec![0.0; 1 << 17];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// The left side of a stream with the levels `samples` from `start` on.
    fn stream_output(rate: Rate, start: u64, samples: &[i32], end: u64) -> Vec<f32> {
        let mut mixer = new_mixer();
        let mut stream = SampleStream::new(rate, CYCLE_CLOCK.time(start), samples.len());
        stream.extend(samples.iter().map(|sample| *sample as f32 / 32_768.0));
        mixer.open_block(CYCLE_CLOCK.time(end));
        stream.write(&mut mixer, [1.0; 2]);
        let mut output = vec![0.0; 1 << 17];
        let count = mixer.read(1.0, &mut output);
        left(&output[..count])
    }

    fn left(output: &[f32]) -> Vec<f32> {
        output.iter().step_by(2).copied().collect()
    }

    /// Plays with changes of the rate and the output lines, a stop and a start in blocks of
    /// `block_cycles`.
    fn play_changes(block_cycles: u64) -> Vec<f32> {
        const END: u64 = 1_600_000;
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        let mut mixer = new_mixer();
        let mut output = Vec::new();
        let mut block_end = block_cycles;
        for step in 0..=END / 10_007 {
            let cycle = step * 10_007;
            while block_end < cycle {
                serve_ticks(&mut chip, block_end);
                output.extend(read_block(&mut chip, &mut mixer, block_end));
                block_end += block_cycles;
            }
            serve_ticks(&mut chip, cycle);
            change(&mut chip, step, cycle);
        }
        serve_ticks(&mut chip, END);
        output.extend(read_block(&mut chip, &mut mixer, END));
        output
    }

    fn change(chip: &mut Msm6258, step: u64, cycle: u64) {
        match step % 16 {
            0 | 9 => {
                chip.write_command(COMMAND_PLAY, cycle);
            }
            1 => chip.set_output_enable(true, true, cycle),
            3 => chip.set_divider((step / 16) as u8, cycle),
            5 => chip.set_clock_low(step & 16 != 0, cycle),
            7 => {
                chip.write_command(COMMAND_STOP, cycle);
            }
            11 => chip.set_divider(2, cycle),
            14 => chip.set_output_enable(false, true, cycle),
            _ => {}
        }
    }

    #[test]
    fn status_reports_the_playback_bit() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        assert_eq!(chip.read_status(), 0x40);
        assert_eq!(chip.write_command(0x02, 0), Msm6258Command::Started);
        assert_eq!(chip.read_status(), 0xC0);
        assert_eq!(chip.write_command(0x01, 0), Msm6258Command::Stopped);
        assert_eq!(chip.read_status(), 0x40);
    }

    #[test]
    fn commands_report_only_real_state_changes() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        assert_eq!(chip.write_command(0x01, 0), Msm6258Command::Unchanged);
        assert_eq!(chip.write_command(0x02, 0), Msm6258Command::Started);
        assert_eq!(chip.write_command(0x02, 0), Msm6258Command::Unchanged);
        assert_eq!(chip.write_command(0x03, 0), Msm6258Command::Stopped);
    }

    #[test]
    fn data_writes_require_active_playback() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        assert!(!chip.write_data(0x11));
        chip.write_command(0x02, 0);
        assert!(chip.write_data(0x11));
    }

    #[test]
    fn sampling_rates_follow_the_clock_and_divider() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        let expectations = [
            (false, 0, 7_812, 8),
            (false, 1, 10_416, 6),
            (false, 2, 15_625, 4),
            (true, 0, 3_906, 16),
            (true, 1, 5_208, 12),
            (true, 2, 7_812, 8),
        ];
        for (clock_low, divider, rate, fade_steps) in expectations {
            chip.set_clock_low(clock_low, 0);
            chip.set_divider(divider, 0);
            assert_eq!(chip.sampling_rate_hz(), Some(rate));
            assert_eq!(chip.pan_fade_steps(), fade_steps);
        }
        chip.set_divider(3, 0);
        assert_eq!(chip.divider(), Msm6258Divider::Inhibited);
        assert_eq!(chip.divider_ratio(), None);
        assert_eq!(chip.sampling_rate_hz(), None);
        assert_eq!(chip.next_byte_cycle(), None);
    }

    #[test]
    fn decode_matches_hand_computed_oki_steps() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        chip.write_command(0x02, 0);

        // Nibble 0x2 at index 0: step 16, delta 8 + 2 = 10, index stays 0.
        // Nibble 0x7 at index 0: delta 16 + 8 + 4 + 2 = 30, index rises to 8.
        chip.write_data(0x72);
        assert!(chip.consume_byte_tick());
        assert_eq!(chip.held_sample >> SAMPLE_SHIFT, 40);
        assert_eq!(chip.predictor_index, 8);

        // Nibble 0xF at index 8: step 34, delta -(34+17+8+4) = -63, index 16.
        // Nibble 0x0 at index 16: step 73, delta 9, index falls to 15.
        chip.write_data(0x0F);
        assert!(chip.consume_byte_tick());
        assert_eq!(chip.held_sample >> SAMPLE_SHIFT, 40 - 63 + 9);
        assert_eq!(chip.predictor_index, 15);
    }

    #[test]
    fn predictor_index_clamps_at_both_ends() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        chip.write_command(0x02, 0);
        for _ in 0..10 {
            chip.write_data(0x00);
            chip.consume_byte_tick();
        }
        assert_eq!(chip.predictor_index, 0);
        for _ in 0..30 {
            chip.write_data(0x77);
            chip.consume_byte_tick();
        }
        assert_eq!(chip.predictor_index, 48);
    }

    #[test]
    fn held_sample_clamps_to_ten_bits() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        chip.write_command(0x02, 0);
        for _ in 0..200 {
            chip.write_data(0x77);
            chip.consume_byte_tick();
        }
        assert_eq!(chip.held_sample, SAMPLE_MAXIMUM);
        for _ in 0..400 {
            chip.write_data(0xFF);
            chip.consume_byte_tick();
        }
        assert_eq!(chip.held_sample, SAMPLE_MINIMUM);
    }

    #[test]
    fn zero_byte_correction_matches_golden_states() {
        let mut positive = Msm6258::new(CYCLE_CLOCK);
        positive.write_command(0x02, 0);
        positive.write_data(0x77);
        positive.consume_byte_tick();
        assert_eq!(
            (
                positive.held_sample >> SAMPLE_SHIFT,
                positive.predictor_index
            ),
            (93, 16)
        );
        positive.write_data(0x00);
        positive.consume_byte_tick();
        assert_eq!(
            (
                positive.held_sample >> SAMPLE_SHIFT,
                positive.predictor_index
            ),
            (92, 14)
        );
        positive.write_data(0x88);
        positive.consume_byte_tick();
        assert_eq!(
            (
                positive.held_sample >> SAMPLE_SHIFT,
                positive.predictor_index
            ),
            (79, 12)
        );

        let mut negative = Msm6258::new(CYCLE_CLOCK);
        negative.write_command(0x02, 0);
        negative.write_data(0xFF);
        negative.consume_byte_tick();
        assert_eq!(
            (
                negative.held_sample >> SAMPLE_SHIFT,
                negative.predictor_index
            ),
            (-93, 16)
        );
        negative.write_data(0x88);
        negative.consume_byte_tick();
        assert_eq!(
            (
                negative.held_sample >> SAMPLE_SHIFT,
                negative.predictor_index
            ),
            (-92, 14)
        );
    }

    #[test]
    fn under_run_decays_the_held_sample() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        chip.write_command(COMMAND_PLAY, 0);
        chip.write_data(0x77);
        chip.consume_byte_tick();
        let held_before = chip.held_sample;
        assert!(chip.consume_byte_tick());
        assert_eq!(chip.held_sample, held_before - 2);
    }

    #[test]
    fn samples_sound_at_the_tick_and_one_period_later() {
        const START: u64 = 10_000;
        const BYTES: [u8; 40] = [
            0x77, 0x77, 0x77, 0x08, 0x9F, 0xFF, 0xFF, 0xFF, 0x21, 0x70, 0x07, 0x77, 0x89, 0x01,
            0x57, 0x31, 0x0F, 0xF0, 0x44, 0xCC, 0x77, 0x77, 0x77, 0x77, 0xFF, 0xFF, 0xFF, 0xFF,
            0x34, 0x43, 0xCB, 0xBC, 0x01, 0x10, 0x07, 0x70, 0x08, 0x80, 0x7F, 0xF7,
        ];
        for selection in SELECTIONS {
            let period = selection.2;
            let mut chip = open_chip(selection);
            let mut decoder = chip.clone();
            chip.write_command(COMMAND_PLAY, START);
            let mut samples = vec![0, 0];
            for (index, byte) in (1..).zip(BYTES) {
                assert_eq!(chip.next_byte_cycle(), Some(START + index * 2 * period));
                assert!(chip.write_data(byte));
                assert!(chip.consume_byte_tick());
                for nibble in [byte & 0x0F, byte >> 4] {
                    decoder.decode_nibble(nibble);
                    samples.push(decoder.held_sample);
                }
            }
            let end = START + samples.len() as u64 * period;
            let output = left(&read_block(&mut chip, &mut new_mixer(), end));
            let expected = stream_output(chip.sample_rate(), START, &samples, end);
            assert!(expected.iter().any(|sample| sample.abs() > 0.05));
            assert_close(&output, &expected, 1e-6);
        }
    }

    #[test]
    fn rate_changes_scale_the_rest_of_the_byte() {
        // A phase counter with all sampling periods as whole steps per cycle.
        const PHASES: u64 = 6_144;
        for seed in 1..=20u64 {
            let mut chip = Msm6258::new(CYCLE_CLOCK);
            let mut selection = 2;
            let mut random = seed;
            chip.write_command(COMMAND_PLAY, 100);
            let mut phase = 0;
            for cycle in 101..200_000 {
                phase += PHASES / SELECTIONS[selection].2;
                if phase >= 2 * PHASES {
                    phase -= 2 * PHASES;
                    // A scaled rest is rounded up to the time grid of the stream.
                    let byte_cycle = chip.next_byte_cycle().unwrap();
                    assert!(
                        byte_cycle == cycle || byte_cycle == cycle + 1,
                        "{cycle} {byte_cycle}"
                    );
                    chip.consume_byte_tick();
                }
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                if random >> 52 == 0 {
                    let new_selection = (random >> 40) as usize % SELECTIONS.len();
                    let (clock_low, divider, _) = SELECTIONS[new_selection];
                    let (old_clock_low, _, _) = SELECTIONS[selection];
                    if clock_low != old_clock_low {
                        chip.set_clock_low(clock_low, cycle);
                    }
                    chip.set_divider(divider, cycle);
                    selection = new_selection;
                }
            }
        }
    }

    #[test]
    fn stop_decays_by_one_unit_per_period_until_silence() {
        const HELD: i32 = 300;
        const STOP: u64 = 5_000;
        for selection in SELECTIONS {
            let mut chip = open_chip(selection);
            chip.write_command(COMMAND_PLAY, 0);
            while chip.next_byte_cycle().is_some_and(|cycle| cycle <= STOP) {
                chip.consume_byte_tick();
            }
            chip.sync(STOP);
            chip.held_sample = HELD;
            chip.write_command(COMMAND_STOP, STOP);
            assert_eq!(chip.next_byte_cycle(), None);
            let period = selection.2;
            let first_sample = STOP / period + 1 + u64::from(chip.second_sample_waits);
            for sample in 0..10 {
                let cycle = (first_sample + sample) * period;
                chip.sync(cycle - 1);
                assert_eq!(chip.held_sample, HELD - sample as i32);
                chip.sync(cycle + 1);
                assert_eq!(chip.held_sample, HELD - sample as i32 - 1);
            }
            chip.sync(STOP + (HELD as u64 + 2) * period);
            assert_eq!(chip.held_sample, 0);
            let next_sample = chip.stream.next_sample_time().frame();
            chip.sync(1 << 40);
            assert_eq!(chip.stream.next_sample_time().frame(), next_sample);
        }
    }

    #[test]
    fn start_during_the_decay_holds_the_old_sound_until_the_first_byte() {
        const START: u64 = 51_100;
        const PERIOD: u64 = 512;
        let mut chip = open_chip(SELECTIONS[2]);
        chip.held_sample = 8_000;
        chip.write_command(COMMAND_STOP, 0);
        chip.stream.restart(chip.sample_rate(), CYCLE_CLOCK.time(0));
        chip.write_command(COMMAND_PLAY, START);
        assert_eq!(chip.next_byte_cycle(), Some(START + 2 * PERIOD));
        chip.write_data(0x08);
        chip.consume_byte_tick();
        let end = START + 4 * PERIOD;
        let output = left(&read_block(&mut chip, &mut new_mixer(), end + 10_000));
        let settled = &output[2 * DELAY..(end * 48_000 / 8_000_000) as usize];
        let level = 8_000.0 / 32_768.0;
        for sample in settled {
            assert!((sample - level).abs() < 0.01, "{sample}");
        }
    }

    #[test]
    fn inhibited_divider_is_silent_and_keeps_the_byte_and_the_held_sample() {
        let mut chip = open_chip(SELECTIONS[2]);
        chip.write_command(COMMAND_PLAY, 0);
        chip.held_sample = 8_000;
        chip.write_data(0x12);
        chip.set_divider(3, 600);
        assert_eq!(chip.next_byte_cycle(), None);
        assert!(!chip.consume_byte_tick());
        let output = read_block(&mut chip, &mut new_mixer(), 800_000);
        assert!(output[1_000..].iter().all(|sample| *sample == 0.0));
        assert_eq!((chip.held_sample, chip.pending_byte), (8_000, Some(0x12)));

        chip.set_divider(1, 900_000);
        assert_eq!(chip.next_byte_cycle(), Some(900_000 + 2 * 768));
        chip.set_divider(3, 900_100);
        chip.write_command(COMMAND_STOP, 1_000_000);
        chip.sync(1_000_000 + 9 * 768);
        assert_eq!(chip.held_sample, 8_000 - 10);
    }

    #[test]
    fn output_lines_fade_for_the_same_time_at_every_rate() {
        const FADE_CYCLES: u64 = 8_000_000 * 1024 / 62_500;
        for selection in SELECTIONS {
            let mut chip = open_chip(selection);
            let period = selection.2;
            chip.held_sample = SAMPLE_MAXIMUM;
            chip.write_command(COMMAND_PLAY, 0);
            let mut gains = Vec::new();
            for enabled in [false, true] {
                let start = CYCLE_CLOCK.ticks_before(chip.stream.next_sample_time());
                chip.set_output_enable(enabled, true, start - 1);
                let target = if enabled { PAN_FADE_STEPS } else { 0 };
                let mut samples = 0;
                while chip.left_pan.position != target {
                    let mut pan = chip.left_pan;
                    gains.push(pan.next_gain(chip.pan_fade_steps()));
                    chip.consume_byte_tick();
                    samples += 2;
                }
                let cycles = samples * period;
                assert!(cycles >= FADE_CYCLES && cycles < FADE_CYCLES + 2 * period);
                assert_eq!(chip.right_pan.position, PAN_FADE_STEPS);
            }
            let (falling, rising) = gains.split_at(gains.len() / 2);
            assert_eq!((falling[0], rising[0]), (1.0, 0.0));
            assert!(falling.is_sorted_by(|left, right| left > right));
            assert!(rising.is_sorted_by(|left, right| left < right));
        }
    }

    #[test]
    fn output_line_change_in_a_fade_reverses_it() {
        let mut chip = open_chip(SELECTIONS[2]);
        let [left, right] = RIGHT_OFF;
        chip.set_output_enable(left, right, 0);
        chip.write_command(COMMAND_PLAY, 0);
        for _ in 0..10 {
            chip.consume_byte_tick();
        }
        assert_eq!(chip.left_pan.position, PAN_FADE_STEPS);
        assert_eq!(chip.right_pan.position, PAN_FADE_STEPS - 21 * 4);
        let cycle = CYCLE_CLOCK.ticks_before(chip.stream.next_sample_time());
        chip.set_output_enable(true, true, cycle);
        assert_eq!(chip.right_pan.position, PAN_FADE_STEPS - 22 * 4);
        chip.consume_byte_tick();
        assert_eq!(chip.right_pan.position, PAN_FADE_STEPS - 21 * 4);
    }

    #[test]
    fn output_lines_gate_each_side() {
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        let [left, right] = RIGHT_OFF;
        chip.set_output_enable(left, right, 0);
        chip.write_command(COMMAND_PLAY, 0);
        serve_ticks(&mut chip, 800_000);
        let output = read_block(&mut chip, &mut new_mixer(), 800_000);
        assert!(output.iter().step_by(2).any(|sample| *sample != 0.0));
        assert!(
            output
                .iter()
                .skip(1)
                .step_by(2)
                .all(|sample| *sample == 0.0)
        );
    }

    #[test]
    fn tones_have_the_common_delay_full_level_and_no_images() {
        const AMPLITUDE: f64 = 2_000.0 / 2_048.0;
        for selection in SELECTIONS {
            let (_, _, period) = selection;
            let frequency = 48_000.0 / 16_384.0 * 256.0;
            let mut chip = open_chip(selection);
            let end = 8_000_000 / 2;
            for sample in 0..=end / period {
                let time = (sample * period) as f64 / 8_000_000.0;
                let level = AMPLITUDE * (std::f64::consts::TAU * frequency * time).sin();
                chip.held_sample = (level * 32_768.0).round() as i32;
                chip.push_held_sample();
            }
            chip.held_sample = 0;
            let output = left(&read_block(&mut chip, &mut new_mixer(), end));
            let tone = measure_tone(&output, frequency, AMPLITUDE, DELAY);
            assert!((tone.delay - DELAY as f64).abs() < 1e-3, "{tone:?}");
            assert!(tone.gain.abs() < 0.2, "{tone:?}");
            assert!(measure_aliasing(&output, &[frequency]) < -85.0);
        }
    }

    #[test]
    fn output_is_equal_for_every_block_split() {
        let expected = play_changes(1_600_000);
        assert!(expected.iter().any(|sample| sample.abs() > 0.1));
        for block_cycles in [40_000, 7_919, 166] {
            assert_close(&play_changes(block_cycles), &expected, 1e-6);
        }
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 80_000;
        let mut mixer = new_mixer();
        let mut chip = Msm6258::new(CYCLE_CLOCK);
        let mut output = vec![0.0; 4_096];
        let mut play = |chip: &mut Msm6258, blocks: std::ops::Range<u64>| {
            for block in blocks {
                for step in 0..16 {
                    let cycle = block * BLOCK_CYCLES + step * 5_000;
                    serve_ticks(chip, cycle);
                    change(chip, block * 16 + step, cycle);
                }
                mixer.open_block(CYCLE_CLOCK.time((block + 1) * BLOCK_CYCLES - 5_000));
                chip.write(&mut mixer, 1.0);
                mixer.read(1.0, &mut output);
            }
        };
        let (allocations, ()) = count_allocations(|| play(&mut chip, 0..20));
        assert_eq!(allocations, 0);
        let mut restored = Msm6258::new(CYCLE_CLOCK);
        restored.restore_state(chip.clone()).unwrap();
        let (allocations, ()) = count_allocations(|| play(&mut restored, 20..40));
        assert_eq!(allocations, 0);
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        for steps in [5, 8, 20] {
            let mut chip = Msm6258::new(CYCLE_CLOCK);
            for step in 0..steps {
                serve_ticks(&mut chip, step * 10_007);
                change(&mut chip, step, step * 10_007);
            }
            let encoded = save_state::encode_runtime_state(&chip);
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
            let mut restored = Msm6258::new(CYCLE_CLOCK);
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored, chip);
            let end = 1_000_000;
            for chip in [&mut chip, &mut restored] {
                serve_ticks(chip, end);
            }
            assert_eq!(
                read_block(&mut restored, &mut new_mixer(), end),
                read_block(&mut chip, &mut new_mixer(), end)
            );
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = Msm6258::new(CYCLE_CLOCK);
        let valid = target.clone();
        let invalid: [fn(&mut Msm6258); 9] = [
            |state| state.cycle_clock = Clock::new(Rate::from_hertz(1)),
            |state| state.predictor_index = 49,
            |state| state.held_sample = SAMPLE_MAXIMUM + 1,
            |state| state.held_sample = SAMPLE_MINIMUM - 1,
            |state| state.last_valid_divider = Msm6258Divider::Inhibited,
            |state| state.divider = Msm6258Divider::Divide768,
            |state| state.clock_low = true,
            |state| state.left_pan.position = PAN_FADE_STEPS + 1,
            |state| state.stream.extend([[f32::NAN; 2]]),
        ];
        for change in invalid {
            let mut state = valid.clone();
            change(&mut state);
            assert!(target.restore_state(state).is_err());
            assert_eq!(target, valid);
        }
    }

    #[test]
    fn states_with_broken_clocks_are_rejected() {
        let mut target = Msm6258::new(CYCLE_CLOCK);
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
