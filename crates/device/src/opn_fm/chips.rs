//! Chips of the FM driver.

use save_state::StateValidationError;
use step_synthesis::SampleFrame;
use ymfm_oxide::{
    SsgWrite, Y8950, Ym2151, Ym2203, Ym2413, Ym2608, Ym2608State, Ymf262, Ymf276, YmfmOutput1,
    YmfmOutput2, YmfmOutput4, YmfmTimerUpdate,
};

/// Full scale of the 16 bit chip samples.
const FULL_SCALE: f32 = 32_768.0;

/// Sum of the SSG channels with the level 1. The YM2203 and the YM2608 mix each channel with one
/// third of the weight of a mono FM sample. The three channels at their peak have the level 0.5.
pub(super) const SSG_FULL_SCALE: f32 = 3.0 * FULL_SCALE;

/// A YMFM chip driven by [`OpnFm`](super::OpnFm).
///
/// The hi-bank methods default to no-op / open-bus and are only meaningful on
/// chips with two register banks. The SSG methods default to a chip without an
/// SSG part.
pub trait OpnChip {
    /// Native output sample type produced by `generate`.
    type Native: Copy;

    /// Scaled output sample.
    type Frame: SampleFrame;

    /// Complete mutable chip state.
    type State: save_state::RuntimeState;

    /// Native sample without a sound.
    const SILENCE: Self::Native;

    /// Input clocks from the start of the chip to its first FM sample. This phase of the samples
    /// sets the length of the first timer B period after a load.
    const FIRST_SAMPLE_CLOCKS: u32;

    /// Creates a reset chip.
    fn create() -> Self;

    /// Captures complete mutable chip state.
    fn capture_state(&self) -> Self::State;

    /// Validates state against retained chip resources.
    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError>;

    /// Replaces mutable chip state after validation.
    fn replace_state(&mut self, state: Self::State);

    /// Returns the input clocks of one FM sample.
    fn sample_clocks(&self) -> u32;

    /// Sets the length of the key-on crossfade in FM samples. 0 turns it off.
    fn set_crossfade_samples(&mut self, samples: u16);

    /// Generates native samples into `out`.
    fn generate(&mut self, out: &mut [Self::Native]);

    /// Scales one native sample.
    fn scale(sample: Self::Native) -> Self::Frame;

    /// Returns the input clocks of one tick of the SSG part. Without an SSG part it returns `None`.
    fn ssg_tick_clocks(&self) -> Option<u32> {
        None
    }

    /// Returns and clears the last register write that changes the SSG part.
    fn take_ssg_write(&mut self) -> Option<SsgWrite> {
        None
    }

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
    type Native = YmfmOutput1;
    type Frame = f32;
    type State = Self;
    const SILENCE: Self::Native = YmfmOutput1 { data: [0] };
    const FIRST_SAMPLE_CLOCKS: u32 = 4;

    fn create() -> Self {
        let mut chip = Ym2203::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2203::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn sample_clocks(&self) -> u32 {
        Ym2203::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Ym2203::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2203::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        sample.data[0] as f32 / FULL_SCALE
    }

    fn ssg_tick_clocks(&self) -> Option<u32> {
        Some(Ym2203::ssg_tick_clocks(self))
    }

    fn take_ssg_write(&mut self) -> Option<SsgWrite> {
        Ym2203::take_ssg_write(self)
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
    type Native = YmfmOutput2;
    type Frame = [f32; 2];
    type State = Ym2608State;
    const SILENCE: Self::Native = YmfmOutput2 { data: [0; 2] };
    const FIRST_SAMPLE_CLOCKS: u32 = 8;

    fn create() -> Self {
        let mut chip = Ym2608::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2608::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        let mut probe = self.clone();
        probe.restore_state(state.clone())
    }

    fn replace_state(&mut self, state: Self::State) {
        self.restore_state(state)
            .expect("validated YM2608 state must restore");
    }

    fn sample_clocks(&self) -> u32 {
        Ym2608::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Ym2608::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2608::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        // The stereo output of the chip has half of the level of the mono output of a YM2203.
        sample.data.map(|value| 2.0 * value as f32 / FULL_SCALE)
    }

    fn ssg_tick_clocks(&self) -> Option<u32> {
        Some(Ym2608::ssg_tick_clocks(self))
    }

    fn take_ssg_write(&mut self) -> Option<SsgWrite> {
        Ym2608::take_ssg_write(self)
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
    type Frame = [f32; 2];
    type State = Self;
    const SILENCE: Self::Native = YmfmOutput2 { data: [0; 2] };
    const FIRST_SAMPLE_CLOCKS: u32 = 144;

    fn create() -> Self {
        let mut chip = Ymf276::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ymf276::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn sample_clocks(&self) -> u32 {
        Ymf276::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Ymf276::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ymf276::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        sample.data.map(|value| value as f32 / FULL_SCALE)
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
    type Frame = [f32; 2];
    type State = Self;
    const SILENCE: Self::Native = YmfmOutput2 { data: [0; 2] };
    const FIRST_SAMPLE_CLOCKS: u32 = 64;

    fn create() -> Self {
        let mut chip = Ym2151::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2151::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn sample_clocks(&self) -> u32 {
        Ym2151::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Ym2151::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2151::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        sample.data.map(|value| value as f32 / FULL_SCALE)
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
    type Frame = f32;
    type State = Self;
    const SILENCE: Self::Native = YmfmOutput2 { data: [0; 2] };
    const FIRST_SAMPLE_CLOCKS: u32 = 72;

    fn create() -> Self {
        let mut chip = Ym2413::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ym2413::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn sample_clocks(&self) -> u32 {
        Ym2413::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Ym2413::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ym2413::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        /// Full scale of the nine-bit DAC output. The melody and the rhythm share the DAC.
        const OPLL_FULL_SCALE: f32 = 8_192.0;
        (sample.data[0] + sample.data[1]) as f32 / OPLL_FULL_SCALE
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
    type Frame = f32;
    type State = Self;
    const SILENCE: Self::Native = YmfmOutput1 { data: [0] };
    const FIRST_SAMPLE_CLOCKS: u32 = 72;

    fn create() -> Self {
        let mut chip = Y8950::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Y8950::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn sample_clocks(&self) -> u32 {
        Y8950::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Y8950::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Y8950::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        sample.data[0] as f32 / FULL_SCALE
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

impl OpnChip for Ymf262 {
    type Native = YmfmOutput4;
    type Frame = [f32; 2];
    type State = Self;
    const SILENCE: Self::Native = YmfmOutput4 { data: [0; 4] };
    const FIRST_SAMPLE_CLOCKS: u32 = 288;

    fn create() -> Self {
        let mut chip = Ymf262::new();
        chip.reset();
        chip
    }

    fn capture_state(&self) -> Self::State {
        Ymf262::capture_state(self)
    }

    fn validate_state(&self, state: &Self::State) -> Result<(), StateValidationError> {
        save_state::ValidateState::validate_state(state, &())
    }

    fn replace_state(&mut self, state: Self::State) {
        *self = state;
    }

    fn sample_clocks(&self) -> u32 {
        Ymf262::sample_clocks(self)
    }

    fn set_crossfade_samples(&mut self, samples: u16) {
        Ymf262::set_crossfade_samples(self, samples);
    }

    fn generate(&mut self, out: &mut [Self::Native]) {
        Ymf262::generate(self, out);
    }

    fn scale(sample: Self::Native) -> Self::Frame {
        // The boards add the third output to the left side and the fourth output to the right side.
        let [first, second, third, fourth] = sample.data;
        [first + third, second + fourth].map(|value| value as f32 / FULL_SCALE)
    }

    fn read_status(&mut self, _busy: bool) -> u8 {
        Ymf262::read_status(self)
    }

    fn read_data(&mut self) -> u8 {
        0xFF
    }

    fn write_address(&mut self, value: u8) -> u32 {
        Ymf262::write_address(self, value)
    }

    fn write_data(&mut self, value: u8) -> u32 {
        Ymf262::write_data(self, value)
    }

    fn write_address_hi(&mut self, value: u8) -> u32 {
        Ymf262::write_address_hi(self, value)
    }

    fn timer_expired(&mut self, timer_id: u32) {
        Ymf262::timer_expired(self, timer_id);
    }

    fn take_timer_update(&mut self, timer_id: u8) -> Option<YmfmTimerUpdate> {
        Ymf262::take_timer_update(self, timer_id)
    }

    fn take_irq_update(&mut self) -> Option<bool> {
        Ymf262::take_irq_update(self)
    }
}

#[cfg(test)]
mod tests {
    use ymfm_oxide::{SSG_CHANNEL_PEAK, SSG_CHANNELS};

    use super::*;

    #[test]
    fn chips_have_their_scales() {
        let mono = |value| YmfmOutput1 { data: [value] };
        let stereo = |left, right| YmfmOutput2 {
            data: [left, right],
        };
        assert_eq!(Ym2203::scale(mono(8_192)), 0.25);
        assert_eq!(Ym2608::scale(stereo(8_192, -4_096)), [0.5, -0.25]);
        assert_eq!(Ymf276::scale(stereo(8_192, -4_096)), [0.25, -0.125]);
        assert_eq!(Ym2151::scale(stereo(8_192, -4_096)), [0.25, -0.125]);
        assert_eq!(Ym2413::scale(stereo(1_024, 512)), 0.1875);
        assert_eq!(Y8950::scale(mono(8_192)), 0.25);
        let quad = YmfmOutput4 {
            data: [8_192, -4_096, 4_096, -2_048],
        };
        assert_eq!(Ymf262::scale(quad), [0.375, -0.1875]);
        // Three SSG channels at their peak have half of the level of a full scale FM sample.
        let peak = (SSG_CHANNELS as i32 * SSG_CHANNEL_PEAK) as f32;
        assert!((peak / SSG_FULL_SCALE - 0.5).abs() < 1e-4);
    }

    #[test]
    fn only_the_opn_chips_with_an_ssg_part_report_its_ticks() {
        assert_eq!(OpnChip::ssg_tick_clocks(&Ym2203::create()), Some(16));
        assert_eq!(OpnChip::ssg_tick_clocks(&Ym2608::create()), Some(32));
        assert_eq!(OpnChip::ssg_tick_clocks(&Ymf276::create()), None);
        assert_eq!(OpnChip::ssg_tick_clocks(&Ym2151::create()), None);
        assert_eq!(OpnChip::ssg_tick_clocks(&Ym2413::create()), None);
        assert_eq!(OpnChip::ssg_tick_clocks(&Y8950::create()), None);
        assert_eq!(OpnChip::ssg_tick_clocks(&Ymf262::create()), None);
    }
}
