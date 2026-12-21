//! uPD7752 LSI voice synthesizer.
//!
//! Fitted from the PC-6001mkII onward and mapped at four consecutive I/O ports.
//! The chip is driven in external-message mode: the host uploads seven-byte
//! parameter frames that describe a fifth-order lattice IIR vocal-tract filter
//! excited by a pitched impulse train and noise. The chip synthesizes 10000
//! samples in a second.
//!
//! # Time
//!
//! The first sample of an utterance lies at the CPU cycle of the write that
//! completes its first frame. The later frames start at the next sample after their
//! last write. The host needs some time between the data request at the end of a
//! frame and this write. The sound continues with the last parameters until then,
//! at most for the length of one more frame.
//!
//! A stop command, an end marker or a write of the mode ends the utterance. The
//! present frame plays to its end and silence follows.
//!
//! Based on the work of cisc's "PD7752 flavour voice engine" (2004) which is
//! licensed under the zlib license.

mod synthesizer;

use std::mem;

use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, OutputTime, Rate, SampleSource, StereoMixer};
use synthesizer::{FRAME_PARAM_COUNT, LONGEST_FRAME, STAGE_CLAMP, Synthesizer};

/// Status bit 7: BSY - the chip is synthesizing.
const STATUS_BUSY: u8 = 0x80;
/// Status bit 6: REQ - the chip wants the next parameter byte.
const STATUS_REQUEST: u8 = 0x40;
/// Status bit 5: INT/EXT - parameters are uploaded from the host (external).
const STATUS_EXTERNAL: u8 = 0x20;
/// Status bit 4: ERR - an invalid command was issued.
const STATUS_ERROR: u8 = 0x10;

/// Command selecting external-message (host upload) mode.
const COMMAND_EXTERNAL_MESSAGE: u8 = 0xFE;
/// Command stopping synthesis.
const COMMAND_STOP: u8 = 0xFF;

/// Synthesis rate of the chip in Hz.
pub const SYNTHESIS_RATE_HZ: u32 = 10_000;
/// Rate of the samples.
pub const SYNTHESIS_RATE: Rate = Rate::from_hertz(SYNTHESIS_RATE_HZ);

/// Sample count per synthesized frame, indexed by the mode register (frame
/// period bit and the two synthesis-speed bits).
const FRAME_SIZE: [u32; 8] = [100, 120, 80, 100, 200, LONGEST_FRAME, 160, 200];

/// Changes that fit into the log without an allocation.
///
/// Every write of the mode register is a change. The fastest store instruction of the Z80 is
/// `OUT (n),A` with 11 cycles. At 3.9936 MHz a block of 5 ms has 19968 cycles and at most 1816 writes.
const RESERVED_EVENTS: usize = 2_048;

/// Samples that are synthesized at once.
const SAMPLE_BUFFER_SIZE: usize = 64;

save_state::runtime_state_enum! {
/// Kind of a [`VoiceEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceEventKind {
    /// Start of a frame.
    Frame = 0,
    /// End of the utterance.
    Stop = 1,
    /// End of the utterance and reset of the filter.
    Reset = 2,
}}

save_state::runtime_state! {
/// Change of the speech at a CPU cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VoiceEvent {
    cycle: u64,
    kind: VoiceEventKind,
    /// Parameters of a started frame.
    parameters: [u8; FRAME_PARAM_COUNT],
    /// Number of samples in a started frame.
    sample_count: u32,
}}

save_state::runtime_state! {
/// Complete uPD7752 state.
#[derive(Debug, Clone, PartialEq)]
pub struct Upd7752State {
    status: u8,
    /// Last byte written to the mode port (read back on the mode port).
    mode_register: u8,
    /// Last byte written to the command port (read back on the command port).
    command_register: u8,
    /// Frame length in 10 kHz samples selected by the mode register.
    frame_size: u32,

    /// Current parameter frame being assembled.
    param_buf: [u8; FRAME_PARAM_COUNT],
    /// Number of parameter bytes received for the current frame.
    param_index: usize,
    /// Remaining repeat count for the active frame.
    repeat_count: u32,
    /// The chip plays a frame and will request the parameters of the next one
    /// at its end. The host paces the request via [`Upd7752::arm_request`].
    awaiting_request: bool,

    /// Changes after the last written block in time order.
    events: Vec<VoiceEvent>,
    synthesizer: Synthesizer,
    source: SampleSource,
}}

/// uPD7752 voice synthesizer.
#[derive(Debug, Clone)]
pub struct Upd7752 {
    state: Upd7752State,
    cycle_clock: Clock,
}

impl Upd7752 {
    /// Creates an idle synthesizer. `cycle_clock` is the clock of all cycle
    /// parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            state: Upd7752State {
                status: 0,
                mode_register: 0,
                command_register: 0,
                frame_size: FRAME_SIZE[0],
                param_buf: [0; FRAME_PARAM_COUNT],
                param_index: 0,
                repeat_count: 0,
                awaiting_request: false,
                events: Vec::with_capacity(RESERVED_EVENTS),
                synthesizer: Synthesizer::new(),
                source: SampleSource::new(SYNTHESIS_RATE, cycle_clock.time(0)),
            },
            cycle_clock,
        }
    }

    /// Captures parser, synthesis and waiting changes.
    pub fn capture_state(&self) -> Upd7752State {
        self.state.clone()
    }

    /// Checks if the chip can reach `state`.
    pub fn validate_state(&self, state: &Upd7752State) -> Result<(), StateValidationError> {
        state.source.validate_state(&())?;
        if state.source.rate() != SYNTHESIS_RATE {
            return Err(StateValidationError::new("uPD7752 synthesis rate differs"));
        }
        state.synthesizer.validate_state()?;
        let is_frame_size = |size: &u32| FRAME_SIZE.contains(size);
        if state.param_index >= FRAME_PARAM_COUNT
            || !is_frame_size(&state.frame_size)
            || !state.events.is_sorted_by_key(|event| event.cycle)
            || !state
                .events
                .iter()
                .all(|event| is_frame_size(&event.sample_count))
        {
            return Err(StateValidationError::new("uPD7752 state is invalid"));
        }
        Ok(())
    }

    /// Restores a complete state. The chip keeps its own state on an error.
    pub fn restore_state(&mut self, state: Upd7752State) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.state = state;
        let waiting = self.state.events.len();
        self.state
            .events
            .reserve(RESERVED_EVENTS.saturating_sub(waiting));
        Ok(())
    }

    /// Reads one of the four chip registers (`offset` is the low two port bits).
    pub fn read(&self, offset: u8) -> u8 {
        match offset & 3 {
            0 => self.state.status,
            2 => self.state.mode_register,
            3 => self.state.command_register,
            _ => 0xFF,
        }
    }

    /// Writes one of the four chip registers at `cycle` (`offset` is the low two
    /// port bits).
    pub fn write(&mut self, offset: u8, value: u8, cycle: u64) {
        match offset & 3 {
            0 => self.write_parameter(value, cycle),
            2 => self.set_mode(value, cycle),
            3 => self.command(value, cycle),
            _ => {}
        }
    }

    /// Writes the speech of the open block of `mixer` on both sides with `gain`.
    pub fn write_sound(&mut self, mixer: &mut StereoMixer, gain: f32) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let time = self.cycle_clock.time(event.cycle);
            self.write_samples(mixer, gain, time);
            let Upd7752State {
                synthesizer,
                source,
                ..
            } = &mut self.state;
            match event.kind {
                VoiceEventKind::Frame => {
                    let is_silent = source.samples_before(time) > 0;
                    if is_silent {
                        *source = SampleSource::new(SYNTHESIS_RATE, time);
                    }
                    synthesizer.start_frame(&event.parameters, event.sample_count);
                }
                VoiceEventKind::Stop => synthesizer.stop(),
                VoiceEventKind::Reset => synthesizer.reset(),
            }
        }
        self.state.events = events;
        self.write_samples(mixer, gain, mixer.block_end());
    }

    /// Writes the samples before `end`. The source keeps its time in silence.
    fn write_samples(&mut self, mixer: &mut StereoMixer, gain: f32, end: OutputTime) {
        let Upd7752State {
            synthesizer,
            source,
            ..
        } = &mut self.state;
        let gain = [gain / STAGE_CLAMP as f32; 2];
        let mut buffer = [0.0; SAMPLE_BUFFER_SIZE];
        loop {
            let limit = source.samples_before(end).min(SAMPLE_BUFFER_SIZE);
            let mut count = 0;
            while count < limit
                && let Some(sample) = synthesizer.next_sample()
            {
                buffer[count] = sample as f32;
                count += 1;
            }
            if count == 0 {
                return;
            }
            source.write_mono(mixer, gain, &buffer[..count]);
        }
    }

    /// Whether the chip is actively synthesizing speech.
    pub fn is_busy(&self) -> bool {
        self.state.status & STATUS_BUSY != 0
    }

    /// Whether the chip is asserting its data-request interrupt line: it is busy
    /// in external-message mode and waiting for the next parameter byte. The host
    /// wires this to the voice interrupt so BASIC can feed frames in the
    /// background instead of blocking.
    pub fn wants_data(&self) -> bool {
        const REQUESTING: u8 = STATUS_BUSY | STATUS_REQUEST;
        self.state.status & REQUESTING == REQUESTING
    }

    /// The number of 10 kHz samples the present frame plays for, if the
    /// chip is between frames and has not yet requested the next one. The host
    /// converts this to a delay and calls [`Upd7752::arm_request`] afterwards so
    /// the feed is paced to real playback.
    pub fn pending_request_samples(&self) -> Option<u32> {
        self.state.awaiting_request.then_some(self.state.frame_size)
    }

    /// Re-asserts the data-request line for the next frame once the previous one
    /// has played, provided the chip is still synthesizing.
    pub fn arm_request(&mut self) {
        if self.state.awaiting_request && self.state.status & STATUS_BUSY != 0 {
            self.state.status |= STATUS_REQUEST;
        }
        self.state.awaiting_request = false;
    }

    /// Selects the frame size and resets the voice.
    fn set_mode(&mut self, value: u8, cycle: u64) {
        self.state.mode_register = value;
        self.state.frame_size = FRAME_SIZE[(value & 7) as usize];
        self.state.status = 0;
        self.push_event(VoiceEventKind::Reset, cycle);
    }

    /// Ends the utterance and executes a command.
    fn command(&mut self, value: u8, cycle: u64) {
        self.state.command_register = value;
        self.abort_voice(cycle);
        match value {
            COMMAND_EXTERNAL_MESSAGE => {
                self.state.status = STATUS_BUSY | STATUS_EXTERNAL | STATUS_REQUEST;
                self.state.param_index = 0;
                self.state.repeat_count = 0;
            }
            COMMAND_STOP => {}
            // Internal-voice commands index a ROM table we do not emulate.
            0x00..=0x04 => {}
            _ => self.state.status = STATUS_ERROR,
        }
    }

    /// Takes a parameter byte. The last byte of a frame starts it.
    fn write_parameter(&mut self, value: u8, cycle: u64) {
        if self.state.status & (STATUS_BUSY | STATUS_REQUEST) != STATUS_BUSY | STATUS_REQUEST {
            return;
        }

        let collecting = self.state.repeat_count == 0 || self.state.param_index > 0;
        let ready = if collecting {
            if self.state.param_index == 0 {
                self.state.repeat_count = u32::from(value >> 3);
            }
            self.state.param_buf[self.state.param_index] = value;
            self.state.param_index += 1;
            if self.state.param_index == FRAME_PARAM_COUNT {
                self.state.status &= !STATUS_REQUEST;
                self.state.param_index = 0;
                self.state.repeat_count = self.state.repeat_count.saturating_sub(1);
                true
            } else {
                // A leading zero repeat count is the end-of-speech marker.
                self.state.param_buf[0] >> 3 == 0
            }
        } else {
            // Repeat frame: only the amplitude/pitch byte is refreshed.
            self.state.param_buf[1..6].fill(0);
            self.state.param_buf[6] = value;
            self.state.status &= !STATUS_REQUEST;
            self.state.param_index = 0;
            self.state.repeat_count = self.state.repeat_count.saturating_sub(1);
            true
        };

        if ready {
            self.on_frame_ready(cycle);
        }
    }

    /// Starts the received frame. An end marker ends the utterance.
    fn on_frame_ready(&mut self, cycle: u64) {
        if self.state.param_buf[0] >> 3 == 0 {
            // End-of-speech marker: stop synthesis but stay in external mode so
            // the host can poll BSY going low.
            self.abort_voice(cycle);
            return;
        }
        self.push_event(VoiceEventKind::Frame, cycle);
        // The request line stays low while this frame plays; the host re-arms it
        // through arm_request once the playback delay elapses.
        self.state.awaiting_request = true;
    }

    /// Ends the utterance.
    fn abort_voice(&mut self, cycle: u64) {
        if self.is_busy() {
            self.push_event(VoiceEventKind::Stop, cycle);
        }
        self.state.status &= !STATUS_BUSY;
        self.state.param_index = 0;
        self.state.repeat_count = 0;
        self.state.awaiting_request = false;
    }

    /// Logs a change of the speech with the received parameters.
    fn push_event(&mut self, kind: VoiceEventKind, cycle: u64) {
        self.state.events.push(VoiceEvent {
            cycle,
            kind,
            parameters: self.state.param_buf,
            sample_count: self.state.frame_size,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use test_support::{
        allocation::count_allocations,
        sound::{SETTLED_FRAMES, assert_close, highest_foreign_component},
    };

    use super::*;

    const CYCLE_HERTZ: u32 = 3_993_600;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    /// CPU cycles of a frame with 100 samples.
    const FRAME_CYCLES: u64 = 39_936;
    /// Cycles of a block with 5 ms.
    const BLOCK_CYCLES: u64 = 19_968;
    /// Repeat count 1, voiced, mid-range coefficients and amplitude.
    const FRAME: [u8; FRAME_PARAM_COUNT] = [0x09, 0x55, 0x55, 0x55, 0x55, 0x55, 0xF3];

    fn write_frame(voice: &mut Upd7752, cycle: u64) {
        for byte in FRAME {
            voice.write(0, byte, cycle);
        }
    }

    /// Chip with the mode of 10 ms frames that waits for the first frame.
    fn waiting_voice() -> Upd7752 {
        let mut voice = Upd7752::new(CYCLE_CLOCK);
        voice.write(2, 0x00, 0);
        voice.write(3, COMMAND_EXTERNAL_MESSAGE, 0);
        voice
    }

    /// Plays frames that are complete at `starts` in blocks up to multiples of `block_cycles`.
    fn play(
        voice: &mut Upd7752,
        mixer: &mut StereoMixer,
        starts: &[u64],
        block_cycles: u64,
        cycles: Range<u64>,
    ) -> Vec<f32> {
        let mut frames = Vec::new();
        let mut output = vec![0.0; 200_000];
        let mut starts = starts.iter().copied().peekable();
        let mut start = cycles.start;
        while start < cycles.end {
            let end = cycles.end.min((start / block_cycles + 1) * block_cycles);
            while let Some(cycle) = starts.next_if(|cycle| *cycle < end) {
                voice.arm_request();
                write_frame(voice, cycle);
            }
            mixer.open_block(CYCLE_CLOCK.time(end));
            voice.write_sound(mixer, 1.0);
            let count = mixer.read(1.0, &mut output);
            for [left, right] in output[..count].as_chunks::<2>().0 {
                assert_eq!(left, right);
                frames.push(*left);
            }
            start = end;
        }
        frames
    }

    /// Output of `samples` with the first one at the cycle `start`.
    fn play_samples(samples: &[i32], start: u64, end: u64) -> Vec<f32> {
        let samples: Vec<f32> = samples.iter().map(|sample| *sample as f32).collect();
        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(end));
        SampleSource::new(SYNTHESIS_RATE, CYCLE_CLOCK.time(start)).write_mono(
            &mut mixer,
            [1.0 / 8_192.0; 2],
            &samples,
        );
        let mut output = vec![0.0; 200_000];
        let count = mixer.read(1.0, &mut output);
        output[..count].iter().copied().step_by(2).collect()
    }

    #[test]
    fn idle_status_is_clear_so_polling_proceeds() {
        let voice = Upd7752::new(CYCLE_CLOCK);
        assert_eq!(voice.read(0), 0);
    }

    #[test]
    fn mode_register_selects_the_frame_size() {
        let mut voice = Upd7752::new(CYCLE_CLOCK);
        voice.write(2, 0x04, 0); // 20 ms/frame, normal speed
        assert_eq!(voice.state.frame_size, 200);
        assert_eq!(voice.read(2), 0x04);
    }

    #[test]
    fn external_message_command_requests_data() {
        let mut voice = Upd7752::new(CYCLE_CLOCK);
        voice.write(3, COMMAND_EXTERNAL_MESSAGE, 0);
        assert_eq!(voice.read(0) & STATUS_EXTERNAL, STATUS_EXTERNAL);
        assert_eq!(voice.read(0) & STATUS_REQUEST, STATUS_REQUEST);
        assert_eq!(voice.read(0) & STATUS_BUSY, STATUS_BUSY);
    }

    #[test]
    fn data_is_ignored_until_external_mode_is_selected() {
        let mut voice = Upd7752::new(CYCLE_CLOCK);
        write_frame(&mut voice, 0);
        assert!(voice.state.events.is_empty());
    }

    #[test]
    fn completed_frame_plays_and_paces_the_next_request() {
        let mut voice = waiting_voice();
        write_frame(&mut voice, 0);
        assert!(voice.is_busy());
        // The request line stays low until the frame has played; the chip
        // reports the pending frame's length so the host can pace the re-request.
        assert_eq!(voice.read(0) & STATUS_REQUEST, 0);
        assert_eq!(voice.pending_request_samples(), Some(100));
        voice.arm_request();
        assert_eq!(voice.read(0) & STATUS_REQUEST, STATUS_REQUEST);
        assert_eq!(voice.pending_request_samples(), None);
        let output = play(
            &mut voice,
            &mut StereoMixer::default(),
            &[],
            BLOCK_CYCLES,
            0..FRAME_CYCLES,
        );
        assert!(output.iter().any(|sample| sample.abs() > 0.01));
    }

    #[test]
    fn terminator_frame_clears_busy() {
        let mut voice = waiting_voice();
        write_frame(&mut voice, 0);
        voice.arm_request();
        assert!(voice.is_busy());
        // A frame whose repeat field is zero ends the utterance.
        for byte in [0; FRAME_PARAM_COUNT] {
            voice.write(0, byte, FRAME_CYCLES);
        }
        assert!(!voice.is_busy());
        assert_eq!(voice.read(0) & STATUS_EXTERNAL, STATUS_EXTERNAL);
    }

    #[test]
    fn frames_are_continuous_for_every_latency_and_block_split() {
        const FRAMES: u64 = 40;
        const FIRST: u64 = 5_191;
        // The latency of the host has 0, 20 us, 0.1 ms, 0.3 ms, 1 ms and 3 ms.
        for latency in [0, 80, 400, 1_198, 3_994, 11_981] {
            let period = FRAME_CYCLES + latency;
            let starts: Vec<u64> = (0..FRAMES).map(|frame| FIRST + frame * period).collect();
            let end = starts[starts.len() - 1] + FRAME_CYCLES;

            // Every frame starts at the first sample from its write on.
            let mut synthesizer = Synthesizer::new();
            let mut samples = Vec::new();
            for start in &starts {
                let ticks = (start - FIRST) * u64::from(SYNTHESIS_RATE_HZ);
                let first_sample = ticks.div_ceil(u64::from(CYCLE_HERTZ)) as usize;
                while samples.len() < first_sample {
                    samples.push(synthesizer.next_sample().expect("the speech continues"));
                }
                synthesizer.start_frame(&FRAME, 100);
            }
            let end_ticks = (end - FIRST) * u64::from(SYNTHESIS_RATE_HZ);
            while samples.len() < end_ticks.div_ceil(u64::from(CYCLE_HERTZ)) as usize {
                samples.push(synthesizer.next_sample().expect("the speech continues"));
            }
            let expected = play_samples(&samples, FIRST, end);
            assert!(expected.iter().any(|sample| *sample > 0.3));

            for block_cycles in [end, BLOCK_CYCLES, 1_237] {
                let mut mixer = StereoMixer::default();
                let mut voice = waiting_voice();
                let output = play(&mut voice, &mut mixer, &starts, block_cycles, 0..end);
                assert_close(&output, &expected, 1e-5);
            }
        }
    }

    #[test]
    fn late_frame_starts_at_its_exact_cycle_after_silence() {
        // The second frame comes after the continuation of the first one.
        let starts = [1_003, 1_003 + 3 * FRAME_CYCLES + 157];
        let end = starts[1] + FRAME_CYCLES;
        let mut synthesizer = Synthesizer::new();
        let [first, second] = [200, 100].map(|count| {
            synthesizer.start_frame(&FRAME, 100);
            (0..count)
                .map(|_| synthesizer.next_sample().unwrap())
                .collect::<Vec<i32>>()
        });
        let expected: Vec<f32> = play_samples(&first, starts[0], end)
            .iter()
            .zip(play_samples(&second, starts[1], end))
            .map(|(first, second)| first + second)
            .collect();
        let mut mixer = StereoMixer::default();
        let output = play(
            &mut waiting_voice(),
            &mut mixer,
            &starts,
            BLOCK_CYCLES,
            0..end,
        );
        assert_close(&output, &expected, 1e-5);
    }

    #[test]
    fn end_of_an_utterance_leaves_silence() {
        const END: u64 = FRAME_CYCLES / 2;
        let ends: [fn(&mut Upd7752); 4] = [
            |voice| voice.write(3, COMMAND_STOP, END),
            |voice| voice.write(3, COMMAND_EXTERNAL_MESSAGE, END),
            |voice| voice.write(2, 0x01, END),
            |voice| {
                voice.arm_request();
                voice.write(0, 0, END);
            },
        ];
        let mut synthesizer = Synthesizer::new();
        synthesizer.start_frame(&FRAME, 100);
        synthesizer.stop();
        let samples: Vec<i32> = std::iter::from_fn(|| synthesizer.next_sample()).collect();
        let expected = play_samples(&samples, 0, 4 * FRAME_CYCLES);
        for end_utterance in ends {
            let mut voice = waiting_voice();
            let mut mixer = StereoMixer::default();
            write_frame(&mut voice, 0);
            end_utterance(&mut voice);
            let cycles = 0..4 * FRAME_CYCLES;
            let output = play(&mut voice, &mut mixer, &[], BLOCK_CYCLES, cycles);
            assert_close(&output, &expected, 1e-5);
            // The frame has 480 output frames.
            assert!(
                output[480 + SETTLED_FRAMES..]
                    .iter()
                    .all(|sample| *sample == 0.0)
            );
        }
    }

    #[test]
    fn speech_has_no_images() {
        /// End of the transition of a stream with 10 kHz at a delay of 47 frames.
        const TRANSITION_END: f64 = 6_200.0;
        let starts: Vec<u64> = (0..50).map(|frame| frame * (FRAME_CYCLES + 80)).collect();
        let end = starts[starts.len() - 1];
        let mut mixer = StereoMixer::default();
        let output = play(
            &mut waiting_voice(),
            &mut mixer,
            &starts,
            BLOCK_CYCLES,
            0..end,
        );
        let output = &output[SETTLED_FRAMES..][..16_384];
        assert!(output.iter().any(|sample| *sample > 0.3));
        let highest = highest_foreign_component(output, |hertz| hertz.min(TRANSITION_END));
        assert!(highest < -96.0, "{highest} dB");
    }

    #[test]
    fn restored_chip_continues_bit_identically() {
        const SPLIT: u64 = 3 * FRAME_CYCLES + 1_500;
        const END: u64 = 10 * FRAME_CYCLES;
        let starts: Vec<u64> = (0..9)
            .map(|frame| 700 + frame * (FRAME_CYCLES + 300))
            .collect();
        let (before, after) = starts.split_at(4);
        let mut mixer = StereoMixer::default();
        let mut original = waiting_voice();
        // The last frame waits in the log.
        play(
            &mut original,
            &mut mixer,
            &before[..3],
            BLOCK_CYCLES,
            0..SPLIT,
        );
        original.arm_request();
        write_frame(&mut original, before[3].max(SPLIT));

        let encoded = save_state::encode_runtime_state(&original.capture_state());
        let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
        let mut restored = Upd7752::new(CYCLE_CLOCK);
        restored.restore_state(decoded).unwrap();
        assert_eq!(restored.state, original.state);
        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();

        let expected = play(&mut original, &mut mixer, after, BLOCK_CYCLES, SPLIT..END);
        let output = play(
            &mut restored,
            &mut restored_mixer,
            after,
            BLOCK_CYCLES,
            SPLIT..END,
        );
        assert!(output.iter().any(|sample| *sample > 0.3));
        assert_eq!(output, expected);
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut voice = waiting_voice();
        write_frame(&mut voice, 20);
        let valid = voice.capture_state();
        assert!(voice.restore_state(valid.clone()).is_ok());
        let changes: [fn(&mut Upd7752State); 6] = [
            |state| {
                let other_rate = Rate::from_hertz(SYNTHESIS_RATE_HZ + 1);
                state.source = SampleSource::new(other_rate, CYCLE_CLOCK.time(0));
            },
            |state| state.synthesizer.set_invalid(),
            |state| state.param_index = FRAME_PARAM_COUNT,
            |state| state.frame_size = 0,
            |state| state.events[0].sample_count = 0,
            |state| state.events[0].cycle = 30,
        ];
        for change in changes {
            let mut state = valid.clone();
            change(&mut state);
            assert!(voice.validate_state(&state).is_err());
            assert!(voice.restore_state(state).is_err());
            assert_eq!(voice.state, valid);
        }
    }

    #[test]
    fn blocks_make_no_allocation() {
        let mut mixer = StereoMixer::default();
        mixer.prepare_rates(&[SYNTHESIS_RATE]);
        let mut voice = waiting_voice();
        let mut output = [0.0; 480];
        let mut play_blocks = |voice: &mut Upd7752, blocks: Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    // One command and one frame for each 8 port writes.
                    for write in 0..100 {
                        let cycle = block * BLOCK_CYCLES + write * 190;
                        voice.write(3, COMMAND_EXTERNAL_MESSAGE, cycle);
                        write_frame(voice, cycle);
                    }
                    mixer.open_block(CYCLE_CLOCK.time((block + 1) * BLOCK_CYCLES));
                    voice.write_sound(&mut mixer, 1.0);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        assert_eq!(play_blocks(&mut voice, 0..20), 0);
        let state = voice.capture_state();
        voice.restore_state(state).unwrap();
        assert_eq!(play_blocks(&mut voice, 20..40), 0);
    }

    #[test]
    fn fastest_register_program_makes_no_allocation() {
        /// Cycles of the fastest store instruction.
        const WRITE_CYCLES: usize = 11;
        let mut mixer = StereoMixer::default();
        mixer.prepare_rates(&[SYNTHESIS_RATE]);
        let mut voice = Upd7752::new(CYCLE_CLOCK);
        let mut output = [0.0; 480];
        let mut most_events = 0;
        let (allocations, ()) = count_allocations(|| {
            for block in 0..20 {
                let start = block * BLOCK_CYCLES;
                let end = start + BLOCK_CYCLES;
                for cycle in (start..end).step_by(WRITE_CYCLES) {
                    voice.write(2, cycle as u8, cycle);
                }
                most_events = most_events.max(voice.state.events.len());
                mixer.open_block(CYCLE_CLOCK.time(end));
                voice.write_sound(&mut mixer, 1.0);
                mixer.read(1.0, &mut output);
            }
        });
        assert_eq!(most_events, 1_816);
        assert_eq!(allocations, 0);
    }
}
