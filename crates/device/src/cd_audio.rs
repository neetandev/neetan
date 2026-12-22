//! CD-DA audio playback engine.
//!
//! Each CD audio sector is 2352 bytes containing 588 interleaved 16-bit signed
//! little-endian stereo samples at 44100 Hz.
//!
//! # Time of the samples
//!
//! The first sample of a playback sounds at the cycle of its start. The playback
//! ends one sample period after its last sample. State and position depend only
//! on the cycle of the question. A caller can collect the sound at any time.
//!
//! The player reads the sectors when it makes their samples. All calls that can
//! make samples take the disc image. Without an image the sectors are silent.
//!
//! # Data tracks
//!
//! The sectors of a data track and of its pregap are silent. The playback runs through them.

use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, OutputTime, Rate, SampleStream, StereoMixer};

use crate::cdrom::{CdImage, TrackType};

/// CD-DA sample rate.
const CD_SAMPLE_RATE: Rate = Rate::from_hertz(44_100);

/// Bytes per raw audio sector.
const SECTOR_BYTES: usize = 2352;

/// Bytes of a stereo sample.
const SAMPLE_BYTES: usize = 4;

/// Stereo samples per sector.
const SAMPLES_PER_SECTOR: u64 = (SECTOR_BYTES / SAMPLE_BYTES) as u64;

/// Samples that wait for the end of a block without an allocation.
const RESERVED_SAMPLES: usize = 4096;

save_state::runtime_state_enum! {
/// Playback state of the CD audio engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdAudioState {
    /// No audio is playing.
    Stopped = 0,
    /// Audio is actively being generated.
    Playing = 1,
    /// Audio was playing and has been paused.
    Paused = 2,
}}

save_state::runtime_state! {
/// Per-output-channel mapping and volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChannelControl {
    /// Which input channel (0 or 1) feeds each of the four output slots.
    pub input_channel: [u8; 4],
    /// Volume for each output slot (0-255).
    pub volume: [u8; 4],
}}

impl Default for AudioChannelControl {
    fn default() -> Self {
        Self {
            input_channel: [0, 1, 2, 3],
            volume: [255, 255, 255, 255],
        }
    }
}

/// Place of a playback after a number of samples.
struct PlaybackPlace {
    state: CdAudioState,
    /// Start of the present pass.
    start_lba: u32,
    /// Samples since the start of the present pass.
    position: u64,
}

save_state::runtime_state! {
/// CD-DA audio player.
///
/// Plays a range of sectors of a [`CdImage`] once or repeatedly.
#[derive(Debug, Clone, PartialEq)]
pub struct CdAudioPlayer {
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    stream: SampleStream<[f32; 2]>,
    state: CdAudioState,
    /// Start of the present pass.
    start_lba: u32,
    /// Requested end of the playback.
    end_lba: u32,
    /// Sector at which the playback ends.
    playback_end_lba: u32,
    /// First sector from the start on that the disc lacks. The rest of the playback is silent.
    readable_end_lba: u32,
    /// Start of the next pass.
    repeat_lba: Option<u32>,
    /// Samples since the start of the present pass.
    position: u64,
    channels: AudioChannelControl,
    /// Gain of the left and the right channel.
    gain: [f32; 2],
}}

impl CdAudioPlayer {
    /// Creates a stopped player. `cycle_clock` is the clock of all cycle parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            cycle_clock,
            stream: SampleStream::new(CD_SAMPLE_RATE, cycle_clock.time(0), RESERVED_SAMPLES),
            state: CdAudioState::Stopped,
            start_lba: 0,
            end_lba: 0,
            playback_end_lba: 0,
            readable_end_lba: 0,
            repeat_lba: None,
            position: 0,
            channels: AudioChannelControl::default(),
            gain: [1.0; 2],
        }
    }

    /// Validates a captured player against the clock of this player.
    pub fn validate_state(&self, state: &Self) -> Result<(), StateValidationError> {
        state.stream.validate_state(&())?;
        if state.cycle_clock != self.cycle_clock
            || state.stream.rate() != CD_SAMPLE_RATE
            || state.start_lba > state.playback_end_lba
            || state.playback_end_lba > state.end_lba
            || state.position > state.pass_samples(state.start_lba)
            || state
                .repeat_lba
                .is_some_and(|lba| lba >= state.playback_end_lba)
            || !state.gain.iter().all(|gain| gain.is_finite())
        {
            return Err(StateValidationError::new(
                "CD audio playback position is invalid",
            ));
        }
        Ok(())
    }

    /// Replaces the playback and its waiting samples after the validation of `state`.
    pub fn restore_state(&mut self, state: Self) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.stream.restore_state(state.stream)?;
        self.state = state.state;
        self.start_lba = state.start_lba;
        self.end_lba = state.end_lba;
        self.playback_end_lba = state.playback_end_lba;
        self.readable_end_lba = state.readable_end_lba;
        self.repeat_lba = state.repeat_lba;
        self.position = state.position;
        self.channels = state.channels;
        self.gain = state.gain;
        Ok(())
    }

    /// Plays `sector_count` sectors from `start_lba` on. The playback ends early at the first
    /// sector that the disc lacks.
    ///
    /// A `sector_count` of zero ends a running playback.
    pub fn play(
        &mut self,
        image: Option<&CdImage>,
        start_lba: u32,
        sector_count: u32,
        current_cycle: u64,
    ) {
        self.start(image, start_lba, sector_count, current_cycle);
        self.playback_end_lba = self.end_lba.min(self.readable_end_lba);
        if self.playback_end_lba == start_lba {
            self.state = CdAudioState::Stopped;
        }
    }

    /// Plays `sector_count` sectors from `start_lba` on. The playback is silent from the first
    /// sector that the disc lacks until its end.
    ///
    /// A `sector_count` of zero ends a running playback.
    pub fn play_with_silence(
        &mut self,
        image: Option<&CdImage>,
        start_lba: u32,
        sector_count: u32,
        current_cycle: u64,
    ) {
        self.start(image, start_lba, sector_count, current_cycle);
        if sector_count == 0 {
            self.state = CdAudioState::Stopped;
        }
    }

    /// Replaces the present playback.
    fn start(
        &mut self,
        image: Option<&CdImage>,
        start_lba: u32,
        sector_count: u32,
        current_cycle: u64,
    ) {
        self.sync(image, current_cycle);
        self.state = CdAudioState::Playing;
        self.start_lba = start_lba;
        self.end_lba = start_lba.saturating_add(sector_count);
        self.playback_end_lba = self.end_lba;
        self.readable_end_lba =
            image.map_or(start_lba, |image| image.first_unreadable_sector(start_lba));
        self.repeat_lba = None;
        self.position = 0;
        self.start_stream(current_cycle);
    }

    /// Plays from `start_lba` up to `end_lba` and continues at `repeat_lba` without a gap each time
    /// the playback reaches `end_lba`. Both start sectors lie before `end_lba`. Otherwise the call
    /// ends a running playback like a play of length zero.
    pub fn play_repeating(
        &mut self,
        image: Option<&CdImage>,
        start_lba: u32,
        end_lba: u32,
        repeat_lba: u32,
        current_cycle: u64,
    ) {
        if start_lba >= end_lba || repeat_lba >= end_lba {
            self.play(image, start_lba, 0, current_cycle);
            return;
        }
        self.play(image, start_lba, end_lba - start_lba, current_cycle);
        self.set_repeat(image, Some(repeat_lba), current_cycle);
    }

    /// Selects the sector that follows the end of the playback without a gap. `None` or a sector
    /// at or after the end lets the playback stop there. A playback that ends at a sector the disc
    /// lacks stops there, too.
    pub fn set_repeat(
        &mut self,
        image: Option<&CdImage>,
        repeat_lba: Option<u32>,
        current_cycle: u64,
    ) {
        self.sync(image, current_cycle);
        self.repeat_lba = repeat_lba
            .filter(|&lba| lba < self.playback_end_lba && self.playback_end_lba == self.end_lba);
    }

    /// Pauses a running playback.
    pub fn pause(&mut self, image: Option<&CdImage>, current_cycle: u64) {
        self.sync(image, current_cycle);
        match self.state {
            CdAudioState::Playing => self.state = CdAudioState::Paused,
            CdAudioState::Paused | CdAudioState::Stopped => {}
        }
    }

    /// Resumes a paused playback with the sample after the last one before the pause.
    pub fn resume(&mut self, current_cycle: u64) {
        match self.state {
            CdAudioState::Paused => {
                self.state = CdAudioState::Playing;
                self.start_stream(current_cycle);
            }
            CdAudioState::Playing | CdAudioState::Stopped => {}
        }
    }

    /// Stops the playback and clears all positions. Channel control and gain keep their values.
    pub fn reset(&mut self, image: Option<&CdImage>, current_cycle: u64) {
        self.sync(image, current_cycle);
        self.state = CdAudioState::Stopped;
        self.start_lba = 0;
        self.end_lba = 0;
        self.playback_end_lba = 0;
        self.readable_end_lba = 0;
        self.repeat_lba = None;
        self.position = 0;
    }

    /// Returns the playback state at `current_cycle`.
    pub fn state(&self, current_cycle: u64) -> CdAudioState {
        self.place(current_cycle).state
    }

    /// Returns `(current_lba, start_lba, end_lba)` at `current_cycle`.
    ///
    /// The current sector is the sector of the last sample. After the end it is the sector at which
    /// the playback ended.
    pub fn current_position(&self, current_cycle: u64) -> (u32, u32, u32) {
        let place = self.place(current_cycle);
        let samples = match place.state {
            CdAudioState::Playing | CdAudioState::Paused => place.position.saturating_sub(1),
            CdAudioState::Stopped => place.position,
        };
        let current_lba = place.start_lba + (samples / SAMPLES_PER_SECTOR) as u32;
        (current_lba, place.start_lba, self.end_lba)
    }

    /// Returns the sector of the next sample of the present pass at `current_cycle`. After the last
    /// sample of a pass it is the end of the pass.
    pub fn next_lba(&self, current_cycle: u64) -> u32 {
        let place = self.place(current_cycle);
        place.start_lba + (place.position / SAMPLES_PER_SECTOR) as u32
    }

    /// Returns a reference to the current channel control settings.
    pub fn channels(&self) -> &AudioChannelControl {
        &self.channels
    }

    /// Sets the channel control mapping and volume from the first sample after `current_cycle` on.
    pub fn set_channels(
        &mut self,
        image: Option<&CdImage>,
        control: AudioChannelControl,
        current_cycle: u64,
    ) {
        self.sync(image, current_cycle);
        self.channels = control;
    }

    /// Sets the gain of the left and the right channel from the first sample after `current_cycle`
    /// on.
    pub fn set_gain(&mut self, image: Option<&CdImage>, gain: [f32; 2], current_cycle: u64) {
        self.sync(image, current_cycle);
        self.gain = gain;
    }

    /// Writes the sound before the end of the open block of `mixer`.
    pub fn write(&mut self, image: Option<&CdImage>, mixer: &mut StereoMixer, gain: f32) {
        self.run_until(image, mixer.block_end());
        self.stream.write(mixer, [gain; 2]);
    }

    /// Sets the time of the next sample to `current_cycle`.
    fn start_stream(&mut self, current_cycle: u64) {
        self.stream
            .restart(CD_SAMPLE_RATE, self.cycle_clock.time(current_cycle));
    }

    /// Number of samples of a pass from `start_lba` to the end of the playback.
    fn pass_samples(&self, start_lba: u32) -> u64 {
        u64::from(self.playback_end_lba - start_lba) * SAMPLES_PER_SECTOR
    }

    /// Returns the place at `current_cycle`.
    fn place(&self, current_cycle: u64) -> PlaybackPlace {
        let place = |state, start_lba, position| PlaybackPlace {
            state,
            start_lba,
            position,
        };
        if self.state != CdAudioState::Playing {
            return place(self.state, self.start_lba, self.position);
        }
        let due_samples = self
            .stream
            .due_samples(self.cycle_clock.time(current_cycle)) as u64;
        let position = self.position + due_samples;
        let pass_samples = self.pass_samples(self.start_lba);
        if position <= pass_samples {
            return place(CdAudioState::Playing, self.start_lba, position);
        }
        match self.repeat_lba {
            Some(repeat_lba) => {
                let samples = position - pass_samples - 1;
                let position = samples % self.pass_samples(repeat_lba) + 1;
                place(CdAudioState::Playing, repeat_lba, position)
            }
            None => place(CdAudioState::Stopped, self.start_lba, pass_samples),
        }
    }

    /// Makes all samples up to `current_cycle`.
    fn sync(&mut self, image: Option<&CdImage>, current_cycle: u64) {
        self.run_until(image, self.cycle_clock.time(current_cycle));
    }

    /// Makes all samples up to `time`, with the sample at this instant included.
    fn run_until(&mut self, image: Option<&CdImage>, time: OutputTime) {
        if self.state != CdAudioState::Playing {
            return;
        }
        let mut due_samples = self.stream.due_samples(time) as u64;
        while due_samples > 0 {
            if self.position == self.pass_samples(self.start_lba) {
                let Some(repeat_lba) = self.repeat_lba else {
                    self.state = CdAudioState::Stopped;
                    return;
                };
                self.start_lba = repeat_lba;
                self.position = 0;
            }
            let first_sample = self.position % SAMPLES_PER_SECTOR;
            let count = (SAMPLES_PER_SECTOR - first_sample).min(due_samples);
            self.make_samples(image, first_sample as usize, count as usize);
            self.position += count;
            due_samples -= count;
        }
    }

    /// Makes `count` samples of the present sector from its sample `first_sample` on.
    fn make_samples(&mut self, image: Option<&CdImage>, first_sample: usize, count: usize) {
        let lba = self.start_lba + (self.position / SAMPLES_PER_SECTOR) as u32;
        let mut sector = [0; SECTOR_BYTES];
        let is_audible = lba < self.readable_end_lba
            && image.is_some_and(|image| {
                image
                    .track_with_pregap_for_lba(lba)
                    .is_some_and(|track| track.track_type == TrackType::Audio)
                    && image.read_sector_raw(lba, &mut sector).is_some()
            });
        if !is_audible {
            self.stream.extend(std::iter::repeat_n([0.0; 2], count));
            return;
        }
        let inputs = [0, 1].map(|slot| usize::from(self.channels.input_channel[slot].min(1)));
        let gain = [0, 1].map(|slot| {
            self.gain[slot] * (f32::from(self.channels.volume[slot]) / 255.0) / 32_768.0
        });
        let samples = &sector.as_chunks::<SAMPLE_BYTES>().0[first_sample..first_sample + count];
        self.stream.extend(
            samples
                .iter()
                .map(|&[left_low, left_high, right_low, right_high]| {
                    let sample = [
                        i16::from_le_bytes([left_low, left_high]),
                        i16::from_le_bytes([right_low, right_high]),
                    ];
                    [0, 1].map(|slot| f32::from(sample[inputs[slot]]) * gain[slot])
                }),
        );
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

    const CYCLE_HERTZ: u64 = 8_000_000;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ as u32));
    const DELAY: usize = 47;
    /// Sectors of the test disc.
    const DISC_SECTORS: u32 = 300;
    /// Start of a playback in the middle of a sector and of an output frame.
    const START: u64 = 1_234_567;

    /// First cycle at or after `samples` sample periods after `start`.
    fn cycle_after(start: u64, samples: u64) -> u64 {
        start + (samples * CYCLE_HERTZ).div_ceil(44_100)
    }

    /// Returns whether `cycle` is at a sample. The time grid of the stream can round such a sample
    /// to the next cycle.
    fn first_cycle_in(player: &CdAudioPlayer, cycle: u64, state: CdAudioState) -> bool {
        player.state(cycle - 1) != state && player.state(cycle + 1) == state
    }

    /// A disc with one audio track. `sample` returns the levels of a sample.
    fn disc(sample: impl Fn(u64) -> [i16; 2]) -> CdImage {
        let samples = u64::from(DISC_SECTORS) * SAMPLES_PER_SECTOR;
        let data = (0..samples)
            .flat_map(|index| sample(index).into_iter().flat_map(i16::to_le_bytes))
            .collect();
        let sheet = "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        CdImage::from_cue(sheet, data).unwrap()
    }

    /// A disc with a different level in each sector.
    fn numbered_disc() -> CdImage {
        disc(|index| {
            let sector = (index / SAMPLES_PER_SECTOR) as i16;
            [1_000 + sector, -1_000 - sector]
        })
    }

    fn read_block(
        player: &mut CdAudioPlayer,
        image: &CdImage,
        mixer: &mut StereoMixer,
        end: u64,
    ) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end));
        player.write(Some(image), mixer, 1.0);
        let mut output = vec![0.0; 1 << 19];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Command for the tests with random commands.
    #[derive(Clone, Debug)]
    enum Command {
        Play(u32, u32),
        PlayRepeated(u32, u32),
        Pause,
        Resume,
        Gain([f32; 2]),
        Channels(AudioChannelControl),
        Reset,
    }

    impl Command {
        fn apply(self, player: &mut CdAudioPlayer, image: &CdImage, cycle: u64) {
            let image = Some(image);
            match self {
                Self::Play(start, count) => player.play(image, start, count, cycle),
                Self::PlayRepeated(start, count) => {
                    player.play_with_silence(image, start, count, cycle);
                    player.set_repeat(image, Some(start), cycle);
                }
                Self::Pause => player.pause(image, cycle),
                Self::Resume => player.resume(cycle),
                Self::Gain(gain) => player.set_gain(image, gain, cycle),
                Self::Channels(control) => player.set_channels(image, control, cycle),
                Self::Reset => player.reset(image, cycle),
            }
        }
    }

    struct Random(u64);

    impl Random {
        /// Returns a number below `limit`.
        fn below(&mut self, limit: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            ((self.0 >> 33) % u64::from(limit)) as u32
        }

        fn command(&mut self) -> Command {
            let start = self.below(DISC_SECTORS + 5);
            match self.below(12) {
                0..=2 => Command::Play(start, self.below(4)),
                3..=4 => Command::PlayRepeated(start, self.below(3)),
                5..=6 => Command::Pause,
                7..=8 => Command::Resume,
                9 => Command::Gain([self.below(3) as f32 / 2.0, 1.0]),
                10 => Command::Channels(AudioChannelControl {
                    input_channel: [self.below(2) as u8, self.below(2) as u8, 0, 0],
                    volume: [self.below(256) as u8; 4],
                }),
                _ => Command::Reset,
            }
        }
    }

    #[test]
    fn tones_have_the_common_delay_and_full_level() {
        // A whole number of periods in the measured part of the output.
        const FREQUENCY: f64 = 48_000.0 / 16_384.0 * 341.0;
        let image = disc(|index| {
            let phase = std::f64::consts::TAU * FREQUENCY * index as f64 / 44_100.0;
            let level = (phase.sin() * 16_384.0).round() as i16;
            [level, 0]
        });
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play(Some(&image), 0, 100, 0);
        let output = read_block(&mut player, &image, &mut StereoMixer::default(), 8_000_000);
        let left: Vec<f32> = output.iter().step_by(2).copied().collect();
        let tone = measure_tone(&left, FREQUENCY, 0.5, DELAY);
        assert!(tone.gain.abs() < 0.01, "{tone:?}");
        assert!((tone.delay - DELAY as f64).abs() < 1e-3, "{tone:?}");
        assert!(measure_aliasing(&left, &[FREQUENCY]) < -85.0);
        assert!(output.iter().skip(1).step_by(2).all(|&level| level == 0.0));
    }

    #[test]
    fn position_is_the_sector_that_sounds() {
        let image = numbered_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play(Some(&image), 10, 20, START);
        assert_eq!(player.current_position(START), (10, 10, 30));
        for sector in 1..20 {
            let change = cycle_after(START, u64::from(sector) * SAMPLES_PER_SECTOR);
            assert_eq!(player.current_position(change - 1).0, 9 + sector);
            assert_eq!(player.current_position(change + 1).0, 10 + sector);
            assert_eq!(player.state(change), CdAudioState::Playing);
        }
    }

    #[test]
    fn playback_ends_exactly_without_a_collection_of_the_sound() {
        let image = numbered_disc();
        for count in [1, 7, 75, 299] {
            let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
            player.play(Some(&image), 0, count, START);
            let end = cycle_after(START, u64::from(count) * SAMPLES_PER_SECTOR);
            assert!(first_cycle_in(&player, end, CdAudioState::Stopped));
            assert_eq!(player.current_position(end - 1), (count - 1, 0, count));
            assert_eq!(player.current_position(end + 1), (count, 0, count));
            player.sync(Some(&image), end + 1);
            assert_eq!(player.state, CdAudioState::Stopped);
            assert_eq!(player.current_position(end + 1), (count, 0, count));
        }
    }

    #[test]
    fn repeated_pauses_lose_no_sample() {
        let image = numbered_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        let mut random = Random(11);
        player.play(Some(&image), 0, DISC_SECTORS, START);
        let (mut cycle, mut samples) = (START, 0);
        for _ in 0..500 {
            let played = u64::from(random.below(40_000));
            let due = player.stream.due_samples(CYCLE_CLOCK.time(cycle + played)) as u64;
            assert!(due.abs_diff(played * 44_100 / CYCLE_HERTZ + 1) <= 1);
            cycle += played;
            samples += due;
            player.pause(Some(&image), cycle);
            let position = player.current_position(cycle);
            assert_eq!(position.0 as u64, (samples - 1) / SAMPLES_PER_SECTOR);
            cycle += u64::from(random.below(1_000_000));
            assert_eq!(player.state(cycle), CdAudioState::Paused);
            assert_eq!(player.current_position(cycle), position);
            player.resume(cycle);
        }
        let rest = u64::from(DISC_SECTORS) * SAMPLES_PER_SECTOR - samples;
        let end = cycle_after(cycle, rest);
        assert!(first_cycle_in(&player, end, CdAudioState::Stopped));
    }

    #[test]
    fn long_playback_has_no_time_error() {
        let image = numbered_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play_with_silence(Some(&image), 0, 3, START);
        player.set_repeat(Some(&image), Some(0), START);
        // 24 hours have 2,160,000 passes of three sectors.
        let day = START + 24 * 3_600 * CYCLE_HERTZ;
        assert_eq!(player.current_position(day - 1).0, 2);
        assert_eq!(player.current_position(day + 1).0, 0);
        assert_eq!(player.state(day), CdAudioState::Playing);
    }

    #[test]
    fn repeat_has_an_exact_seam() {
        let image = numbered_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play_with_silence(Some(&image), 5, 3, START);
        player.set_repeat(Some(&image), Some(5), START);
        let mut position = START;
        for step in 0..60 {
            // The step has no common divisor with the length of a pass.
            position = cycle_after(START, step * 251) + 1;
            let sample = step * 251 % (3 * SAMPLES_PER_SECTOR);
            assert_eq!(
                u64::from(player.current_position(position).0),
                5 + sample / SAMPLES_PER_SECTOR
            );
            if step % 7 == 0 {
                player.sync(Some(&image), position);
            }
        }
        player.set_repeat(Some(&image), None, position);
        let passes = (59 * 251 / (3 * SAMPLES_PER_SECTOR)) + 1;
        let end = cycle_after(START, passes * 3 * SAMPLES_PER_SECTOR);
        assert!(first_cycle_in(&player, end, CdAudioState::Stopped));

        // The samples around the seam follow each other without a gap.
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        let ramp = disc(|index| [index as i16; 2]);
        player.play_with_silence(Some(&ramp), 0, 2, 0);
        player.set_repeat(Some(&ramp), Some(0), 0);
        let mut single = CdAudioPlayer::new(CYCLE_CLOCK);
        let double = disc(|index| [(index % (2 * SAMPLES_PER_SECTOR)) as i16; 2]);
        single.play(Some(&double), 0, 200, 0);
        assert_eq!(
            read_block(&mut player, &ramp, &mut StereoMixer::default(), 8_000_000),
            read_block(&mut single, &double, &mut StereoMixer::default(), 8_000_000)
        );
    }

    #[test]
    fn play_of_length_zero_ends_a_playback() {
        let image = numbered_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play(Some(&image), 0, 50, START);
        player.play(Some(&image), 20, 0, START + 100_000);
        assert_eq!(player.state(START + 100_000), CdAudioState::Stopped);
        assert_eq!(player.current_position(START + 100_000), (20, 20, 20));
        player.resume(START + 200_000);
        assert_eq!(player.state(START + 200_000), CdAudioState::Stopped);
        player.play_with_silence(Some(&image), 7, 0, START);
        player.set_repeat(Some(&image), Some(7), START);
        assert_eq!(player.state(START), CdAudioState::Stopped);
        // The highest start has no sector after it.
        player.play(Some(&image), u32::MAX, u32::MAX, START);
        assert_eq!(player.state(START), CdAudioState::Stopped);
        player.play_with_silence(Some(&image), u32::MAX - 1, u32::MAX, START);
        assert_eq!(player.current_position(START).2, u32::MAX);
        assert_eq!(player.state(START), CdAudioState::Playing);
    }

    #[test]
    fn missing_sectors_end_the_playback_or_are_silent() {
        let image = numbered_disc();
        let start = DISC_SECTORS - 2;
        let end = cycle_after(START, 2 * SAMPLES_PER_SECTOR);
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play(Some(&image), start, 10, START);
        assert!(first_cycle_in(&player, end, CdAudioState::Stopped));
        assert_eq!(
            player.current_position(end + 1),
            (DISC_SECTORS, start, start + 10)
        );

        let mut silent = CdAudioPlayer::new(CYCLE_CLOCK);
        silent.play_with_silence(Some(&image), start, 10, START);
        let silent_end = cycle_after(START, 10 * SAMPLES_PER_SECTOR);
        assert!(first_cycle_in(&silent, silent_end, CdAudioState::Stopped));
        assert_eq!(silent.current_position(silent_end - 1).0, start + 9);
        assert_eq!(
            read_block(&mut player, &image, &mut StereoMixer::default(), 4_000_000),
            read_block(&mut silent, &image, &mut StereoMixer::default(), 4_000_000)
        );
        player.play(None, 0, 10, START);
        assert_eq!(player.state(START), CdAudioState::Stopped);
    }

    #[test]
    fn output_and_state_are_equal_for_every_block_split() {
        const END: u64 = 40_000_000;
        let image = numbered_disc();
        let play = |block_cycles: u64| {
            let mut random = Random(7);
            let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
            let mut mixer = StereoMixer::default();
            let (mut output, mut positions) = (Vec::new(), Vec::new());
            let (mut cycle, mut block_end) = (0, block_cycles);
            while cycle < END {
                while block_end < cycle {
                    output.extend(read_block(&mut player, &image, &mut mixer, block_end));
                    block_end += block_cycles;
                }
                positions.push((player.state(cycle), player.current_position(cycle)));
                random.command().apply(&mut player, &image, cycle);
                cycle += u64::from(random.below(400_000));
            }
            output.extend(read_block(&mut player, &image, &mut mixer, END));
            (output, positions)
        };
        let (expected, expected_positions) = play(END);
        assert!(expected.iter().any(|level| level.abs() > 0.03));
        for block_cycles in [40_000, 7_919, 333] {
            let (output, positions) = play(block_cycles);
            assert_eq!(positions, expected_positions);
            assert_close(&output, &expected, 1e-6);
        }
    }

    #[test]
    fn channels_and_gain_change_at_their_cycle() {
        let image = numbered_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play(Some(&image), 0, 100, 0);
        player.set_channels(
            Some(&image),
            AudioChannelControl {
                input_channel: [1, 0, 0, 0],
                volume: [255, 51, 0, 0],
            },
            80_000,
        );
        player.set_gain(Some(&image), [0.5, 0.0], 160_000);
        let output = read_block(&mut player, &image, &mut StereoMixer::default(), 400_000);
        let level = |frame: usize| [output[2 * (frame + DELAY)], output[2 * (frame + DELAY) + 1]];
        let expect = |frame: usize, expected: [f32; 2]| {
            for (level, expected) in level(frame).into_iter().zip(expected) {
                assert!((level * 32_768.0 - expected).abs() < 0.2, "frame {frame}");
            }
        };
        expect(400, [1_000.0, -1_000.0]);
        expect(560, [-1_000.0, 200.0]);
        expect(1_100, [-500.5, 0.0]);
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 80_000;
        let image = numbered_disc();
        let mut random = Random(5);
        let mut mixer = StereoMixer::default();
        let mut output = vec![0.0; 4_096];
        let mut play = |player: &mut CdAudioPlayer, blocks: std::ops::Range<u64>| {
            for block in blocks {
                for step in 0..4 {
                    let cycle = block * BLOCK_CYCLES + step * 20_000;
                    random.command().apply(player, &image, cycle);
                }
                mixer.open_block(CYCLE_CLOCK.time((block + 1) * BLOCK_CYCLES));
                player.write(Some(&image), &mut mixer, 1.0);
                mixer.read(1.0, &mut output);
            }
        };
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        let (allocations, ()) = count_allocations(|| play(&mut player, 0..50));
        assert_eq!(allocations, 0);
        let mut restored = CdAudioPlayer::new(CYCLE_CLOCK);
        restored.restore_state(player.clone()).unwrap();
        let (allocations, ()) = count_allocations(|| play(&mut restored, 50..100));
        assert_eq!(allocations, 0);
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        let image = numbered_disc();
        let mut random = Random(23);
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        for step in 0..200 {
            let cycle = step * 100_000;
            let encoded = save_state::encode_runtime_state(&player);
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
            let mut restored = CdAudioPlayer::new(CYCLE_CLOCK);
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored, player);
            assert_eq!(restored.state(cycle), player.state(cycle));
            assert_eq!(
                restored.current_position(cycle),
                player.current_position(cycle)
            );
            player = restored;
            random.command().apply(&mut player, &image, cycle);
            read_block(
                &mut player,
                &image,
                &mut StereoMixer::default(),
                cycle + 50_000,
            );
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let image = numbered_disc();
        let mut target = CdAudioPlayer::new(CYCLE_CLOCK);
        let mut valid = target.clone();
        valid.play(Some(&image), 10, 5, 0);
        assert!(target.validate_state(&valid).is_ok());
        let invalid: [fn(&mut CdAudioPlayer); 9] = [
            |state| state.cycle_clock = Clock::new(Rate::from_hertz(1)),
            |state| state.start_lba = 16,
            |state| state.playback_end_lba = 16,
            |state| state.end_lba = 14,
            |state| state.position = 5 * SAMPLES_PER_SECTOR + 1,
            |state| state.repeat_lba = Some(15),
            |state| state.gain[1] = f32::NAN,
            |state| state.stream.set_rate(Rate::from_hertz(48_000)),
            |state| state.stream.extend([[f32::INFINITY; 2]]),
        ];
        for change in invalid {
            let mut state = valid.clone();
            change(&mut state);
            assert!(target.restore_state(state).is_err());
            assert_eq!(target, CdAudioPlayer::new(CYCLE_CLOCK));
        }
    }

    #[test]
    fn states_with_broken_clocks_are_rejected() {
        let mut target = CdAudioPlayer::new(CYCLE_CLOCK);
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

    /// A disc with one audio track of 8 sectors.
    fn short_disc() -> CdImage {
        let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        let bin = (0..8 * SECTOR_BYTES)
            .map(|index| (index % 251) as u8)
            .collect();
        CdImage::from_cue_files(cue, vec![bin]).unwrap()
    }

    #[test]
    fn playback_runs_through_both_kinds_of_pregaps() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:03
  TRACK 03 AUDIO
    INDEX 00 00:00:05
    INDEX 01 00:00:07
";
        let bin: Vec<u8> = (0..9 * SECTOR_BYTES)
            .map(|index| (index % 251) as u8)
            .collect();
        let image = CdImage::from_cue(sheet, bin.clone()).unwrap();
        // The same sound as a single track without a pregap.
        let mut sequence = bin;
        sequence.splice(3 * SECTOR_BYTES..3 * SECTOR_BYTES, [0; 2 * SECTOR_BYTES]);
        let sequence = CdImage::from_cue(
            "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
            sequence,
        )
        .unwrap();

        let outputs = [&image, &sequence].map(|image| {
            let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
            player.play(Some(image), 1, 10, 0);
            assert_eq!(player.playback_end_lba, 11);
            let mut mixer = StereoMixer::default();
            mixer.open_block(CYCLE_CLOCK.time(cycle_after_sectors(0, 11)));
            player.write(Some(image), &mut mixer, 1.0);
            assert_eq!(
                player.state(cycle_after_sectors(0, 11)),
                CdAudioState::Stopped
            );
            let mut output = vec![0.0f32; 16_384];
            let count = mixer.read(1.0, &mut output);
            output.truncate(count);
            output
        });
        assert!(outputs[0].iter().any(|&sample| sample != 0.0));
        assert!(outputs[0] == outputs[1]);
    }

    #[test]
    fn playback_runs_through_postgaps() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
    POSTGAP 00:00:02
  TRACK 02 AUDIO
    INDEX 01 00:00:03
    POSTGAP 00:00:02
";
        let bin: Vec<u8> = (0..5 * SECTOR_BYTES)
            .map(|index| (index % 251) as u8)
            .collect();
        let image = CdImage::from_cue(sheet, bin.clone()).unwrap();
        // The same sound as a single track with zero sectors.
        let mut sequence = bin;
        sequence.splice(3 * SECTOR_BYTES..3 * SECTOR_BYTES, [0; 2 * SECTOR_BYTES]);
        sequence.extend([0; 2 * SECTOR_BYTES]);
        let sequence = CdImage::from_cue(
            "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
            sequence,
        )
        .unwrap();
        assert_eq!(image.total_sectors(), 9);
        for start_lba in [0, 2] {
            let output = seven_sectors(&image, CdAudioPlayer::play, start_lba);
            assert!(output.iter().any(|&sample| sample != 0.0));
            assert!(output == seven_sectors(&sequence, CdAudioPlayer::play, start_lba));
        }
    }

    /// Plays 7 sectors from `start_lba` of `image` with `play` and returns the output. Checks that
    /// the player plays until the end of the range.
    fn seven_sectors(
        image: &CdImage,
        play: impl Fn(&mut CdAudioPlayer, Option<&CdImage>, u32, u32, u64),
        start_lba: u32,
    ) -> Vec<f32> {
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        play(&mut player, Some(image), start_lba, 7, 0);
        let end = cycle_after_sectors(0, 7);
        assert_eq!(player.state(end - 200), CdAudioState::Playing);
        assert_eq!(player.current_position(end - 200).0, start_lba + 6);
        assert_eq!(player.state(end + 200), CdAudioState::Stopped);

        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(end));
        player.write(Some(image), &mut mixer, 1.0);
        let mut output = vec![0.0f32; 16_384];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    #[test]
    fn playback_runs_silently_through_a_data_track() {
        let bin: Vec<u8> = (0..12 * SECTOR_BYTES)
            .map(|index| (index % 251) as u8)
            .collect();
        // Track 1 holds the file sectors 0 to 2, the data track 3 to 7 and track 3 the rest.
        for (indices, silent_sectors) in [
            ("INDEX 00 00:00:03\n    INDEX 01 00:00:05", 5),
            ("PREGAP 00:00:02\n    INDEX 01 00:00:03", 7),
            ("INDEX 01 00:00:03", 5),
        ] {
            let sheet = format!(
                "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 MODE1/2352
    {indices}
  TRACK 03 AUDIO
    INDEX 01 00:00:08
"
            );
            let image = CdImage::from_cue(&sheet, bin.clone()).unwrap();
            // The same sound as a single audio track with zero sectors.
            let mut sequence = bin.clone();
            sequence.splice(
                3 * SECTOR_BYTES..8 * SECTOR_BYTES,
                vec![0; silent_sectors * SECTOR_BYTES],
            );
            let sequence = CdImage::from_cue(
                "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
                sequence,
            )
            .unwrap();
            assert_eq!(image.total_sectors(), sequence.total_sectors());

            // Starts in track 1, in the pregap or data and shortly before track 3.
            let music_lba = image.track(3).unwrap().start_lba;
            for start_lba in [2, 3, music_lba - 4] {
                for play in [CdAudioPlayer::play, CdAudioPlayer::play_with_silence] {
                    let output = seven_sectors(&image, play, start_lba);
                    let expected = seven_sectors(&sequence, play, start_lba);
                    assert!(output == expected, "{indices} {start_lba}");
                }
            }
            let output = seven_sectors(&image, CdAudioPlayer::play, music_lba - 4);
            let is_sound = |samples: &[f32]| samples.iter().any(|&sample| sample != 0.0);
            // A CD sector lasts 640 output frames.
            assert!(!is_sound(&output[..4 * 640 * 2]));
            assert!(is_sound(&output[4 * 640 * 2..]));
        }
    }

    /// First cycle after `sectors` sectors from `start` on.
    fn cycle_after_sectors(start: u64, sectors: u64) -> u64 {
        cycle_after(start, sectors * SAMPLES_PER_SECTOR) + 1
    }

    #[test]
    fn repeating_an_empty_range_stops_the_player() {
        let image = short_disc();
        for (start_lba, end_lba, repeat_lba) in [(4, 4, 0), (5, 4, 0), (2, 4, 4), (2, 4, 5)] {
            let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
            player.play(Some(&image), 0, 8, 0);
            player.play_repeating(Some(&image), start_lba, end_lba, repeat_lba, 100);
            assert_eq!(player.state(100), CdAudioState::Stopped);
        }
    }

    #[test]
    fn repeating_an_unreadable_range_stops_the_player() {
        let image = short_disc();
        for (start_lba, repeat_lba) in [(6, 2), (20, 20)] {
            let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
            player.play_repeating(Some(&image), start_lba, 24, repeat_lba, 0);
            assert_eq!(
                player.state(cycle_after_sectors(0, 5)),
                CdAudioState::Stopped
            );
        }
    }

    #[test]
    fn play_after_a_repeat_stops_at_the_end() {
        let image = short_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play_repeating(Some(&image), 2, 4, 2, 0);
        let cycle = cycle_after_sectors(0, 5);
        assert_eq!(player.state(cycle), CdAudioState::Playing);
        player.play(Some(&image), 2, 2, cycle);
        assert_eq!(
            player.state(cycle_after_sectors(cycle, 5)),
            CdAudioState::Stopped
        );
    }

    #[test]
    fn restore_rejects_a_repeat_outside_the_range() {
        let image = short_disc();
        let mut player = CdAudioPlayer::new(CYCLE_CLOCK);
        player.play_repeating(Some(&image), 2, 4, 2, 0);
        let mut state = player.clone();
        player.restore_state(state.clone()).unwrap();
        state.repeat_lba = Some(4);
        assert!(player.restore_state(state).is_err());
    }
}
