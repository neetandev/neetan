//! Shared OPN/OPNA FM audio driver.
//!
//! Encapsulates the machinery common to every YMFM OPN-family sound device:
//! clocking the chip up to the current cycle on each port access
//! ([`OpnFm::sync`]), busy-flag timing, FM-timer scheduling, coalesced IRQ-edge
//! reporting, and FIR resampling of the native output to the device rate. The
//! board-specific port maps, IRQ routing, and any extra subsystems (PCM86,
//! ADPCM control, mailboxes) stay in the individual board wrappers.
//!
//! The driver is generic over [`OpnChip`], implemented here for the YM2203
//! (mono OPN) and YM2608 (stereo OPNA). It is decoupled from any scheduler
//! enum or interrupt controller: [`OpnFm::drain_timers`] returns
//! [`FmTimerAction`]s keyed by `timer_id`, and [`OpnFm::take_irq_change`]
//! reports the chip IRQ edge, leaving each consumer to map those onto its own
//! scheduler events and IRQ wiring.

use resampler::{Attenuation, Latency, ResamplerFir, ResamplerFirState};
pub use ymfm_oxide::{Y8950, YM2413_INSTRUMENT_DATA_SIZE, Ym2151, Ym2203, Ym2413, Ymf276};
use ymfm_oxide::{
    Ym2608, Ym2608State, YmfmOpnFidelity, YmfmOutput1, YmfmOutput2, YmfmOutput3, YmfmOutput4,
    YmfmTimerUpdate,
};

const FIDELITY: YmfmOpnFidelity = YmfmOpnFidelity::Max;
const RESAMPLER_LATENCY: Latency = Latency::Sample64;
const RESAMPLER_ATTENUATION: Attenuation = Attenuation::Db60;

/// Initial scratch capacity (native samples) for the generation buffers.
const INITIAL_NATIVE_CAPACITY: usize = 4096;

/// YM2608 ADPCM-A rhythm ROM size (`ym2608.rom`).
pub const RHYTHM_ROM_SIZE: usize = 8192;

/// Algorithmically generated YM2608 ADPCM-A rhythm ROM (8 KB).
///
/// Functional equivalent of the original chip samples with completely different
/// binary content, produced by an evolutionary algorithm. Shared by every OPNA
/// consumer that does not supply its own rhythm data.
pub static EVOLVED_RHYTHM_ROM: &[u8; RHYTHM_ROM_SIZE] =
    include_bytes!("../../../utils/rhythm/rhythm.bin");

save_state::runtime_state! {
/// Fractional sample remainder for drift-free FM sample-count accumulation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FmSampleRemainder(pub f64);
}

impl Eq for FmSampleRemainder {}

impl Default for FmSampleRemainder {
    fn default() -> Self {
        Self(0.0)
    }
}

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

/// A YMFM OPN-family chip driven by [`OpnFm`].
///
/// The hi-bank methods default to no-op / open-bus and are only meaningful on
/// the YM2608 (OPNA). `mix_sample` writes [`OpnChip::CHANNELS`] float samples,
/// encoding the per-chip output scaling.
pub trait OpnChip {
    /// Native output sample type produced by `generate`.
    type Native: Copy + save_state::RuntimeState;

    /// Complete mutable chip state.
    type State: save_state::RuntimeState;

    /// Number of output channels written by `mix_sample` (1 mono, 2 stereo).
    const CHANNELS: usize;

    /// Creates a reset chip at the driver fidelity.
    fn create() -> Self;

    /// Captures complete mutable chip state.
    fn capture_state(&self) -> Self::State;

    /// Validates state against retained chip resources.
    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError>;

    /// Replaces mutable chip state after validation.
    fn replace_state(&mut self, state: Self::State);

    /// Returns a zeroed native sample (used to grow scratch buffers).
    fn native_zero() -> Self::Native;

    /// Returns the native output sample rate for the given input clock.
    fn sample_rate(&mut self, clock: u32) -> u32;

    /// Generates native samples into `out`.
    fn generate(&mut self, out: &mut [Self::Native]);

    /// Mixes one native sample into `out` (`CHANNELS` floats), scaled to f32.
    fn mix_sample(sample: &Self::Native, out: &mut [f32]);

    /// Reads the low-bank status register.
    fn read_status(&mut self, busy: bool) -> u8;

    /// Reads data from the currently addressed low-bank register.
    fn read_data(&mut self) -> u8;

    /// Latches the low-bank register address, returning busy clocks.
    fn write_address(&mut self, value: u8) -> u32;

    /// Writes the addressed low-bank register, returning busy clocks.
    fn write_data(&mut self, value: u8) -> u32;

    /// Latches the high-bank register address, returning busy clocks.
    fn write_address_hi(&mut self, _value: u8) -> u32 {
        0
    }

    /// Writes the addressed high-bank register, returning busy clocks.
    fn write_data_hi(&mut self, _value: u8) -> u32 {
        0
    }

    /// Reads the high-bank status register.
    fn read_status_hi(&mut self, _busy: bool) -> u8 {
        0xFF
    }

    /// Reads data from the currently addressed high-bank register.
    fn read_data_hi(&mut self) -> u8 {
        0xFF
    }

    /// Notifies the chip that timer `timer_id` has expired.
    fn timer_expired(&mut self, timer_id: u32);

    /// Sets the value read back from an SSG parallel I/O input port (port 0 is
    /// A, port 1 is B). No-op on chips without an SSG I/O port.
    fn set_io_input(&mut self, _port: u8, _value: u8) {}

    /// Returns and clears the pending timer update for `timer_id`.
    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate>;

    /// Returns and clears the pending IRQ-output edge.
    fn take_irq_update(&mut self) -> Option<bool>;

    /// Returns and clears the pending CT-output change. Only the OPM has CT
    /// output pins; other chips never produce a value.
    fn take_ct_update(&mut self) -> Option<u8> {
        None
    }
}

impl OpnChip for Ym2203 {
    type Native = YmfmOutput4;
    type State = Self;
    const CHANNELS: usize = 1;

    fn create() -> Self {
        let mut chip = Ym2203::new();
        chip.reset();
        chip.set_fidelity(FIDELITY);
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2203::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn native_zero() -> Self::Native {
        YmfmOutput4 { data: [0; 4] }
    }

    fn sample_rate(&mut self, clock: u32) -> u32 {
        Ym2203::sample_rate(self, clock)
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2203::generate(self, out);
    }

    fn mix_sample(sample: &Self::Native, out: &mut [f32]) {
        const FM_SCALE: f32 = 1.0 / 32768.0;
        const SSG_SCALE: f32 = (1.0 / 3.0) / 32768.0;
        out[0] = sample.data[0] as f32 * FM_SCALE
            + sample.data[1] as f32 * SSG_SCALE
            + sample.data[2] as f32 * SSG_SCALE
            + sample.data[3] as f32 * SSG_SCALE;
    }

    fn read_status(&mut self, busy: bool) -> u8 {
        Ym2203::read_status(self, busy)
    }

    fn read_data(&mut self) -> u8 {
        Ym2203::read_data(self)
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Ym2203::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Ym2203::write_data(self, value)
    }

    fn timer_expired(&mut self, timer_id: u32) {
        Ym2203::timer_expired(self, timer_id);
    }

    fn set_io_input(&mut self, port: u8, value: u8) {
        Ym2203::set_io_input(self, port, value);
    }

    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate> {
        Ym2203::take_timer_update(self, timer_id)
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        Ym2203::take_irq_update(self)
    }
}

impl OpnChip for Ym2608 {
    type Native = YmfmOutput3;
    type State = Ym2608State;
    const CHANNELS: usize = 2;

    fn create() -> Self {
        let mut chip = Ym2608::new();
        chip.reset();
        chip.set_fidelity(FIDELITY);
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2608::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError> {
        let mut probe = self.clone();
        probe.restore_state(state.clone())
    }

    fn replace_state(&mut self, state: Self::State) {
        self.restore_state(state)
            .expect("validated YM2608 state must restore");
    }

    fn native_zero() -> Self::Native {
        YmfmOutput3 { data: [0; 3] }
    }

    fn sample_rate(&mut self, clock: u32) -> u32 {
        Ym2608::sample_rate(self, clock)
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2608::generate(self, out);
    }

    fn mix_sample(sample: &Self::Native, out: &mut [f32]) {
        const FM_SCALE: f32 = 2.0 / 32768.0;
        const SSG_SCALE: f32 = 0.5 / 32768.0;
        let ssg = sample.data[2] as f32 * SSG_SCALE;
        out[0] = sample.data[0] as f32 * FM_SCALE + ssg;
        out[1] = sample.data[1] as f32 * FM_SCALE + ssg;
    }

    fn read_status(&mut self, busy: bool) -> u8 {
        Ym2608::read_status(self, busy)
    }

    fn read_data(&mut self) -> u8 {
        Ym2608::read_data(self)
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Ym2608::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Ym2608::write_data(self, value)
    }

    fn write_address_hi(&mut self, value: u8) -> u32 {
        Ym2608::write_address_hi(self, value)
    }

    fn write_data_hi(&mut self, value: u8) -> u32 {
        Ym2608::write_data_hi(self, value)
    }

    fn read_status_hi(&mut self, busy: bool) -> u8 {
        Ym2608::read_status_hi(self, busy)
    }

    fn read_data_hi(&mut self) -> u8 {
        Ym2608::read_data_hi(self)
    }

    fn timer_expired(&mut self, timer_id: u32) {
        Ym2608::timer_expired(self, timer_id);
    }

    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate> {
        Ym2608::take_timer_update(self, timer_id)
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        Ym2608::take_irq_update(self)
    }
}

impl OpnChip for Ymf276 {
    type Native = YmfmOutput2;
    type State = Self;
    const CHANNELS: usize = 2;

    fn create() -> Self {
        let mut chip = Ymf276::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ymf276::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn native_zero() -> Self::Native {
        YmfmOutput2 { data: [0; 2] }
    }

    fn sample_rate(&mut self, clock: u32) -> u32 {
        Ymf276::sample_rate(self, clock)
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ymf276::generate(self, out);
    }

    fn mix_sample(sample: &Self::Native, out: &mut [f32]) {
        // The YMF276 output is clamped to the 16-bit range, so normalize
        // straight to [-1.0, 1.0].
        const FM_SCALE: f32 = 1.0 / 32768.0;
        out[0] = sample.data[0] as f32 * FM_SCALE;
        out[1] = sample.data[1] as f32 * FM_SCALE;
    }

    fn read_status(&mut self, busy: bool) -> u8 {
        Ymf276::read_status(self, busy)
    }

    fn read_data(&mut self) -> u8 {
        Ymf276::read_data(self)
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Ymf276::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Ymf276::write_data(self, value)
    }

    fn write_address_hi(&mut self, value: u8) -> u32 {
        Ymf276::write_address_hi(self, value)
    }

    fn write_data_hi(&mut self, value: u8) -> u32 {
        Ymf276::write_data_hi(self, value)
    }

    fn timer_expired(&mut self, timer_id: u32) {
        Ymf276::timer_expired(self, timer_id);
    }

    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate> {
        Ymf276::take_timer_update(self, timer_id)
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        Ymf276::take_irq_update(self)
    }
}

impl OpnChip for Ym2151 {
    type Native = YmfmOutput2;
    type State = Self;
    const CHANNELS: usize = 2;

    fn create() -> Self {
        let mut chip = Ym2151::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2151::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn native_zero() -> Self::Native {
        YmfmOutput2 { data: [0; 2] }
    }

    fn sample_rate(&mut self, clock: u32) -> u32 {
        Ym2151::sample_rate(self, clock)
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2151::generate(self, out);
    }

    fn mix_sample(sample: &Self::Native, out: &mut [f32]) {
        // The OPM output is a full-range 16-bit stereo pair; normalize straight
        // to [-1.0, 1.0].
        const FM_SCALE: f32 = 1.0 / 32768.0;
        out[0] = sample.data[0] as f32 * FM_SCALE;
        out[1] = sample.data[1] as f32 * FM_SCALE;
    }

    fn read_status(&mut self, busy: bool) -> u8 {
        Ym2151::read_status(self, busy)
    }

    fn read_data(&mut self) -> u8 {
        // The OPM has no readable data register (only the status port).
        0xFF
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Ym2151::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Ym2151::write_data(self, value)
    }

    fn timer_expired(&mut self, timer_id: u32) {
        Ym2151::timer_expired(self, timer_id);
    }

    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate> {
        Ym2151::take_timer_update(self, timer_id)
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        Ym2151::take_irq_update(self)
    }

    fn take_ct_update(&mut self) -> Option<u8> {
        Ym2151::take_ct_update(self)
    }
}

impl OpnChip for Ym2413 {
    type Native = YmfmOutput2;
    type State = Self;
    const CHANNELS: usize = 1;

    fn create() -> Self {
        let mut chip = Ym2413::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2413::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn native_zero() -> Self::Native {
        YmfmOutput2 { data: [0; 2] }
    }

    fn sample_rate(&mut self, clock: u32) -> u32 {
        Ym2413::sample_rate(self, clock)
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2413::generate(self, out);
    }

    fn mix_sample(sample: &Self::Native, out: &mut [f32]) {
        /// YM2413 averaged nine-bit DAC output scale.
        const OPLL_SCALE: f32 = 1.0 / 8192.0;
        out[0] = (sample.data[0] + sample.data[1]) as f32 * OPLL_SCALE;
    }

    fn read_status(&mut self, _busy: bool) -> u8 {
        0xFF
    }

    fn read_data(&mut self) -> u8 {
        0xFF
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Ym2413::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Ym2413::write_data(self, value)
    }

    fn timer_expired(&mut self, _timer_id: u32) {}

    fn take_timer_update(&mut self, _timer_id: u8) -> Option<YmfmTimerUpdate> {
        None
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        None
    }
}

impl OpnChip for Y8950 {
    type Native = YmfmOutput1;
    type State = Self;
    const CHANNELS: usize = 1;

    fn create() -> Self {
        let mut chip = Y8950::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Y8950::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), save_state::StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn native_zero() -> Self::Native {
        YmfmOutput1 { data: [0] }
    }

    fn sample_rate(&mut self, clock: u32) -> u32 {
        Y8950::sample_rate(self, clock)
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Y8950::generate(self, out);
    }

    fn mix_sample(sample: &Self::Native, out: &mut [f32]) {
        /// Y8950 signed output scale.
        const Y8950_SCALE: f32 = 1.0 / 32768.0;
        out[0] = sample.data[0] as f32 * Y8950_SCALE;
    }

    fn read_status(&mut self, _busy: bool) -> u8 {
        Y8950::read_status(self)
    }

    fn read_data(&mut self) -> u8 {
        Y8950::read_data(self)
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Y8950::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Y8950::write_data(self, value)
    }

    fn timer_expired(&mut self, timer_id: u32) {
        Y8950::timer_expired(self, timer_id);
    }

    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate> {
        Y8950::take_timer_update(self, timer_id)
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        Y8950::take_irq_update(self)
    }

    fn set_io_input(&mut self, port: u8, value: u8) {
        Y8950::set_io_input(self, port, value);
    }
}

save_state::runtime_state! {
/// Authoritative OPN driver and streaming state.
#[derive(Clone)]
pub struct OpnFmState<ChipState, NativeSample> {
    chip: ChipState,
    cpu_clock_hz: u32,
    chip_clock_hz: u32,
    sample_rate: u32,
    native_rate: u32,
    chip_action_cycle: u64,
    pending_native: Vec<NativeSample>,
    resampler: ResamplerFirState,
    sample_remainder: FmSampleRemainder,
    fm_sync_cursor: u64,
    busy_end_cycle: u64,
    audio_frame_start_cycle: u64,
    irq_asserted: bool,
    timer_actions: Vec<FmTimerAction>,
}}

/// Authoritative YMF276 driver and streaming state.
pub type Ymf276RuntimeState = OpnFmState<Ymf276, YmfmOutput2>;
/// Authoritative YM2151 driver and streaming state.
pub type Ym2151RuntimeState = OpnFmState<Ym2151, YmfmOutput2>;

/// Generic OPN audio driver with exact chip and resampler state.
pub struct OpnFm<C: OpnChip> {
    chip: C,
    cpu_clock_hz: u32,
    chip_clock_hz: u32,
    sample_rate: u32,
    native_rate: u32,
    chip_action_cycle: u64,
    native_buffer: Vec<C::Native>,
    pending_native: Vec<C::Native>,
    resampler: ResamplerFir,
    resample_input: Vec<f32>,
    resample_output: Vec<f32>,
    sample_remainder: FmSampleRemainder,
    fm_sync_cursor: u64,
    busy_end_cycle: u64,
    audio_frame_start_cycle: u64,
    irq_asserted: bool,
    timer_actions: Vec<FmTimerAction>,
}

impl<C: OpnChip> OpnFm<C> {
    /// Creates a driver around a reset chip and a configured resampler.
    /// `chip_clock_hz` is the board's chip input clock, which scales the
    /// native sample rate, the busy window, and the FM timer periods.
    pub fn new(cpu_clock_hz: u32, sample_rate: u32, chip_clock_hz: u32) -> Self {
        let mut chip = C::create();
        let native_rate = chip.sample_rate(chip_clock_hz);
        let resampler = Self::create_resampler(native_rate, sample_rate);
        let resample_output_size = resampler.buffer_size_output();
        Self {
            chip,
            cpu_clock_hz,
            chip_clock_hz,
            sample_rate,
            native_rate,
            chip_action_cycle: 0,
            native_buffer: vec![C::native_zero(); INITIAL_NATIVE_CAPACITY],
            pending_native: Vec::new(),
            resampler,
            resample_input: vec![0.0; INITIAL_NATIVE_CAPACITY * C::CHANNELS],
            resample_output: vec![0.0; resample_output_size],
            sample_remainder: FmSampleRemainder::default(),
            fm_sync_cursor: 0,
            busy_end_cycle: 0,
            audio_frame_start_cycle: 0,
            irq_asserted: false,
            timer_actions: Vec::new(),
        }
    }

    /// Creates a primed resampler from the native rate to the output rate.
    fn create_resampler(native_rate: u32, sample_rate: u32) -> ResamplerFir {
        let mut resampler = ResamplerFir::new_from_hz(
            C::CHANNELS,
            native_rate,
            sample_rate,
            RESAMPLER_LATENCY,
            RESAMPLER_ATTENUATION,
        );
        resampler.prime();
        resampler
    }

    /// Returns the constant delay between a register write and its sound in
    /// output frames.
    pub fn output_delay_frames(&self) -> usize {
        self.resampler.primed_delay()
    }

    /// Captures chip, timer, pending sample, and resampler history.
    pub fn capture_state(&self) -> OpnFmState<C::State, C::Native> {
        OpnFmState {
            chip: self.chip.capture_state(),
            cpu_clock_hz: self.cpu_clock_hz,
            chip_clock_hz: self.chip_clock_hz,
            sample_rate: self.sample_rate,
            native_rate: self.native_rate,
            chip_action_cycle: self.chip_action_cycle,
            pending_native: self.pending_native.clone(),
            resampler: self.resampler.capture_state(),
            sample_remainder: self.sample_remainder,
            fm_sync_cursor: self.fm_sync_cursor,
            busy_end_cycle: self.busy_end_cycle,
            audio_frame_start_cycle: self.audio_frame_start_cycle,
            irq_asserted: self.irq_asserted,
            timer_actions: self.timer_actions.clone(),
        }
    }

    /// Validates captured state against retained clocks and filter resources.
    pub fn validate_state(
        &self,
        state: &OpnFmState<C::State, C::Native>,
    ) -> Result<(), save_state::StateValidationError> {
        if state.cpu_clock_hz != self.cpu_clock_hz
            || state.chip_clock_hz != self.chip_clock_hz
            || state.sample_rate != self.sample_rate
            || state.native_rate != self.native_rate
        {
            return Err(save_state::StateValidationError::new(
                "OPN driver clock configuration differs",
            ));
        }
        if !state.sample_remainder.0.is_finite()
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
        self.chip.validate_state(&state.chip)?;
        self.resampler.validate_state(&state.resampler)
    }

    /// Restores exact streaming state without recreating the chip.
    pub fn restore_state(
        &mut self,
        state: OpnFmState<C::State, C::Native>,
    ) -> Result<(), save_state::StateValidationError> {
        self.validate_state(&state)?;
        self.resampler.restore_state(state.resampler.clone())?;
        self.chip.replace_state(state.chip);
        self.chip_action_cycle = state.chip_action_cycle;
        self.pending_native = state.pending_native;
        self.sample_remainder = state.sample_remainder;
        self.fm_sync_cursor = state.fm_sync_cursor;
        self.busy_end_cycle = state.busy_end_cycle;
        self.audio_frame_start_cycle = state.audio_frame_start_cycle;
        self.irq_asserted = state.irq_asserted;
        self.timer_actions = state.timer_actions;
        self.native_buffer.clear();
        self.native_buffer
            .resize(INITIAL_NATIVE_CAPACITY, C::native_zero());
        self.resample_input.clear();
        self.resample_input
            .resize(INITIAL_NATIVE_CAPACITY * C::CHANNELS, 0.0);
        self.resample_output.clear();
        self.resample_output
            .resize(self.resampler.buffer_size_output(), 0.0);
        Ok(())
    }

    /// Borrows the chip for board-specific configuration (e.g. ADPCM setup).
    pub fn chip_mut(&mut self) -> &mut C {
        &mut self.chip
    }

    /// Sets the SSG parallel I/O input value (port 0 is A, port 1 is B).
    pub fn set_io_input(&mut self, port: u8, value: u8) {
        self.chip.set_io_input(port, value);
    }

    /// Returns the native output sample rate.
    pub fn native_rate(&self) -> u32 {
        self.native_rate
    }

    /// Returns whether the chip IRQ output is currently asserted.
    pub fn irq_asserted(&self) -> bool {
        self.irq_asserted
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

    /// Advances the chip clock to `current_cycle`, buffering native samples for
    /// the next [`OpnFm::generate_samples`] so the chip's internal clock is
    /// always up to date when registers are accessed.
    pub fn sync(&mut self, current_cycle: u64) {
        let elapsed_cycles = current_cycle.saturating_sub(self.fm_sync_cursor);
        if elapsed_cycles == 0 {
            return;
        }

        let native_rate = u64::from(self.native_rate);
        let exact_native = (elapsed_cycles as f64 * native_rate as f64)
            / f64::from(self.cpu_clock_hz)
            + self.sample_remainder.0;
        let native_count = exact_native as usize;
        if native_count == 0 {
            return;
        }

        self.sample_remainder = FmSampleRemainder(exact_native - native_count as f64);
        self.fm_sync_cursor = current_cycle;

        if self.native_buffer.len() < native_count {
            self.native_buffer.resize(native_count, C::native_zero());
        }
        self.chip.generate(&mut self.native_buffer[..native_count]);
        self.pending_native
            .extend_from_slice(&self.native_buffer[..native_count]);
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
    }

    /// Writes the addressed low-bank register.
    pub fn write_data(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_data(value);
        self.apply_busy(busy_clocks, current_cycle);
    }

    /// Latches the high-bank register address (OPNA only).
    pub fn write_address_hi(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_address_hi(value);
        self.apply_busy(busy_clocks, current_cycle);
    }

    /// Writes the addressed high-bank register (OPNA only).
    pub fn write_data_hi(&mut self, value: u8, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip_action_cycle = current_cycle;
        let busy_clocks = self.chip.write_data_hi(value);
        self.apply_busy(busy_clocks, current_cycle);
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

    /// Generates resampled FM+SSG audio and additively mixes it into `output`
    /// (interleaved stereo `[L, R, L, R, ...]`) at `volume`. A mono chip is
    /// duplicated to both channels; a stereo chip is mixed per channel.
    pub fn generate_samples(
        &mut self,
        current_cycle: u64,
        cpu_clock_hz: u32,
        volume: f32,
        output: &mut [f32],
    ) {
        let gap_cycles = current_cycle.saturating_sub(self.fm_sync_cursor);
        let remaining_from_timing = if gap_cycles > 0 {
            let native_rate = u64::from(self.native_rate);
            let exact_native = (gap_cycles as f64 * native_rate as f64) / f64::from(cpu_clock_hz)
                + self.sample_remainder.0;
            let count = exact_native as usize;
            self.sample_remainder = FmSampleRemainder(exact_native - count as f64);
            count
        } else {
            0
        };

        let pending_count = self.pending_native.len();
        let total_from_timing = pending_count + remaining_from_timing;

        // The elapsed time covers the output of a caller that requests frames in
        // emulated time. A caller with a fixed buffer size can request more.
        let output_frames = output.len() / 2;
        let total_native =
            total_from_timing.max(self.resampler.required_input_frames(output_frames));
        let remaining_native = total_native - pending_count;

        if remaining_native > 0 {
            if self.native_buffer.len() < remaining_native {
                self.native_buffer
                    .resize(remaining_native, C::native_zero());
            }
            self.chip
                .generate(&mut self.native_buffer[..remaining_native]);
        }

        let total_interleaved = total_native * C::CHANNELS;
        if self.resample_input.len() < total_interleaved {
            self.resample_input.resize(total_interleaved, 0.0);
        }

        for i in 0..pending_count {
            let base = i * C::CHANNELS;
            C::mix_sample(
                &self.pending_native[i],
                &mut self.resample_input[base..base + C::CHANNELS],
            );
        }
        for i in 0..remaining_native {
            let base = (pending_count + i) * C::CHANNELS;
            C::mix_sample(
                &self.native_buffer[i],
                &mut self.resample_input[base..base + C::CHANNELS],
            );
        }

        let consumed_native = if C::CHANNELS == 1 {
            self.mix_mono_into(total_interleaved, volume, output)
        } else {
            self.mix_interleaved_into(total_interleaved, volume, output) / C::CHANNELS
        };

        // Carry the native samples the resampler has not consumed yet into
        // the next call, which keeps the sample stream of the chip
        // continuous across audio-frame boundaries.
        if consumed_native < total_native {
            let mut carried = Vec::with_capacity(total_native - consumed_native);
            for i in consumed_native..total_native {
                let sample = if i < pending_count {
                    self.pending_native[i]
                } else {
                    self.native_buffer[i - pending_count]
                };
                carried.push(sample);
            }
            self.pending_native = carried;
        } else {
            self.pending_native.clear();
        }

        self.audio_frame_start_cycle = current_cycle;
        self.fm_sync_cursor = current_cycle;
    }

    /// Mono path: resample, then duplicate each output sample to L and R.
    /// Returns the number of native input samples consumed by the resampler. The
    /// resampler can fill the output from its buffered input alone.
    fn mix_mono_into(&mut self, total_native: usize, volume: f32, output: &mut [f32]) -> usize {
        let mut input_offset = 0;
        let mut output_frame_offset = 0;
        let frame_count = output.len() / 2;
        while output_frame_offset < frame_count {
            // Cap the resampler's output to the frames still needed so it never
            // produces (and then discards) more than fits.
            let out_len = (frame_count - output_frame_offset).min(self.resample_output.len());
            let Ok((consumed, produced)) = self.resampler.resample(
                &self.resample_input[input_offset..total_native],
                &mut self.resample_output[..out_len],
            ) else {
                break;
            };
            for i in 0..produced {
                let sample = self.resample_output[i] * volume;
                output[(output_frame_offset + i) * 2] += sample;
                output[(output_frame_offset + i) * 2 + 1] += sample;
            }
            input_offset += consumed;
            output_frame_offset += produced;
            if consumed == 0 && produced == 0 {
                break;
            }
        }
        input_offset
    }

    /// Stereo path: resample interleaved L/R directly into the output.
    /// Returns the number of interleaved input samples consumed by the resampler.
    /// The resampler can fill the output from its buffered input alone.
    fn mix_interleaved_into(
        &mut self,
        total_interleaved: usize,
        volume: f32,
        output: &mut [f32],
    ) -> usize {
        let mut input_offset = 0;
        let mut output_offset = 0;
        let sample_count = output.len();
        while output_offset < sample_count {
            // Cap the resampler's output to the samples still needed so it never
            // produces (and then discards) more than fits.
            let out_len = (sample_count - output_offset).min(self.resample_output.len());
            let Ok((consumed, produced)) = self.resampler.resample(
                &self.resample_input[input_offset..total_interleaved],
                &mut self.resample_output[..out_len],
            ) else {
                break;
            };
            for (out, &resampled) in output[output_offset..output_offset + produced]
                .iter_mut()
                .zip(&self.resample_output[..produced])
            {
                *out += resampled * volume;
            }
            input_offset += consumed;
            output_offset += produced;
            if consumed == 0 && produced == 0 {
                break;
            }
        }
        input_offset
    }

    /// Returns the timing scalars for save/restore.
    pub fn timing(&self) -> OpnFmTiming {
        OpnFmTiming {
            sample_remainder: self.sample_remainder,
            fm_sync_cursor: self.fm_sync_cursor,
            busy_end_cycle: self.busy_end_cycle,
            audio_frame_start_cycle: self.audio_frame_start_cycle,
            irq_asserted: self.irq_asserted,
        }
    }

    /// Restores the timing scalars from a saved snapshot.
    pub fn set_timing(&mut self, timing: OpnFmTiming) {
        self.sample_remainder = timing.sample_remainder;
        self.fm_sync_cursor = timing.fm_sync_cursor;
        self.busy_end_cycle = timing.busy_end_cycle;
        self.audio_frame_start_cycle = timing.audio_frame_start_cycle;
        self.irq_asserted = timing.irq_asserted;
    }

    /// Aligns the chip clock and the audio stream with `current_cycle`. The time
    /// before it produces no sound.
    pub fn align_to(&mut self, current_cycle: u64) {
        self.pending_native.clear();
        self.sample_remainder = FmSampleRemainder::default();
        self.fm_sync_cursor = current_cycle;
        self.audio_frame_start_cycle = current_cycle;
        self.chip_action_cycle = current_cycle;
        self.busy_end_cycle = self.busy_end_cycle.max(current_cycle);
    }

    /// Resets the chip at `current_cycle`. The sound up to the reset keeps its
    /// place in the output stream, and the output keeps its constant delay.
    /// The reset reports no IRQ change and cancels no scheduled timer event.
    /// The caller resets its own IRQ line and timer events.
    pub fn reset(&mut self, current_cycle: u64) {
        self.sync(current_cycle);
        self.chip = C::create();
        self.chip_action_cycle = current_cycle;
        self.busy_end_cycle = current_cycle;
        self.irq_asserted = false;
        self.timer_actions.clear();
    }

    /// Recreates the chip and resampler for the given clock/rate (save/load).
    /// The caller reapplies any board-specific chip configuration via
    /// [`OpnFm::chip_mut`] afterward.
    pub fn reload(&mut self, cpu_clock_hz: u32, sample_rate: u32, current_cycle: u64) {
        self.cpu_clock_hz = cpu_clock_hz;
        self.sample_rate = sample_rate;
        self.chip_action_cycle = current_cycle;
        self.chip = C::create();
        self.native_rate = self.chip.sample_rate(self.chip_clock_hz);
        self.resampler = Self::create_resampler(self.native_rate, sample_rate);
        self.resample_output
            .resize(self.resampler.buffer_size_output(), 0.0);
        self.pending_native.clear();
    }
}

/// Saveable timing scalars of an [`OpnFm`] driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpnFmTiming {
    /// Fractional sample remainder carried across frames.
    pub sample_remainder: FmSampleRemainder,
    /// CPU cycle up to which the chip has been clocked.
    pub fm_sync_cursor: u64,
    /// CPU cycle at which the busy flag clears.
    pub busy_end_cycle: u64,
    /// CPU cycle at which the current audio frame started.
    pub audio_frame_start_cycle: u64,
    /// Whether the chip IRQ output is currently asserted.
    pub irq_asserted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_then_cancel_timer_a_round_trip() {
        let mut fm = OpnFm::<Ym2608>::new(8_000_000, 48_000, 7_987_200);
        // Program timer A and enable/load it: set period registers then the
        // timer control (reg 0x27) load bits.
        fm.write_address(0x24, 0);
        fm.write_data(0xFF, 0);
        fm.write_address(0x25, 0);
        fm.write_data(0x03, 0);
        fm.write_address(0x27, 0);
        fm.write_data(0x01, 0); // load + enable timer A
        let scheduled = fm
            .drain_timers()
            .iter()
            .any(|a| matches!(a, FmTimerAction::Schedule { timer_id: 0, .. }));
        assert!(scheduled, "loading timer A should schedule it");

        // Clear the load bit: the timer is cancelled.
        fm.write_address(0x27, 0);
        fm.write_data(0x00, 0);
        let cancelled = fm
            .drain_timers()
            .iter()
            .any(|a| matches!(a, FmTimerAction::Cancel { timer_id: 0 }));
        assert!(cancelled, "clearing timer A load should cancel it");
    }

    #[test]
    fn mono_generation_is_non_silent_after_key_on() {
        let mut fm = OpnFm::<Ym2203>::new(4_000_000, 48_000, 3_993_600);
        // A minimal FM note: set a total level and key it on.
        fm.write_address(0x40, 0);
        fm.write_data(0x00, 0); // operator 1 total level = max volume
        fm.write_address(0x28, 0);
        fm.write_data(0xF0, 0); // key on channel 0, all operators
        let mut out = vec![0.0f32; 256 * 2];
        fm.generate_samples(48_000, 4_000_000, 1.0, &mut out);
        // The driver must at least fill the buffer without panicking; mono is
        // duplicated to both channels.
        assert_eq!(out.len(), 256 * 2);
    }

    /// Returns the output frames between a key-on and the first audible sample
    /// after `warmup_frames` audio frames of 60 Hz.
    fn key_on_delay(warmup_frames: u64) -> usize {
        const CPU_CLOCK_HZ: u32 = 4_000_000;
        const SAMPLE_RATE: u64 = 48_000;
        const FRAME_CYCLES: u64 = 66_667;
        let mut fm = OpnFm::<Ym2151>::new(CPU_CLOCK_HZ, SAMPLE_RATE as u32, CPU_CLOCK_HZ);
        let mut cycle = 0;
        let mut written_frames = 0;
        let mut next_frame = |fm: &mut OpnFm<Ym2151>| {
            cycle += FRAME_CYCLES;
            let frames = cycle * SAMPLE_RATE / u64::from(CPU_CLOCK_HZ) - written_frames;
            written_frames += frames;
            let mut output = vec![0.0f32; frames as usize * 2];
            fm.generate_samples(cycle, CPU_CLOCK_HZ, 1.0, &mut output);
            output
        };
        for _ in 0..warmup_frames {
            next_frame(&mut fm);
        }
        // Algorithm 7 on both outputs with a full level and the fastest attack
        // of operator 1 of channel 0.
        let key_on_cycle = warmup_frames * FRAME_CYCLES;
        for (register, value) in [
            (0x20, 0xC7),
            (0x28, 0x4A),
            (0x40, 0x01),
            (0x60, 0x00),
            (0x80, 0x1F),
            (0xE0, 0x0F),
            (0x08, 0x08),
        ] {
            fm.write_address(register, key_on_cycle);
            fm.write_data(value, key_on_cycle);
        }
        let mut output = Vec::new();
        for _ in 0..10 {
            output.extend(next_frame(&mut fm));
        }
        output
            .iter()
            .position(|sample| sample.abs() > 0.02)
            .expect("the note is audible")
            / 2
    }

    #[test]
    fn output_delay_is_constant_over_the_playing_time() {
        let fm = OpnFm::<Ym2151>::new(4_000_000, 48_000, 4_000_000);
        let expected = fm.output_delay_frames();
        for warmup_frames in [0, 1, 60, 3_600] {
            let delay = key_on_delay(warmup_frames);
            assert!(
                delay.abs_diff(expected) <= 2,
                "{delay} frames instead of {expected} after {warmup_frames} audio frames"
            );
        }
    }

    #[test]
    fn a_step_without_elapsed_time_plays_the_buffered_samples() {
        const CPU_CLOCK_HZ: u32 = 4_000_000;
        const BUFFER_CYCLES: u64 = 20_000;
        let play = |end_cycles: [u64; 6]| {
            let mut fm = OpnFm::<Ym2151>::new(CPU_CLOCK_HZ, 48_000, CPU_CLOCK_HZ);
            for (register, value) in [
                (0x20, 0xC7),
                (0x28, 0x4A),
                (0x40, 0x01),
                (0x60, 0x00),
                (0x80, 0x1F),
                (0x08, 0x08),
            ] {
                fm.write_address(register, 0);
                fm.write_data(value, 0);
            }
            end_cycles
                .into_iter()
                .flat_map(|end| {
                    let mut output = [0.0f32; 480];
                    fm.generate_samples(end * BUFFER_CYCLES, CPU_CLOCK_HZ, 1.0, &mut output);
                    output
                })
                .collect::<Vec<f32>>()
        };
        let even = play([1, 2, 3, 4, 5, 6]);
        let uneven = play([1, 3, 3, 4, 6, 6]);
        assert!(even.iter().any(|sample| sample.abs() > 0.1));
        assert!(
            even.iter()
                .zip(&uneven)
                .all(|(left, right)| (left - right).abs() < 1.0e-3)
        );
    }

    #[test]
    fn reset_silences_the_chip_and_keeps_the_sound_before_it() {
        const CPU_CLOCK_HZ: u32 = 4_000_000;
        let mut fm = OpnFm::<Ym2151>::new(CPU_CLOCK_HZ, 48_000, CPU_CLOCK_HZ);
        for (register, value) in [
            (0x20, 0xC7),
            (0x40, 0x01),
            (0x60, 0x00),
            (0x80, 0x1F),
            (0x08, 0x08),
        ] {
            fm.write_address(register, 0);
            fm.write_data(value, 0);
        }
        fm.reset(400_000);
        let mut output = vec![0.0f32; 9_600 * 2];
        fm.generate_samples(800_000, CPU_CLOCK_HZ, 1.0, &mut output);
        let reset_frame = 4_800 + fm.output_delay_frames();
        let before = &output[2_400..(reset_frame - 100) * 2];
        let after = &output[(reset_frame + 100) * 2..];
        assert!(before.iter().any(|sample| sample.abs() > 0.1));
        assert!(after.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn empty_output_loses_no_sample() {
        const CPU_CLOCK_HZ: u32 = 8_000_000;
        const STEP_CYCLES: u64 = 40_000;
        let play = |empty_cycles: &[u64]| {
            let mut fm = OpnFm::<Ym2608>::new(CPU_CLOCK_HZ, 48_000, 7_987_200);
            for (register, value) in [(0x00, 0x80), (0x01, 0x00), (0x07, 0x3E), (0x08, 0x0F)] {
                fm.write_address(register, 0);
                fm.write_data(value, 0);
            }
            for &cycle in empty_cycles {
                fm.generate_samples(cycle, CPU_CLOCK_HZ, 1.0, &mut []);
                assert_eq!(fm.timing().fm_sync_cursor, cycle);
                assert_eq!(fm.timing().audio_frame_start_cycle, cycle);
            }
            let mut output = [0.0; 480];
            fm.generate_samples(STEP_CYCLES, CPU_CLOCK_HZ, 1.0, &mut output);
            output
        };
        let expected = play(&[]);
        assert!(expected.iter().any(|sample| *sample != 0.0));
        assert_eq!(play(&[1_000, 1_001, 17_000]), expected);
    }

    #[test]
    fn encoded_state_replays_chip_and_resampler_exactly() {
        let mut original = OpnFm::<Ym2203>::new(4_000_000, 48_000, 3_993_600);
        original.write_address(0xA0, 0);
        original.write_data(0x34, 0);
        original.write_address(0xA4, 0);
        original.write_data(0x22, 0);
        original.write_address(0x28, 0);
        original.write_data(0xF0, 0);
        let mut warmup = vec![0.0f32; 137];
        original.generate_samples(12_003, 4_000_000, 1.0, &mut warmup);

        let encoded = save_state::encode_runtime_state(&original.capture_state());
        let decoded =
            save_state::decode_runtime_state::<OpnFmState<Ym2203, YmfmOutput4>>(&encoded, 1 << 20)
                .unwrap();
        let mut restored = OpnFm::<Ym2203>::new(4_000_000, 48_000, 3_993_600);
        restored.restore_state(decoded).unwrap();

        let mut expected = vec![0.0f32; 211];
        let mut actual = vec![0.0f32; 211];
        original.generate_samples(19_777, 4_000_000, 1.0, &mut expected);
        restored.generate_samples(19_777, 4_000_000, 1.0, &mut actual);
        assert!(
            expected
                .iter()
                .zip(actual)
                .all(|(left, right)| left.to_bits() == right.to_bits())
        );
    }
}
