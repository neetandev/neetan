//! Shared FM audio driver.
//!
//! Encapsulates the machinery common to every YMFM sound device: clocking the
//! chip up to the current cycle on each port access, busy-flag timing, FM-timer
//! scheduling, coalesced IRQ-edge reporting, and the streams of the FM and the
//! SSG part. The board-specific port maps, IRQ routing, and any extra subsystems
//! (PCM86, ADPCM control, mailboxes) stay in the individual board wrappers.
//!
//! The driver is generic over [`OpnChip`]. It is decoupled from any scheduler
//! enum or interrupt controller: [`OpnFm::drain_timers`] returns
//! [`FmTimerAction`]s keyed by `timer_id`, and [`OpnFm::take_irq_change`]
//! reports the chip IRQ edge, leaving each consumer to map those onto its own
//! scheduler events and IRQ wiring.
//!
//! # Time of the FM samples
//!
//! The chip makes an FM sample after a fixed number of input clocks. The samples have exact times on
//! this grid. An access to the chip first runs it up to the cycle of the access, with the sample at
//! this instant included. Status, timers and the ADPCM memory depend on the samples before an
//! access. A register write acts on the next sample. The samples wait in a buffer until the sound of
//! the block is written.
//!
//! # Prescaler
//!
//! The prescaler of the YM2203 and YM2608 changes the clocks of the FM samples and of the SSG ticks
//! together. The next sample and the next tick keep their time. The new distance applies after
//! them. A held level continues without a step.
//!
//! # Key-on crossfade
//!
//! The crossfade is no behavior of the real chips. It is a workaround for badly behaving software.
//!
//! A key-on resets the phase of a note that still sounds, and its waveform jumps. The crossfade
//! blends the old note into the new one for 1 ms. The driver converts this time into FM samples of
//! the chip clock and the prescaler. The crossfade is a setting of the player and lies outside of
//! the saved state.
//!
//! # SSG part
//!
//! The SSG part has its own clock and changes its level at exact ticks. Both parts have the delay of
//! the mixer.

mod chips;

use step_synthesis::{Clock, OutputTime, Rate, SampleFrame, SampleStream, StereoMixer};
use ymfm_oxide::{SSG_VARIANT_OPN, Ym2608State, YmfmTimerUpdate};
pub use ymfm_oxide::{
    Y8950, YM2413_INSTRUMENT_DATA_SIZE, Ym2151, Ym2203, Ym2413, Ym2608, Ymf262, Ymf276,
};

pub use self::chips::OpnChip;
use self::chips::SSG_FULL_SCALE;
use crate::ssg_sound::{InputClock, Routing, SsgSound, SsgSoundState};

/// FM samples that wait for the end of a block without an allocation.
const RESERVED_SAMPLES: usize = 4096;

/// Samples that the chip makes in one step.
const SAMPLES_PER_STEP: usize = 64;

/// Key-on crossfades in one second. Each one takes 1 ms.
const CROSSFADES_PER_SECOND: u32 = 1_000;

/// SSG part of an FM chip.
type FmSsgSound = SsgSound<SSG_VARIANT_OPN>;

/// YM2608 ADPCM-A rhythm ROM size (`ym2608.rom`).
pub const RHYTHM_ROM_SIZE: usize = 8192;

/// Algorithmically generated YM2608 ADPCM-A rhythm ROM (8 KB).
///
/// Functional equivalent of the original chip samples with completely different
/// binary content, produced by an evolutionary algorithm. Shared by every OPNA
/// consumer that does not supply its own rhythm data.
pub static EVOLVED_RHYTHM_ROM: &[u8; RHYTHM_ROM_SIZE] =
    include_bytes!("../../../utils/rhythm/rhythm.bin");

/// FM timer scheduling request emitted by [`OpnFm::drain_timers`].
///
/// `timer_id` is 0 for timer A and 1 for timer B; each consumer maps it to its
/// own scheduler event kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FmTimerAction {
    /// Schedule the timer to fire at `fire_cycle` (CPU-clock units).
    Schedule {
        /// 0 = timer A, 1 = timer B.
        timer_id: u8,
        /// CPU cycle at which the timer should fire.
        fire_cycle: u64,
    },
    /// Cancel a previously scheduled timer.
    Cancel {
        /// 0 = timer A, 1 = timer B.
        timer_id: u8,
    },
}

impl save_state::StateEncode for FmTimerAction {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Schedule {
                timer_id,
                fire_cycle,
            } => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(timer_id, output);
                save_state::StateEncode::encode_state(fire_cycle, output);
            }
            Self::Cancel { timer_id } => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(timer_id, output);
            }
        }
    }
}

impl save_state::StateDecode for FmTimerAction {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        let tag = <u8 as save_state::StateDecode>::decode_state(decoder)?;
        let timer_id = <u8 as save_state::StateDecode>::decode_state(decoder)?;
        match tag {
            0 => Ok(Self::Schedule {
                timer_id,
                fire_cycle: <u64 as save_state::StateDecode>::decode_state(decoder)?,
            }),
            1 => Ok(Self::Cancel { timer_id }),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

save_state::runtime_state! {
/// Authoritative FM driver and streaming state.
#[derive(Clone)]
pub struct OpnFmState<ChipState, Frame> {
    chip: ChipState,
    cpu_clock_hz: u32,
    chip_clock_hz: u32,
    sample_clocks: u32,
    stream: SampleStream<Frame>,
    ssg: Option<SsgSoundState<SSG_VARIANT_OPN>>,
    fm_gain: Frame,
    chip_action_cycle: u64,
    busy_end_cycle: u64,
    irq_asserted: bool,
    timer_actions: Vec<FmTimerAction>,
}}

/// Authoritative YM2203 driver and streaming state.
pub type Ym2203RuntimeState = OpnFmState<Ym2203, f32>;
/// Authoritative YM2608 driver and streaming state.
pub type Ym2608RuntimeState = OpnFmState<Ym2608State, [f32; 2]>;
/// Authoritative YMF276 driver and streaming state.
pub type Ymf276RuntimeState = OpnFmState<Ymf276, [f32; 2]>;
/// Authoritative YM2151 driver and streaming state.
pub type Ym2151RuntimeState = OpnFmState<Ym2151, [f32; 2]>;
/// Authoritative YM2413 driver and streaming state.
pub type Ym2413RuntimeState = OpnFmState<Ym2413, f32>;
/// Authoritative Y8950 driver and streaming state.
pub type Y8950RuntimeState = OpnFmState<Y8950, f32>;
/// Authoritative YMF262 driver and streaming state.
pub type Ymf262RuntimeState = OpnFmState<Ymf262, [f32; 2]>;

/// Generic FM audio driver with exact chip and stream state.
pub struct OpnFm<C: OpnChip> {
    chip: C,
    cpu_clock_hz: u32,
    chip_clock_hz: u32,
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    /// Input clocks of one FM sample.
    sample_clocks: u32,
    stream: SampleStream<C::Frame>,
    ssg: Option<FmSsgSound>,
    /// Gain of the next FM samples.
    fm_gain: C::Frame,
    /// Whether the key-on crossfade is on.
    crossfade: bool,
    chip_action_cycle: u64,
    busy_end_cycle: u64,
    irq_asserted: bool,
    timer_actions: Vec<FmTimerAction>,
}

impl<C: OpnChip> OpnFm<C> {
    /// Creates a driver around a reset chip that starts at cycle 0.
    /// `chip_clock_hz` is the board's chip input clock, which scales the FM
    /// sample rate, the busy window, and the FM timer periods.
    pub fn new(cpu_clock_hz: u32, chip_clock_hz: u32) -> Self {
        Self::starting_at(cpu_clock_hz, chip_clock_hz, 0)
    }

    /// Creates a driver as [`Self::new`] with a chip that starts at `start_cycle`.
    pub fn starting_at(cpu_clock_hz: u32, chip_clock_hz: u32, start_cycle: u64) -> Self {
        let chip = C::create();
        let input_clock = InputClock {
            hertz: chip_clock_hz,
            divisor: 1,
        };
        let cycle_clock = Clock::new(Rate::from_hertz(cpu_clock_hz));
        let chip_clock = Clock::starting_at(
            Rate::from_hertz(chip_clock_hz),
            cycle_clock.time(start_cycle),
        );
        let first_sample = chip_clock.time(u64::from(C::FIRST_SAMPLE_CLOCKS));
        let sample_clocks = chip.sample_clocks();
        let sample_rate = input_clock.rate(sample_clocks);
        let ssg = chip.ssg_tick_clocks().map(|tick_clocks| {
            FmSsgSound::new(input_clock, tick_clocks, cycle_clock, first_sample)
        });
        Self {
            chip,
            cpu_clock_hz,
            chip_clock_hz,
            cycle_clock,
            sample_clocks,
            stream: SampleStream::new(sample_rate, first_sample, RESERVED_SAMPLES),
            ssg,
            fm_gain: C::Frame::FULL_GAIN,
            crossfade: false,
            chip_action_cycle: start_cycle,
            busy_end_cycle: start_cycle,
            irq_asserted: false,
            timer_actions: Vec::new(),
        }
    }

    /// Captures chip, timer, and stream state.
    pub fn capture_state(&self) -> OpnFmState<C::State, C::Frame> {
        OpnFmState {
            chip: self.chip.capture_state(),
            cpu_clock_hz: self.cpu_clock_hz,
            chip_clock_hz: self.chip_clock_hz,
            sample_clocks: self.sample_clocks,
            stream: self.stream.clone(),
            ssg: self.ssg.as_ref().map(FmSsgSound::capture_state),
            fm_gain: self.fm_gain,
            chip_action_cycle: self.chip_action_cycle,
            busy_end_cycle: self.busy_end_cycle,
            irq_asserted: self.irq_asserted,
            timer_actions: self.timer_actions.clone(),
        }
    }

    /// Validates captured state against retained clocks and chip resources.
    pub fn validate_state(
        &self,
        state: &OpnFmState<C::State, C::Frame>,
    ) -> Result<(), save_state::StateValidationError> {
        if state.cpu_clock_hz != self.cpu_clock_hz || state.chip_clock_hz != self.chip_clock_hz {
            return Err(save_state::StateValidationError::new(
                "OPN driver clock configuration differs",
            ));
        }
        save_state::ValidateState::validate_state(&state.stream, &())?;
        if state.sample_clocks == 0
            || state.stream.rate() != self.sample_rate(state.sample_clocks)
            || !state.fm_gain.is_finite()
            || state.timer_actions.iter().any(|action| match action {
                FmTimerAction::Schedule { timer_id, .. } | FmTimerAction::Cancel { timer_id } => {
                    *timer_id > 1
                }
            })
        {
            return Err(save_state::StateValidationError::new(
                "OPN streaming state is invalid",
            ));
        }
        match (&self.ssg, &state.ssg) {
            (Some(ssg), Some(state)) => ssg.validate_state(state)?,
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                return Err(save_state::StateValidationError::new(
                    "OPN driver has a different SSG part",
                ));
            }
        }
        self.chip.validate_state(&state.chip)
    }

    /// Restores exact streaming state without recreating the chip.
    pub fn restore_state(
        &mut self,
        state: OpnFmState<C::State, C::Frame>,
    ) -> Result<(), save_state::StateValidationError> {
        self.validate_state(&state)?;
        self.chip.replace_state(state.chip);
        self.sample_clocks = state.sample_clocks;
        self.apply_crossfade();
        self.stream.restore_state(state.stream)?;
        if let (Some(ssg), Some(state)) = (&mut self.ssg, state.ssg) {
            ssg.replace_state(state);
        }
        self.fm_gain = state.fm_gain;
        self.chip_action_cycle = state.chip_action_cycle;
        self.busy_end_cycle = state.busy_end_cycle;
        self.irq_asserted = state.irq_asserted;
        self.timer_actions = state.timer_actions;
        Ok(())
    }

    /// Returns the chip.
    pub fn chip(&self) -> &C {
        &self.chip
    }

    /// Borrows the chip for board-specific configuration (e.g. ADPCM setup).
    pub fn chip_mut(&mut self) -> &mut C {
        &mut self.chip
    }

    /// Sets the SSG parallel I/O input value (port 0 is A, port 1 is B).
    pub fn set_io_input(&mut self, port: u8, value: u8) {
        self.chip.set_io_input(port, value);
    }

    /// Returns whether the chip IRQ output is currently asserted.
    pub fn irq_asserted(&self) -> bool {
        self.irq_asserted
    }

    /// Returns the CPU cycle at which the busy flag clears.
    pub fn busy_end_cycle(&self) -> u64 {
        self.busy_end_cycle
    }

    /// Sets the gain of the FM part from the first sample after `current_cycle` on.
    pub fn set_fm_gain(&mut self, gain: C::Frame, current_cycle: u64) {
        self.sync(current_cycle);
        self.fm_gain = gain;
    }

    /// Turns the key-on crossfade on or off.
    pub fn set_crossfade(&mut self, enabled: bool) {
        self.crossfade = enabled;
        self.apply_crossfade();
    }

    /// Passes the length of the crossfade at the current FM sample rate to the chip.
    fn apply_crossfade(&mut self) {
        let samples = if self.crossfade {
            let crossfade_clocks = CROSSFADES_PER_SECOND * self.sample_clocks;
            let samples = (self.chip_clock_hz + crossfade_clocks / 2) / crossfade_clocks;
            samples.clamp(1, u32::from(u16::MAX)) as u16
        } else {
            0
        };
        self.chip.set_crossfade_samples(samples);
    }

    fn apply_busy(&mut self, busy_clocks: u32, current_cycle: u64) {
        if busy_clocks != 0 {
            let cpu_clocks = u64::from(busy_clocks) * u64::from(self.cpu_clock_hz)
                / u64::from(self.chip_clock_hz);
            self.busy_end_cycle = current_cycle + cpu_clocks;
        }
    }

    fn busy_at(&self, current_cycle: u64) -> bool {
        current_cycle < self.busy_end_cycle
    }

    /// Rate of FM samples with `sample_clocks` input clocks.
    fn sample_rate(&self, sample_clocks: u32) -> Rate {
        Rate::new(self.chip_clock_hz, sample_clocks)
    }

    /// Runs the chip up to `current_cycle`. The samples wait for the end of the
    /// block, and the internal clock of the chip is up to date when registers are
    /// accessed.
    pub fn sync(&mut self, current_cycle: u64) {
        self.run_until(self.cycle_clock.time(current_cycle));
    }

    /// Makes all FM samples up to `time`, with the sample at this instant included.
    fn run_until(&mut self, time: OutputTime) {
        let mut remaining = self.stream.due_samples(time);
        let mut native = [C::SILENCE; SAMPLES_PER_STEP];
        while remaining > 0 {
            let step = &mut native[..remaining.min(SAMPLES_PER_STEP)];
            self.chip.generate(step);
            remaining -= step.len();
            let gain = self.fm_gain;
            self.stream
                .extend(step.iter().map(|sample| C::scale(*sample).scaled(gain)));
        }
    }

    /// Passes the effect of a register or address write on the SSG part and on the prescaler to the
    /// streams.
    fn update_streams(&mut self, current_cycle: u64) {
        let Some(ssg) = &mut self.ssg else {
            return;
        };
        if let Some(write) = self.chip.take_ssg_write() {
            ssg.write_register(write.register, write.value, current_cycle);
        }
        let sample_clocks = self.chip.sample_clocks();
        if sample_clocks != self.sample_clocks {
            if let Some(tick_clocks) = self.chip.ssg_tick_clocks() {
                ssg.set_tick_clocks(tick_clocks, current_cycle);
            }
            self.sample_clocks = sample_clocks;
            self.stream.set_rate(self.sample_rate(sample_clocks));
            self.apply_crossfade();
        }
    }

    /// Records the cycle at which the current chip access happens (used as the
    /// base for timer scheduling in [`OpnFm::drain_timers`]).
    pub fn set_action_cycle(&mut self, current_cycle: u64) {
        self.chip_action_cycle = current_cycle;
    }

    /// Reads the low-bank status register (with sync + busy reconciliation).
    pub fn read_status(&mut self, current_cycle: u64) -> u8 {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy = self.busy_at(current_cycle);
        self.chip.read_status(busy)
    }

    /// Reads the currently addressed low-bank register.
    pub fn read_data(&mut self, current_cycle: u64) -> u8 {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        self.chip.read_data()
    }

    /// Reads the high-bank status register (OPNA only).
    pub fn read_status_hi(&mut self, current_cycle: u64) -> u8 {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy = self.busy_at(current_cycle);
        self.chip.read_status_hi(busy)
    }

    /// Reads the currently addressed high-bank register (OPNA only).
    pub fn read_data_hi(&mut self, current_cycle: u64) -> u8 {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        self.chip.read_data_hi()
    }

    /// Latches the low-bank register address.
    pub fn write_address(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_address(value);
        self.apply_busy(busy_clocks, current_cycle);
        self.update_streams(current_cycle);
    }

    /// Writes the addressed low-bank register.
    pub fn write_data(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_data(value);
        self.apply_busy(busy_clocks, current_cycle);
        self.update_streams(current_cycle);
    }

    /// Latches the high-bank register address (OPNA only).
    pub fn write_address_hi(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_address_hi(value);
        self.apply_busy(busy_clocks, current_cycle);
        self.update_streams(current_cycle);
    }

    /// Writes the addressed high-bank register (OPNA only).
    pub fn write_data_hi(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_data_hi(value);
        self.apply_busy(busy_clocks, current_cycle);
        self.update_streams(current_cycle);
    }

    /// Notifies the chip that timer `timer_id` has expired.
    pub fn timer_expired(&mut self, timer_id: u32, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        self.chip.timer_expired(timer_id);
    }

    /// Drains pending FM timer schedule/cancel requests, keyed by `timer_id`.
    pub fn drain_timers(&mut self) -> &[FmTimerAction] {
        self.timer_actions.clear();
        let current_cycle = self.chip_action_cycle;
        for timer_id in [0u8, 1u8] {
            let Some(update) = self.chip.take_timer_update(timer_id) else {
                continue;
            };
            match update {
                YmfmTimerUpdate::Cancel => {
                    self.timer_actions.push(FmTimerAction::Cancel { timer_id });
                }
                YmfmTimerUpdate::Schedule(duration_in_clocks) => {
                    let cpu_cycles = u64::from(duration_in_clocks) * u64::from(self.cpu_clock_hz)
                        / u64::from(self.chip_clock_hz);
                    self.timer_actions.push(FmTimerAction::Schedule {
                        timer_id,
                        fire_cycle: current_cycle + cpu_cycles,
                    });
                }
            }
        }
        self.timer_actions.as_slice()
    }

    /// Returns and clears the coalesced chip IRQ-output edge, updating the
    /// cached [`OpnFm::irq_asserted`] state.
    pub fn take_irq_change(&mut self) -> Option<bool> {
        let change = self.chip.take_irq_update();
        if let Some(asserted) = change {
            self.irq_asserted = asserted;
        }
        change
    }

    /// Returns and clears the pending CT-output change reported by the chip.
    pub fn take_ct_change(&mut self) -> Option<u8> {
        self.chip.take_ct_update()
    }

    /// Writes the sound before the end of the open block of `mixer`. A mono chip
    /// has the same sound on both sides.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.run_until(mixer.block_end());
        self.stream.write(mixer, [gain; 2]);
        if let Some(ssg) = &mut self.ssg {
            let routing = Routing::Mono {
                full_scale: SSG_FULL_SCALE,
                gain,
            };
            ssg.write(mixer, routing);
        }
    }

    /// Resets the chip at `current_cycle`. The sound up to the reset keeps its
    /// place in the output stream, and the times of the FM samples continue.
    /// The reset reports no IRQ change and cancels no scheduled timer event.
    /// The caller resets its own IRQ line and timer events.
    pub fn reset(&mut self, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip = C::create();
        if let Some(ssg) = &mut self.ssg {
            ssg.reset(current_cycle);
        }
        self.apply_crossfade();
        self.update_streams(current_cycle);
        self.chip_action_cycle = current_cycle;
        self.busy_end_cycle = current_cycle;
        self.irq_asserted = false;
        self.timer_actions.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use step_synthesis::Delay;
    use test_support::{allocation::count_allocations, sound::SETTLED_FRAMES};

    use super::*;

    const CPU_CLOCK_HZ: u32 = 8_000_000;
    const YM2203_CLOCK_HZ: u32 = 3_993_600;
    const YM2608_CLOCK_HZ: u32 = 7_987_200;
    const YM2151_CLOCK_HZ: u32 = 4_000_000;
    /// Input clock of a chip with FM sample rates below the output rate.
    const LOW_CLOCK_HZ: u32 = 1_228_800;
    /// Cycles of a block of 2.5 ms.
    const BLOCK_CYCLES: u64 = 20_000;

    /// Address writes that select the prescaler.
    const PRESCALER_ADDRESSES: [u8; 3] = [0x2D, 0x2E, 0x2F];

    /// Writes of a sustained tone on the first OPN channel.
    const TONE: [(u8, u8); 14] = [
        (0xB0, 0x07),
        (0xB4, 0xC0),
        (0x30, 0x01),
        (0x40, 0x00),
        (0x44, 0x7F),
        (0x48, 0x7F),
        (0x4C, 0x7F),
        (0x50, 0x1F),
        (0x60, 0x00),
        (0x70, 0x00),
        (0x80, 0x0F),
        (0xA4, 0x22),
        (0xA0, 0x69),
        (0x28, 0xF0),
    ];

    /// Writes that stop the phase of the tone. The tone holds its last level.
    const HOLD: [(u8, u8); 2] = [(0xA4, 0x00), (0xA0, 0x00)];

    /// Writes of a sustained tone on the first OPM channel.
    const OPM_TONE: [(u8, u8); 6] = [
        (0x20, 0xC7),
        (0x28, 0x4A),
        (0x40, 0x01),
        (0x60, 0x00),
        (0x80, 0x1F),
        (0x08, 0x08),
    ];

    fn write_all<C: OpnChip>(fm: &mut OpnFm<C>, writes: &[(u8, u8)], cycle: u64) {
        for &(register, value) in writes {
            fm.write_address(register, cycle);
            fm.write_data(value, cycle);
        }
    }

    /// Plays one block up to `end` and returns its interleaved output.
    fn play_block<C: OpnChip>(fm: &mut OpnFm<C>, mixer: &mut StereoMixer, end: u64) -> Vec<f32> {
        mixer.open_block(fm.cycle_clock.time(end));
        fm.write(mixer, 1.0);
        let mut output = vec![0.0; 48_000];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Left side of an interleaved output.
    fn left(output: &[f32]) -> Vec<f32> {
        output.iter().step_by(2).copied().collect()
    }

    /// Pseudo random numbers of a linear congruential generator.
    struct Random(u32);

    impl Random {
        fn next(&mut self, range: Range<u32>) -> u32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            range.start + (self.0 >> 8) % (range.end - range.start)
        }
    }

    /// Plays random notes, SSG writes and prescaler changes in `cycles`. The blocks end at the
    /// multiples of `block_cycles`.
    fn play_random<C: OpnChip>(
        fm: &mut OpnFm<C>,
        mixer: &mut StereoMixer,
        seed: u32,
        cycles: Range<u64>,
        block_cycles: u64,
    ) -> Vec<f32> {
        let mut random = Random(seed);
        let mut output = Vec::new();
        let mut cycle = cycles.start;
        let mut block_end = (cycles.start + block_cycles).min(cycles.end);
        loop {
            cycle += u64::from(random.next(0..3_000));
            while block_end <= cycle.min(cycles.end) {
                output.extend(play_block(fm, mixer, block_end));
                if block_end == cycles.end {
                    return output;
                }
                block_end = (block_end + block_cycles).min(cycles.end);
            }
            let value = random.next(0..256) as u8;
            match random.next(0..8) {
                0 => {
                    let address = PRESCALER_ADDRESSES[usize::from(value % 3)];
                    fm.write_address(address, cycle);
                }
                1 => write_all(fm, &[(0x28, value & 0xF0)], cycle),
                2 => write_all(fm, &[(0xA4, value & 0x3F), (0xA0, value)], cycle),
                3 => write_all(fm, &[(0x40, value & 0x1F)], cycle),
                4 => write_all(fm, &[(0x08, value & 0x1F), (0x07, value | 0xC0)], cycle),
                _ => write_all(fm, &[(value % 14, value)], cycle),
            }
        }
    }

    #[test]
    fn schedule_then_cancel_timer_a_round_trip() {
        let mut fm = OpnFm::<Ym2608>::new(CPU_CLOCK_HZ, YM2608_CLOCK_HZ);
        write_all(&mut fm, &[(0x24, 0xFF), (0x25, 0x03), (0x27, 0x01)], 0);
        let scheduled = fm
            .drain_timers()
            .iter()
            .any(|a| matches!(a, FmTimerAction::Schedule { timer_id: 0, .. }));
        assert!(scheduled, "loading timer A should schedule it");

        write_all(&mut fm, &[(0x27, 0x00)], 0);
        let cancelled = fm
            .drain_timers()
            .iter()
            .any(|a| matches!(a, FmTimerAction::Cancel { timer_id: 0 }));
        assert!(cancelled, "clearing timer A load should cancel it");
    }

    #[test]
    fn samples_have_the_times_of_the_input_clock_for_every_prescaler() {
        let mut fm = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, YM2203_CLOCK_HZ);
        let mut mixer = StereoMixer::default();
        let mut random = Random(1);
        let input_clock = Clock::new(Rate::from_hertz(YM2203_CLOCK_HZ));
        let (mut cycle, mut block_end) = (0, 0);
        let mut next_sample = 4;
        let mut sample_clocks = 72;
        for _ in 0..20_000 {
            cycle += u64::from(random.next(0..200));
            if cycle > block_end {
                block_end += BLOCK_CYCLES;
                assert!(cycle <= block_end);
                fm.sync(cycle - 1);
            }
            let choice = random.next(0..3) as usize;
            fm.write_address(PRESCALER_ADDRESSES[choice], cycle);
            let elapsed_clocks = cycle * u64::from(YM2203_CLOCK_HZ);
            while next_sample * u64::from(CPU_CLOCK_HZ) <= elapsed_clocks {
                next_sample += sample_clocks;
            }
            sample_clocks = u64::from(fm.chip.sample_clocks());
            let time = fm.stream.next_sample_time();
            assert_eq!(input_clock.ticks_before(time), next_sample);
            assert_eq!(input_clock.ticks_until(time), next_sample + 1);
            if random.next(0..50) == 0 {
                play_block(&mut fm, &mut mixer, cycle);
                block_end = cycle;
            }
        }
    }

    #[test]
    fn both_parts_change_at_their_exact_time() {
        for (chip_clock_hz, prescaler) in [
            (YM2203_CLOCK_HZ, 0x2D),
            (YM2203_CLOCK_HZ, 0x2E),
            (YM2203_CLOCK_HZ, 0x2F),
            (LOW_CLOCK_HZ, 0x2D),
            (LOW_CLOCK_HZ, 0x2E),
        ] {
            /// Cycle of the changes.
            const CHANGE: u64 = 200_123;
            const END: u64 = 230_000;
            /// Frame before the change.
            const FIRST_FRAME: usize = 1_150;
            let play = |write: (u8, u8)| {
                let mut fm = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, chip_clock_hz);
                let mut mixer = StereoMixer::default();
                fm.write_address(prescaler, 0);
                write_all(&mut fm, &TONE, 0);
                write_all(&mut fm, &HOLD, 20_000);
                write_all(&mut fm, &[(0x07, 0x3F)], 0);
                write_all(&mut fm, &[write], CHANGE);
                let next_sample = fm.stream.next_sample_time();
                let output = left(&play_block(&mut fm, &mut mixer, END));
                let (first, last) = (output[FIRST_FRAME], output[output.len() - 1]);
                assert!((last - first).abs() > 0.05, "{first} {last}");
                let missing: f64 = output[FIRST_FRAME..]
                    .iter()
                    .map(|sample| f64::from((last - sample) / (last - first)))
                    .sum();
                let frame = FIRST_FRAME as f64 + missing - 0.5 - Delay::default().frames() as f64;
                (frame, next_sample, fm.sample_clocks)
            };
            let frames_per_cycle = 48_000.0 / f64::from(CPU_CLOCK_HZ);

            let (frame, _, _) = play((0x08, 0x0F));
            let error = frame - CHANGE as f64 * frames_per_cycle;
            assert!(error.abs() < 2e-3, "SSG {prescaler:02X}: {error} frames");

            // The level changes in the middle between two samples.
            let (frame, next_sample, sample_clocks) = play((0x40, 0x7F));
            let fine = Clock::new(Rate::from_hertz(48_000_000));
            let next_frame = fine.ticks_before(next_sample) as f64 / 1_000.0;
            let sample_frames = f64::from(sample_clocks) * 48_000.0 / f64::from(chip_clock_hz);
            let error = frame - (next_frame - 0.5 * sample_frames);
            assert!(error.abs() < 3e-3, "FM {prescaler:02X}: {error} frames");
        }
    }

    #[test]
    fn a_held_level_has_no_step_at_a_prescaler_change() {
        for (chip_clock_hz, highest_error) in [(YM2203_CLOCK_HZ, 1e-5), (LOW_CLOCK_HZ, 3e-5)] {
            let mut fm = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, chip_clock_hz);
            let mut mixer = StereoMixer::default();
            write_all(&mut fm, &TONE, 0);
            write_all(&mut fm, &HOLD, 20_000);
            write_all(&mut fm, &[(0x07, 0x3F), (0x08, 0x0B)], 0);
            let mut random = Random(7);
            let mut cycle = 20_000;
            let mut output = Vec::new();
            for block in 1..80 {
                let end = block * BLOCK_CYCLES;
                while cycle < end {
                    let address = PRESCALER_ADDRESSES[random.next(0..3) as usize];
                    fm.write_address(address, cycle);
                    cycle += u64::from(random.next(1..2_000));
                }
                output.extend(play_block(&mut fm, &mut mixer, end));
            }
            let held = &left(&output)[400..];
            assert!(held[0].abs() > 0.1, "{}", held[0]);
            let error = held
                .iter()
                .map(|sample| (sample - held[0]).abs())
                .fold(0.0, f32::max);
            assert!(error < highest_error, "{chip_clock_hz} Hz: {error}");
        }
    }

    #[test]
    fn output_is_independent_of_the_blocks() {
        const END: u64 = 400_000;
        fn check<C: OpnChip>(chip_clock_hz: u32) {
            for seed in 0..4 {
                let play = |block_cycles| {
                    let mut fm = OpnFm::<C>::new(CPU_CLOCK_HZ, chip_clock_hz);
                    write_all(&mut fm, &TONE, 0);
                    let mut mixer = StereoMixer::default();
                    play_random(&mut fm, &mut mixer, seed, 0..END, block_cycles)
                };
                let expected = play(BLOCK_CYCLES);
                assert!(expected.iter().any(|sample| *sample > 0.1));
                for block_cycles in [END, 1_237, 160, 41] {
                    let output = play(block_cycles);
                    assert_eq!(output.len(), expected.len());
                    for (left, right) in output.iter().zip(&expected) {
                        assert!((left - right).abs() < 1e-5);
                    }
                }
            }
        }
        check::<Ym2203>(YM2203_CLOCK_HZ);
        check::<Ym2203>(LOW_CLOCK_HZ);
        check::<Ym2608>(YM2608_CLOCK_HZ);
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        const SPLIT: u64 = 100_003;
        const WAITING: u64 = 110_001;
        const END: u64 = 400_000;
        let new_chip = || OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, LOW_CLOCK_HZ);
        for seed in 0..4 {
            let mut original = new_chip();
            let mut mixer = StereoMixer::default();
            write_all(&mut original, &TONE, 0);
            play_random(&mut original, &mut mixer, seed, 0..SPLIT, BLOCK_CYCLES);
            for (address, cycle) in [(0x2F, SPLIT + 900), (0x2D, SPLIT + 4_000)] {
                original.write_address(address, cycle);
                write_all(&mut original, &[(0x08, 0x0C)], cycle + 10);
            }
            original.sync(WAITING);

            let encoded = save_state::encode_runtime_state(&original.capture_state());
            let empty = save_state::encode_runtime_state(&new_chip().capture_state());
            assert!(
                encoded.len() > empty.len() + 200,
                "samples wait in the state"
            );
            let decoded: Ym2203RuntimeState =
                save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
            let mut restored = new_chip();
            restored.restore_state(decoded).unwrap();
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();
            let play_rest = |fm: &mut OpnFm<Ym2203>, mixer: &mut StereoMixer| {
                play_random(fm, mixer, seed + 9, WAITING..END, BLOCK_CYCLES)
            };
            let expected = play_rest(&mut original, &mut mixer);
            assert!(expected.iter().any(|sample| *sample > 0.1));
            assert_eq!(play_rest(&mut restored, &mut restored_mixer), expected);
        }
    }

    #[test]
    fn states_with_other_clocks_or_parts_are_rejected() {
        let mut target = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, YM2203_CLOCK_HZ);
        let other = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, LOW_CLOCK_HZ);
        assert!(target.restore_state(other.capture_state()).is_err());
        let mut state = target.capture_state();
        state.sample_clocks = 36;
        assert!(target.restore_state(state).is_err());
        let mut state = target.capture_state();
        state.fm_gain = f32::NAN;
        assert!(target.restore_state(state).is_err());
        let mut state = target.capture_state();
        state.ssg = None;
        assert!(target.restore_state(state).is_err());
        assert!(target.restore_state(target.capture_state()).is_ok());
    }

    #[test]
    fn reset_silences_the_chip_and_keeps_the_sound_before_it() {
        const RESET: u64 = 400_000;
        fn check<C: OpnChip>(chip_clock_hz: u32, writes: &[(u8, u8)]) {
            let mut fm = OpnFm::<C>::new(CPU_CLOCK_HZ, chip_clock_hz);
            let mut mixer = StereoMixer::default();
            write_all(&mut fm, writes, 0);
            fm.reset(RESET);
            assert_eq!(fm.sample_clocks, fm.chip.sample_clocks());
            let output = left(&play_block(&mut fm, &mut mixer, 2 * RESET));
            let reset_frame = 2_400 + Delay::default().frames();
            let before = &output[SETTLED_FRAMES..reset_frame - 50];
            let after = &output[reset_frame + 50..];
            for part in before.chunks(500) {
                assert!(part.iter().any(|sample| sample.abs() > 0.1));
            }
            assert!(after.iter().all(|sample| sample.abs() < 1e-6));
        }
        check::<Ym2151>(YM2151_CLOCK_HZ, &OPM_TONE);
        check::<Ym2203>(YM2203_CLOCK_HZ, &TONE);
        check::<Ym2608>(YM2608_CLOCK_HZ, &[(0x07, 0x3F), (0x08, 0x0F)]);
    }

    #[test]
    fn muted_samples_are_silent_and_the_chip_continues() {
        const MUTE: u64 = 200_000;
        const END_OF_MUTE: u64 = 300_000;
        let play = |gain| {
            let mut fm = OpnFm::<Ym2151>::new(CPU_CLOCK_HZ, YM2151_CLOCK_HZ);
            write_all(&mut fm, &OPM_TONE, 0);
            fm.set_fm_gain([gain; 2], MUTE);
            fm.set_fm_gain([1.0; 2], END_OF_MUTE);
            left(&play_block(&mut fm, &mut StereoMixer::default(), 800_000))
        };
        let (muted, audible) = (play(0.0), play(1.0));
        assert_eq!(muted[..1_190], audible[..1_190]);
        assert!(muted[1_300..1_800].iter().all(|sample| *sample == 0.0));
        assert!(audible[1_300..1_800].iter().any(|sample| *sample > 0.1));
        assert_eq!(muted[1_900..], audible[1_900..]);
    }

    #[test]
    fn a_late_start_shifts_the_samples() {
        let first_sample = |start_cycle| {
            let fm = OpnFm::<Ym2413>::starting_at(3_579_545, 3_579_545, start_cycle);
            fm.cycle_clock.ticks_before(fm.stream.next_sample_time())
        };
        assert_eq!(first_sample(0), 72);
        assert_eq!(first_sample(100_001), 100_073);
    }

    #[test]
    fn blocks_make_no_allocation() {
        let mut fm = OpnFm::<Ym2608>::new(CPU_CLOCK_HZ, YM2608_CLOCK_HZ);
        let mut mixer = StereoMixer::default();
        let mut output = [0.0; 480];
        let mut play_blocks = |fm: &mut OpnFm<Ym2608>, blocks: Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    let start = block * BLOCK_CYCLES;
                    for write in 0..400 {
                        let cycle = start + write * 50;
                        fm.write_address(PRESCALER_ADDRESSES[(write % 3) as usize], cycle);
                        write_all(fm, &[(write as u8 % 14, write as u8)], cycle);
                    }
                    fm.write_address(0x2F, start + BLOCK_CYCLES - 1);
                    fm.drain_timers();
                    mixer.open_block(fm.cycle_clock.time(start + BLOCK_CYCLES));
                    fm.write(&mut mixer, 1.0);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        play_blocks(&mut fm, 0..1);
        assert_eq!(play_blocks(&mut fm, 1..20), 0);
        let state = fm.capture_state();
        fm.restore_state(state).unwrap();
        assert_eq!(play_blocks(&mut fm, 20..40), 0);
    }

    /// Slow release of the tone. A key-on after a key-off restarts a loud note.
    const SLOW_RELEASE: (u8, u8) = (0x80, 0x01);

    /// Key-off and key-on of the tone.
    const KEYS: [(u8, u8); 2] = [(0x28, 0x00), (0x28, 0xF0)];

    /// Returns the samples from a restart of the tone up to the last one with a change by the
    /// crossfade of the chip.
    fn measured_crossfade(fm: &OpnFm<Ym2203>) -> usize {
        let play = |mut chip: Ym2203| {
            let mut output = vec![Ym2203::SILENCE; 2_000];
            let write = |chip: &mut Ym2203, register, value| {
                chip.write_address(register);
                chip.write_data(value);
            };
            for (register, value) in TONE.into_iter().chain([SLOW_RELEASE]) {
                write(&mut chip, register, value);
            }
            chip.generate(&mut output[..310]);
            for (register, value) in KEYS {
                write(&mut chip, register, value);
                chip.generate(&mut output[..1]);
            }
            chip.generate(&mut output);
            output
        };
        let mut reference = fm.chip().capture_state();
        reference.set_crossfade_samples(0);
        let expected = play(reference);
        play(fm.chip().capture_state())
            .iter()
            .zip(&expected)
            .rposition(|(left, right)| left.data != right.data)
            .map_or(0, |index| index + 2)
    }

    /// Asserts a crossfade of `samples`. The last samples can round to the new note.
    fn assert_crossfade(fm: &OpnFm<Ym2203>, samples: usize) {
        let measured = measured_crossfade(fm);
        assert!(
            (samples.saturating_sub(4)..=samples).contains(&measured),
            "{measured} of {samples}"
        );
    }

    #[test]
    fn the_crossfade_takes_one_millisecond_for_every_prescaler() {
        for (chip_clock_hz, lengths) in [
            (YM2203_CLOCK_HZ, [55, 111, 166]),
            (LOW_CLOCK_HZ, [17, 34, 51]),
        ] {
            let mut fm = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, chip_clock_hz);
            assert_crossfade(&fm, 0);
            fm.set_crossfade(true);
            for (address, samples) in PRESCALER_ADDRESSES.into_iter().zip(lengths) {
                fm.write_address(address, 0);
                assert_crossfade(&fm, samples);
            }
            fm.set_crossfade(false);
            assert_crossfade(&fm, 0);
        }
    }

    #[test]
    fn the_crossfade_setting_survives_a_reset_and_a_restored_state() {
        let mut on = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, YM2203_CLOCK_HZ);
        let mut off = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, YM2203_CLOCK_HZ);
        on.set_crossfade(true);
        on.write_address(0x2F, 0);
        on.reset(1_000);
        assert_crossfade(&on, 55);
        let on_state = on.capture_state();
        on.restore_state(off.capture_state()).unwrap();
        assert_crossfade(&on, 55);
        off.restore_state(on_state).unwrap();
        assert_crossfade(&off, 0);
    }

    #[test]
    fn a_state_within_a_crossfade_continues_bit_identically() {
        const KEY_ON: u64 = 50_000;
        const SPLIT: u64 = KEY_ON + 4_000;
        let new_chip = || {
            let mut fm = OpnFm::<Ym2203>::new(CPU_CLOCK_HZ, YM2203_CLOCK_HZ);
            fm.set_crossfade(true);
            fm
        };
        let mut original = new_chip();
        write_all(&mut original, &TONE, 0);
        write_all(&mut original, &[SLOW_RELEASE], 0);
        write_all(&mut original, &KEYS[..1], KEY_ON - 200);
        write_all(&mut original, &KEYS[1..], KEY_ON);
        original.sync(SPLIT);

        let encoded = save_state::encode_runtime_state(&original.capture_state());
        let quiet = save_state::encode_runtime_state(&new_chip().capture_state());
        assert!(encoded.len() > quiet.len() + 200, "the state has a note");
        let decoded: Ym2203RuntimeState =
            save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        let mut restored = new_chip();
        restored.restore_state(decoded).unwrap();
        let play = |fm: &mut OpnFm<Ym2203>| {
            play_block(fm, &mut StereoMixer::default(), SPLIT + BLOCK_CYCLES)
        };
        let expected = play(&mut original);
        assert!(expected.iter().any(|sample| *sample > 0.1));
        assert_eq!(play(&mut restored), expected);
    }

    #[test]
    fn restarts_with_a_crossfade_make_no_allocation() {
        let mut fm = OpnFm::<Ym2608>::new(CPU_CLOCK_HZ, YM2608_CLOCK_HZ);
        fm.set_crossfade(true);
        write_all(&mut fm, &TONE, 0);
        write_all(&mut fm, &[SLOW_RELEASE], 0);
        let play_restarts = |fm: &mut OpnFm<Ym2608>, cycles: Range<u64>| {
            count_allocations(|| {
                for cycle in cycles.step_by(1_000) {
                    write_all(fm, &KEYS[..1], cycle);
                    write_all(fm, &KEYS[1..], cycle + 500);
                }
            })
            .0
        };
        assert_eq!(play_restarts(&mut fm, 1_000..100_000), 0);
        let state = fm.capture_state();
        fm.restore_state(state).unwrap();
        assert_eq!(play_restarts(&mut fm, 100_000..200_000), 0);
    }
}
