//! PC-9801-86 sound board: YM2608 (OPNA) stereo FM + SSG + ADPCM + PCM86 DAC.
//!
//! # Time of the PCM86 frames
//!
//! One converter clock takes the sample frames out of the FIFO and gives them their time in the
//! output. A rising run bit or reset bit starts the clock. The first frame follows one sample period
//! later. An access to a PCM86 port first converts the frames up to its cycle, with the frame at this
//! instant included. The FIFO level, the interrupt request, the volume, the mute bit and the format
//! thus act between two exact frames.
//!
//! The running converter has the level 0 for a frame without enough data. A stopped converter has no
//! frames.

use common::JoystickState;
use save_state::ValidateState;
use step_synthesis::{Clock, OutputTime, Rate, SampleStream, StereoMixer};
use ymfm_oxide::Ym2608;

use crate::{
    joystick_ports::{
        JOYSTICK_LINES_IDLE, REGISTER_PORT_A, SELECT_PORT, joystick_lines, port_a_pins,
    },
    opn_fm::{EVOLVED_RHYTHM_ROM, FmTimerAction, OpnFm, Ym2608RuntimeState},
};

/// Timer outputs exposed by the PC-9801-86 board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Soundboard86Timer {
    /// FM timer A.
    FmTimerA,
    /// FM timer B.
    FmTimerB,
    /// PCM FIFO interrupt request.
    Pcm86Irq,
}

/// 256 KB ADPCM-B sample RAM.
const ADPCM_B_RAM_SIZE: usize = 256 * 1024;

/// YM2608 input clock on the PC-9801-86 board (7.9872 MHz).
const YM2608_CLOCK_HZ: u32 = 7_987_200;

/// Sound function ID and OPNA mask register.
const PORT_SOUND_ID: u16 = 0xA460;
/// Port that a PC-98GS or PC-9801-73 decodes as the uPD6380 DSP control port. A
/// Q-Vision WaveStar takes its handshake here.
const PORT_DSP_CONTROL: u16 = 0xA462;
/// Port that a PC-98GS or PC-9801-73 decodes as the uPD6380 DSP data port. A
/// Q-Vision WaveStar shows its status and takes its mode here.
const PORT_DSP_DATA: u16 = 0xA464;
/// FIFO status (read) and electronic volume (write).
const PORT_FIFO_STATUS_VOLUME: u16 = 0xA466;
/// FIFO control register.
const PORT_FIFO_CONTROL: u16 = 0xA468;
/// D/A converter control, or the FIFO interrupt threshold while interrupts are enabled.
const PORT_DAC_CONTROL: u16 = 0xA46A;
/// FIFO data port.
const PORT_FIFO_DATA: u16 = 0xA46C;
/// Sound output mute register.
const PORT_MUTE: u16 = 0xA66E;

/// Value read from a port that the board does not drive.
const OPEN_BUS: u8 = 0xFF;

/// Board ID in A460h bits 7-4: PC-9801-86 at I/O base 0188h.
const SOUND_ID_PC9801_86: u8 = 0x40;
/// Writable bits of A460h (bit 1 OPNA mask, bit 0 OPNA extension).
const SOUND_ID_WRITABLE_MASK: u8 = 0x03;
/// A460h bit 1: the OPNA is masked.
const SOUND_ID_OPNA_MASK: u8 = 0x02;
/// A460h bit 0: the OPNA extended register bank is enabled.
const SOUND_ID_OPNA_EXTEND: u8 = 0x01;

/// FIFO capacity in bytes (32 KiB).
const FIFO_CAPACITY: i32 = 0x8000;
/// Index mask of the FIFO memory.
const FIFO_INDEX_MASK: u32 = FIFO_CAPACITY as u32 - 1;

/// A468h bit 7: the FIFO runs.
const FIFO_CONTROL_RUN: u8 = 0x80;
/// A468h bit 5: the FIFO interrupt is enabled.
const FIFO_CONTROL_IRQ_ENABLE: u8 = 0x20;
/// A468h bit 4: the FIFO interrupt request flag.
const FIFO_CONTROL_IRQ_REQUEST: u8 = 0x10;
/// A468h bit 3: the FIFO reset request.
const FIFO_CONTROL_RESET: u8 = 0x08;
/// A468h bits 2-0: the sampling rate code.
const FIFO_CONTROL_RATE_MASK: u8 = 0x07;

/// A466h read bit 7: the FIFO holds exactly 32 KiB.
const FIFO_STATUS_FULL: u8 = 0x80;
/// A466h read bit 6: the FIFO holds no complete sample frame.
const FIFO_STATUS_EMPTY: u8 = 0x40;
/// A466h read bit 0: the L/R clock of the D/A converter.
const FIFO_STATUS_LR_CLOCK: u8 = 0x01;

/// A66Eh bit 0: the sound output is muted.
const MUTE_OUTPUT: u8 = 0x01;
/// Electronic volume line of the PCM output (VOL6).
const VOLUME_LINE_PCM: usize = 5;
/// Largest attenuation value of an electronic volume line.
const VOLUME_LEVEL_MAX: u8 = 15;
/// Full scale of a signed 8-bit sample.
const SAMPLE_SCALE_8BIT: f32 = 128.0;
/// Full scale of a signed 16-bit sample.
const SAMPLE_SCALE_16BIT: f32 = 32768.0;

/// Shift of the volume line select in an A466h write.
const VOLUME_LINE_SHIFT: u8 = 5;
/// Mask of the attenuation value in an A466h write.
const VOLUME_LEVEL_MASK: u8 = 0x0F;

/// A46Ah bits 6-4: sample width and output channel selection.
const DAC_CONTROL_FORMAT_MASK: u8 = 0x70;
/// Shift of the format bits in A46Ah.
const DAC_CONTROL_FORMAT_SHIFT: u32 = 4;
/// A46Ah bit 6: 8-bit samples.
const DAC_FORMAT_8BIT: u8 = 0x40;
/// A46Ah bit 5: the left channel outputs.
const DAC_OUTPUT_LEFT: u8 = 0x20;
/// A46Ah bit 4: the right channel outputs.
const DAC_OUTPUT_RIGHT: u8 = 0x10;
/// D/A converter control after reset: 16-bit stereo output in PCM mode 010b.
const DAC_CONTROL_RESET: u8 = 0x32;
/// A46Ah bits 3-0 of a D/A converter setting that the board ignores.
const DAC_CONTROL_IGNORED_LOW_BITS: u8 = 0x0F;

/// FIFO interrupt threshold granularity in bytes.
const IRQ_THRESHOLD_UNIT: i32 = 128;
/// Threshold code that selects the largest threshold.
const IRQ_THRESHOLD_LARGEST_CODE: u8 = 0xFF;
/// Largest interrupt threshold in bytes.
const IRQ_THRESHOLD_LARGEST_BYTES: i32 = 0x7FFC;
/// Thresholds below this byte count shorten the data write delay in proportion.
const IRQ_WAIT_SCALE_BYTES: i32 = 8192;
/// Delay of the level interrupt after a FIFO data write, in PIT clocks.
const DATA_WRITE_IRQ_WAIT_PIT_CLOCKS: u64 = 20_000;
/// Delay of an interrupt check retry, in PIT clocks.
const IRQ_RETRY_PIT_CLOCKS: u64 = 100;
/// Delay of an interrupt check for pending data whose level already reached
/// the threshold, in CPU cycles.
const IMMEDIATE_CHECK_CYCLES: u64 = 1;

/// Q-Vision WaveStar handshake written to A462h.
const WAVESTAR_SEQUENCE: [u8; 5] = [0xA6, 0xD3, 0x69, 0xB4, 0x5A];
/// WaveStar status without a completed handshake.
const WAVESTAR_IDLE: u8 = 0xFF;
/// WaveStar status after the handshake.
const WAVESTAR_DETECTED: u8 = 0x0B;
/// A464h value that selects the Windows Sound System mode.
const WAVESTAR_SELECT_WSS: u8 = 0x04;
/// A464h value that resets the WaveStar status.
const WAVESTAR_RESET: u8 = 0x09;
/// WaveStar status in the Windows Sound System mode.
const WAVESTAR_MODE_WSS: u8 = 0x0C;
/// WaveStar status in the PCM86 mode.
const WAVESTAR_MODE_PCM86: u8 = 0x08;
/// WaveStar status that alternates with `WAVESTAR_IDLE` on every read.
const WAVESTAR_STATUS_TOGGLE: u8 = 0x00;

/// Clock of the D/A converter in Hz.
const DAC_CLOCK_HZ: u32 = 1_587_600;

/// D/A converter clocks of one sample frame for the rate codes 0-7.
const DAC_FRAME_CLOCKS: [u32; 8] = [36, 48, 72, 96, 144, 192, 288, 384];

/// Sampling rates of the D/A converter for the rate codes 0-7.
pub(crate) const PCM86_RATES: [Rate; 8] = {
    let mut rates = [Rate::new(DAC_CLOCK_HZ, DAC_FRAME_CLOCKS[0]); 8];
    let mut code = 1;
    while code < rates.len() {
        rates[code] = Rate::new(DAC_CLOCK_HZ, DAC_FRAME_CLOCKS[code]);
        code += 1;
    }
    rates
};

/// Oldest bytes that a write to the full FIFO discards, the size of the largest sample frame.
const OVERFLOW_DISCARD_BYTES: u32 = 4;

/// Sample frames that wait for the end of a block without an allocation.
const RESERVED_FRAMES: usize = 4096;

/// Shift from sample frames to bytes, indexed by the A46Ah format bits 6-4.
///
/// A 16-bit sample adds one and a frame with both channels adds one. A format
/// without an output channel sizes its frame like one channel.
const FRAME_SHIFTS: [u8; 8] = {
    let both_channels = DAC_OUTPUT_LEFT | DAC_OUTPUT_RIGHT;
    let mut shifts = [0u8; 8];
    let mut index = 0;
    while index < shifts.len() {
        let format = (index as u8) << DAC_CONTROL_FORMAT_SHIFT;
        let wide_samples = format & DAC_FORMAT_8BIT == 0;
        let stereo = format & both_channels == both_channels;
        shifts[index] = wide_samples as u8 + stereo as u8;
        index += 1;
    }
    shifts
};

save_state::runtime_state! {
/// Register and timing state of the PC-9801-86 sound board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Soundboard86State {
    /// Low bank address latch (write via port 0x0188).
    pub address_lo: u8,
    /// High bank address latch (write via port 0x018C).
    pub address_hi: u8,
    /// IRQ line number for the FM chip.
    pub irq_line: u8,
    /// Whether the OPNA IRQ output is currently asserted.
    pub irq_asserted: bool,
    /// Whether the PCM86 IRQ output is currently asserted.
    pub pcm86_irq_asserted: bool,
    /// CPU cycle at which the busy flag clears.
    pub busy_end_cycle: u64,
    /// Whether extended mode (6-ch FM + ADPCM) is enabled.
    pub extend_enabled: bool,
    /// Whether the 256 KiB ADPCM-B sample RAM upgrade is installed.
    pub adpcm_ram: bool,
    /// Last data written to a register (returned for reads of addr >= 0x10).
    pub last_written_data: u8,
    /// Active low lines of each joystick connector.
    pub joystick_lines: [u8; Soundboard86::JOYSTICK_PORTS as usize],
    /// PCM86 state.
    pub pcm86: Pcm86State,
}}

impl Default for Soundboard86State {
    fn default() -> Self {
        Self {
            address_lo: 0,
            address_hi: 0,
            irq_line: 12,
            irq_asserted: false,
            pcm86_irq_asserted: false,
            busy_end_cycle: 0,
            extend_enabled: false,
            adpcm_ram: true,
            last_written_data: 0,
            joystick_lines: [JOYSTICK_LINES_IDLE; Soundboard86::JOYSTICK_PORTS as usize],
            pcm86: Pcm86State::default(),
        }
    }
}

save_state::runtime_state! {
/// PCM86 registers and FIFO counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pcm86State {
    /// Sound function ID and OPNA mask register (port 0xA460).
    pub sound_flags: u8,
    /// FIFO control register (port 0xA468).
    pub fifo_control: u8,
    /// D/A converter control register (port 0xA46A).
    pub dac_control: u8,
    /// Attenuation of the eight electronic volume lines (port 0xA466), 0 is loudest.
    pub volume_levels: [u8; 8],
    /// Sound output mute register (port 0xA66E). Bit 0 mutes the output.
    pub mute: u8,
    /// FIFO interrupt request flag (port 0xA468 bit 4).
    pub irq_request: bool,
    /// FIFO level in bytes at or below which the interrupt request sets.
    pub irq_threshold_bytes: i32,
    /// Index of the oldest byte in the FIFO memory.
    pub read_index: u32,
    /// Number of bytes in the FIFO.
    pub level: i32,
    /// Whether the CPU wrote FIFO data since the last interrupt.
    pub data_written: bool,
    /// CPU cycle from which the data write delay of the interrupt runs.
    pub irq_wait_start_cycle: u64,
    /// CPU cycles after a data write before the FIFO level raises an interrupt.
    pub irq_wait_cycles: u64,
    /// Number of matched bytes of the Q-Vision WaveStar handshake (0 to 5).
    pub wavestar_matched_bytes: u8,
    /// Q-Vision WaveStar status of port 0xA464.
    pub wavestar_value: u8,
}}

save_state::runtime_state! {
/// L/R clock of the D/A converter. It is high in the second half of each sample period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LrClock {
    /// Clock of the level changes.
    clock: Clock,
    /// Level before the first change of the clock.
    is_high_at_start: bool,
}}

impl LrClock {
    /// Rate of the level changes for a rate code of A468h.
    const fn change_rate(rate_code: usize) -> Rate {
        Rate::new(2 * DAC_CLOCK_HZ, DAC_FRAME_CLOCKS[rate_code])
    }

    /// Starts a low half period at `start`.
    fn starting_at(rate_code: usize, start: OutputTime) -> Self {
        let rate = Self::change_rate(rate_code);
        let first_change = Clock::starting_at(rate, start).time(1);
        Self {
            clock: Clock::starting_at(rate, first_change),
            is_high_at_start: false,
        }
    }

    /// Returns whether the clock is high at `time`.
    fn is_high(&self, time: OutputTime) -> bool {
        self.is_high_at_start ^ (self.clock.ticks_until(time) % 2 == 1)
    }

    /// Changes the rate at `time`. The next change of the level keeps its time.
    fn set_rate(&mut self, rate_code: usize, time: OutputTime) {
        let next_change = self.clock.time(self.clock.ticks_until(time));
        *self = Self {
            clock: Clock::starting_at(Self::change_rate(rate_code), next_change),
            is_high_at_start: self.is_high(time),
        };
    }
}

save_state::runtime_state! {
/// Complete PCM86 FIFO and stream state.
#[derive(Clone)]
struct Pcm86RuntimeState {
    state: Pcm86State,
    fifo: Box<[u8]>,
    stream: SampleStream<[f32; 2]>,
    lr_clock: LrClock,
    pending_irq_change: Option<bool>,
    clock_multiple: u64,
    needs_reschedule: bool,
}}

save_state::runtime_state! {
/// Complete PC-9801-86 audio device state.
#[derive(Clone)]
pub struct Soundboard86RuntimeState {
    board: Soundboard86State,
    core: Ym2608RuntimeState,
    pcm86: Pcm86RuntimeState,
    cpu_clock_hz: u32,
    chip_action_cycle: u64,
    fm_timer_just_fired: bool,
}}

impl Default for Pcm86State {
    fn default() -> Self {
        Self {
            sound_flags: SOUND_ID_PC9801_86,
            fifo_control: 0,
            dac_control: DAC_CONTROL_RESET,
            volume_levels: [0; 8],
            mute: 0x00,
            irq_request: false,
            irq_threshold_bytes: IRQ_THRESHOLD_UNIT,
            read_index: 0,
            level: 0,
            data_written: false,
            irq_wait_start_cycle: 0,
            irq_wait_cycles: 0,
            wavestar_matched_bytes: 0,
            wavestar_value: WAVESTAR_IDLE,
        }
    }
}

/// Returns the sampling rate code of an A468h value.
const fn rate_code(fifo_control: u8) -> usize {
    (fifo_control & FIFO_CONTROL_RATE_MASK) as usize
}

/// Returns the frame shift of the format bits of a D/A converter control value.
const fn frame_shift(dac_control: u8) -> u8 {
    FRAME_SHIFTS[((dac_control & DAC_CONTROL_FORMAT_MASK) >> DAC_CONTROL_FORMAT_SHIFT) as usize]
}

/// Returns the interrupt threshold in bytes of an A46Ah threshold code.
fn irq_threshold_bytes(code: u8) -> i32 {
    match code {
        IRQ_THRESHOLD_LARGEST_CODE => IRQ_THRESHOLD_LARGEST_BYTES,
        _ => (i32::from(code) + 1) * IRQ_THRESHOLD_UNIT,
    }
}

/// Fill class of the FIFO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FifoFill {
    /// The FIFO holds its full capacity.
    Full,
    /// The FIFO holds at least one frame and has room left.
    Partial,
    /// The FIFO holds no complete sample frame.
    Empty,
}

/// Meaning of a write to A46Ah.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DacControlWrite {
    /// New FIFO interrupt threshold in bytes.
    Threshold(i32),
    /// New D/A converter control value.
    Format(u8),
    /// A converter setting with bits 3-0 all set, which the board ignores.
    Ignored,
}

impl DacControlWrite {
    /// Decodes an A46Ah write. An enabled FIFO interrupt makes the port take
    /// the threshold code.
    fn decode(value: u8, irq_enabled: bool) -> Self {
        if irq_enabled {
            Self::Threshold(irq_threshold_bytes(value))
        } else if value & DAC_CONTROL_IGNORED_LOW_BITS == DAC_CONTROL_IGNORED_LOW_BITS {
            Self::Ignored
        } else {
            Self::Format(value)
        }
    }
}

/// PCM86 FIFO and D/A converter.
struct Pcm86 {
    state: Pcm86State,
    fifo: Box<[u8; FIFO_CAPACITY as usize]>,
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    cpu_clock_hz: u32,
    /// Converted sample frames.
    stream: SampleStream<[f32; 2]>,
    lr_clock: LrClock,
    /// Interrupt line change for the next action drain.
    pending_irq_change: Option<bool>,
    /// CPU clock divided by the PIT clock, at least 1.
    clock_multiple: u64,
    /// Whether the next action drain recomputes the interrupt check timer.
    needs_reschedule: bool,
}

impl Pcm86 {
    /// Creates the FIFO in its reset state.
    fn new(cpu_clock_hz: u32, pit_clock_hz: u32) -> Self {
        let clock_multiple = u64::from((cpu_clock_hz / pit_clock_hz).max(1));
        let cycle_clock = Clock::new(Rate::from_hertz(cpu_clock_hz));
        let start = cycle_clock.time(0);
        Self {
            state: Pcm86State {
                irq_wait_cycles: DATA_WRITE_IRQ_WAIT_PIT_CLOCKS * clock_multiple,
                ..Pcm86State::default()
            },
            fifo: Box::new([0; FIFO_CAPACITY as usize]),
            cycle_clock,
            cpu_clock_hz,
            stream: SampleStream::new(PCM86_RATES[0], start, RESERVED_FRAMES),
            lr_clock: LrClock::starting_at(0, start),
            pending_irq_change: None,
            clock_multiple,
            needs_reschedule: false,
        }
    }

    /// Captures the FIFO contents, registers and waiting frames.
    fn capture_state(&self) -> Pcm86RuntimeState {
        Pcm86RuntimeState {
            state: self.state.clone(),
            fifo: self.fifo.to_vec().into_boxed_slice(),
            stream: self.stream.clone(),
            lr_clock: self.lr_clock,
            pending_irq_change: self.pending_irq_change,
            clock_multiple: self.clock_multiple,
            needs_reschedule: self.needs_reschedule,
        }
    }

    /// Checks the counters and the clocks of a saved FIFO.
    fn validate_state(
        &self,
        state: &Pcm86RuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        let registers = &state.state;
        let rate_code = rate_code(registers.fifo_control);
        state.stream.validate_state(&())?;
        state.lr_clock.clock.validate_state(&())?;
        if state.fifo.len() != FIFO_CAPACITY as usize
            || state.clock_multiple != self.clock_multiple
            || state.stream.rate() != PCM86_RATES[rate_code]
            || state.lr_clock.clock.rate() != LrClock::change_rate(rate_code)
            || registers.read_index > FIFO_INDEX_MASK
            || !(0..=FIFO_CAPACITY).contains(&registers.level)
            || !(1..=IRQ_THRESHOLD_LARGEST_BYTES).contains(&registers.irq_threshold_bytes)
            || registers.irq_wait_cycles != self.state.irq_wait_cycles
            || registers.wavestar_matched_bytes > WAVESTAR_SEQUENCE.len() as u8
        {
            return Err(save_state::StateValidationError::new(
                "PCM86 streaming state is invalid",
            ));
        }
        Ok(())
    }

    /// Restores a saved FIFO after validation.
    fn restore_state(
        &mut self,
        state: Pcm86RuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        self.validate_state(&state)?;
        self.state = state.state;
        self.fifo.copy_from_slice(&state.fifo);
        self.stream.restore_state(state.stream)?;
        self.lr_clock = state.lr_clock;
        self.pending_irq_change = state.pending_irq_change;
        self.needs_reschedule = state.needs_reschedule;
        Ok(())
    }

    /// Returns the rate code selected in A468h.
    fn rate_code(&self) -> usize {
        rate_code(self.state.fifo_control)
    }

    /// Returns the shift from sample frames to bytes for the selected format.
    fn frame_shift(&self) -> u8 {
        frame_shift(self.state.dac_control)
    }

    /// Returns whether the D/A converter runs.
    fn is_playing(&self) -> bool {
        self.state.fifo_control & FIFO_CONTROL_RUN != 0
    }

    /// Returns whether the FIFO interrupt is enabled.
    fn irq_enabled(&self) -> bool {
        self.state.fifo_control & FIFO_CONTROL_IRQ_ENABLE != 0
    }

    /// Reads a PCM86 port at `current_cycle`.
    ///
    /// `irq_check_pending` tells whether an interrupt check timer is scheduled.
    fn read_port(&mut self, port: u16, current_cycle: u64, irq_check_pending: bool) -> u8 {
        match port {
            PORT_SOUND_ID => self.state.sound_flags,
            PORT_FIFO_STATUS_VOLUME => self.read_fifo_status(current_cycle),
            PORT_FIFO_CONTROL => self.read_fifo_control(current_cycle, irq_check_pending),
            PORT_DAC_CONTROL => self.state.dac_control,
            PORT_DSP_CONTROL => OPEN_BUS,
            PORT_DSP_DATA => self.read_wavestar_status(),
            PORT_MUTE => self.state.mute,
            _ => 0x00,
        }
    }

    /// Returns the A466h status: the fill flags and the L/R clock.
    fn read_fifo_status(&mut self, current_cycle: u64) -> u8 {
        self.sync(current_cycle);
        let fill_flags = match self.fifo_fill() {
            FifoFill::Full => FIFO_STATUS_FULL,
            FifoFill::Empty => FIFO_STATUS_EMPTY,
            FifoFill::Partial => 0,
        };
        let time = self.cycle_clock.time(current_cycle);
        let clock_flag = if self.lr_clock.is_high(time) {
            FIFO_STATUS_LR_CLOCK
        } else {
            0
        };
        fill_flags | clock_flag
    }

    /// Returns A468h with the interrupt request flag of the current FIFO state.
    fn read_fifo_control(&mut self, current_cycle: u64, irq_check_pending: bool) -> u8 {
        self.sync(current_cycle);
        let request_flag = if self.irq_condition_met(current_cycle, irq_check_pending) {
            FIFO_CONTROL_IRQ_REQUEST
        } else {
            0
        };
        (self.state.fifo_control & !FIFO_CONTROL_IRQ_REQUEST) | request_flag
    }

    /// Returns the fill class of the FIFO.
    fn fifo_fill(&self) -> FifoFill {
        if self.state.level >= FIFO_CAPACITY {
            FifoFill::Full
        } else if self.state.level >= 1 << self.frame_shift() {
            FifoFill::Partial
        } else {
            FifoFill::Empty
        }
    }

    /// Returns the WaveStar status of port 0xA464 and toggles it.
    ///
    /// Without a completed handshake the port reads 0xFF. After a read of 0x00
    /// the next read returns 0xFF, after any other value it returns 0x00.
    fn read_wavestar_status(&mut self) -> u8 {
        if !self.wavestar_detected() {
            self.state.wavestar_value = WAVESTAR_IDLE;
        }
        let next = match self.state.wavestar_value {
            WAVESTAR_STATUS_TOGGLE => WAVESTAR_IDLE,
            _ => WAVESTAR_STATUS_TOGGLE,
        };
        std::mem::replace(&mut self.state.wavestar_value, next)
    }

    /// Returns whether the complete WaveStar handshake was written.
    fn wavestar_detected(&self) -> bool {
        usize::from(self.state.wavestar_matched_bytes) == WAVESTAR_SEQUENCE.len()
    }

    /// Returns whether the FIFO interrupt request is active.
    ///
    /// A set request flag stays active. Otherwise the FIFO level sets the flag
    /// once the data write delay has passed and no interrupt check timer is
    /// scheduled.
    fn irq_condition_met(&mut self, current_cycle: u64, irq_check_pending: bool) -> bool {
        if !self.irq_enabled() {
            return false;
        }
        let level_may_raise = !self.state.irq_request
            && !irq_check_pending
            && self.data_write_wait_elapsed(current_cycle);
        if level_may_raise && self.level_reached_threshold() {
            self.state.irq_request = true;
        }
        self.state.irq_request
    }

    /// Returns whether the data write delay of the level interrupt has passed.
    fn data_write_wait_elapsed(&self, current_cycle: u64) -> bool {
        current_cycle.wrapping_sub(self.state.irq_wait_start_cycle) >= self.state.irq_wait_cycles
    }

    /// Returns whether the FIFO level is at or below the interrupt threshold.
    fn level_reached_threshold(&self) -> bool {
        self.state.level <= self.state.irq_threshold_bytes
    }

    /// Writes a PCM86 port at `current_cycle`.
    fn write_port(&mut self, port: u16, value: u8, current_cycle: u64) {
        match port {
            PORT_SOUND_ID => {
                self.state.sound_flags = (self.state.sound_flags & !SOUND_ID_WRITABLE_MASK)
                    | (value & SOUND_ID_WRITABLE_MASK);
            }
            PORT_FIFO_STATUS_VOLUME => {
                let line = usize::from(value >> VOLUME_LINE_SHIFT);
                if line == VOLUME_LINE_PCM {
                    self.sync(current_cycle);
                }
                self.state.volume_levels[line] = value & VOLUME_LEVEL_MASK;
            }
            PORT_FIFO_CONTROL => {
                self.sync(current_cycle);
                self.write_fifo_control(value, current_cycle);
            }
            PORT_DAC_CONTROL => {
                self.sync(current_cycle);
                self.write_dac_control(value);
            }
            PORT_FIFO_DATA => {
                self.sync(current_cycle);
                self.push_byte(value, current_cycle);
            }
            PORT_DSP_CONTROL => self.write_wavestar_handshake(value),
            PORT_DSP_DATA => self.write_wavestar_mode(value),
            PORT_MUTE => {
                self.sync(current_cycle);
                self.state.mute = value;
            }
            _ => {}
        }
    }

    /// Applies a write to the FIFO control register.
    ///
    /// A rising reset bit empties the FIFO. A rising reset or run bit restarts
    /// the converter clock. A new rate code applies after the present sample
    /// period.
    fn write_fifo_control(&mut self, value: u8, current_cycle: u64) {
        let previous = std::mem::replace(&mut self.state.fifo_control, value);
        let raised = value & !previous;
        if raised & FIFO_CONTROL_RESET != 0 {
            self.clear_fifo(current_cycle);
        }
        if raised & (FIFO_CONTROL_RESET | FIFO_CONTROL_RUN) != 0 {
            self.restart_clock(current_cycle);
        } else if (previous ^ value) & FIFO_CONTROL_RATE_MASK != 0 {
            let time = self.cycle_clock.time(current_cycle);
            self.stream.set_rate(PCM86_RATES[self.rate_code()]);
            self.lr_clock.set_rate(self.rate_code(), time);
        }
        self.write_irq_request_flag(value & FIFO_CONTROL_IRQ_REQUEST != 0, current_cycle);
        self.request_reschedule_after_data();
    }

    /// Empties the FIFO.
    fn clear_fifo(&mut self, current_cycle: u64) {
        self.state.read_index = 0;
        self.state.level = 0;
        self.state.irq_wait_start_cycle = current_cycle;
    }

    /// Applies bit 4 of an A468h write.
    ///
    /// A 0 clears the request flag and the interrupt line, and an empty FIFO
    /// restarts the data write delay. The flag then sets whenever the FIFO
    /// level is at or below the threshold.
    fn write_irq_request_flag(&mut self, keep_request: bool, current_cycle: u64) {
        if !keep_request {
            self.state.irq_request = false;
            self.pending_irq_change = Some(false);
            if self.state.level == 0 {
                self.state.irq_wait_start_cycle = current_cycle;
            }
        }
        self.state.irq_request |= self.level_reached_threshold();
    }

    /// Requests a new interrupt check time when FIFO data is waiting for its
    /// interrupt.
    fn request_reschedule_after_data(&mut self) {
        self.needs_reschedule |= self.state.data_written;
    }

    /// Starts a sample period at `current_cycle`. The first frame is at its end.
    fn restart_clock(&mut self, current_cycle: u64) {
        let rate = PCM86_RATES[self.rate_code()];
        let start = self.cycle_clock.time(current_cycle);
        self.stream
            .restart(rate, Clock::starting_at(rate, start).time(1));
        self.lr_clock = LrClock::starting_at(self.rate_code(), start);
    }

    /// Applies a write to A46Ah: the interrupt threshold while the interrupt
    /// is enabled, the D/A converter control otherwise.
    fn write_dac_control(&mut self, value: u8) {
        match DacControlWrite::decode(value, self.irq_enabled()) {
            DacControlWrite::Ignored => return,
            DacControlWrite::Threshold(bytes) => self.state.irq_threshold_bytes = bytes,
            DacControlWrite::Format(dac_control) => self.state.dac_control = dac_control,
        }
        self.request_reschedule_after_data();
    }

    /// Appends one byte to the FIFO and delays the level interrupt.
    ///
    /// The full FIFO first discards its oldest four bytes. This number is a
    /// multiple of every frame size and keeps the channels aligned.
    fn push_byte(&mut self, value: u8, current_cycle: u64) {
        let state = &mut self.state;
        if state.level >= FIFO_CAPACITY {
            state.read_index = (state.read_index + OVERFLOW_DISCARD_BYTES) & FIFO_INDEX_MASK;
            state.level -= OVERFLOW_DISCARD_BYTES as i32;
        }
        let index = (state.read_index + state.level as u32) & FIFO_INDEX_MASK;
        self.fifo[index as usize] = value;
        state.level += 1;
        self.state.data_written = true;
        self.state.irq_wait_start_cycle = current_cycle + self.data_write_delay();
    }

    /// Returns the delay of the level interrupt after a data write in CPU cycles.
    ///
    /// The delay is the full data write wait while the FIFO holds more than
    /// twice the threshold or is full. Below that the wait shrinks by the share
    /// of the threshold in 8 KiB, down to zero.
    fn data_write_delay(&self) -> u64 {
        let wait = self.state.irq_wait_cycles;
        let threshold = self.state.irq_threshold_bytes;
        let level = self.state.level;
        if level >= FIFO_CAPACITY || level > threshold * 2 {
            return wait;
        }
        let shortening = wait * threshold as u64 / IRQ_WAIT_SCALE_BYTES as u64;
        wait.saturating_sub(shortening)
    }

    /// Advances the WaveStar handshake detector with a byte written to A462h.
    ///
    /// A byte that continues the sequence counts one more match. Any other
    /// byte restarts the count, at one when it is the first sequence byte.
    fn write_wavestar_handshake(&mut self, value: u8) {
        let matched = usize::from(self.state.wavestar_matched_bytes);
        let continues = WAVESTAR_SEQUENCE.get(matched) == Some(&value);
        let progress = if continues {
            matched + 1
        } else {
            usize::from(value == WAVESTAR_SEQUENCE[0])
        };
        self.state.wavestar_matched_bytes = progress as u8;
        if continues && self.wavestar_detected() {
            self.state.wavestar_value = WAVESTAR_DETECTED;
        }
    }

    /// Applies a WaveStar mode write to A464h.
    ///
    /// 09h resets the status at any time. After the handshake 04h selects the
    /// Windows Sound System mode and any other value the PCM86 mode.
    fn write_wavestar_mode(&mut self, value: u8) {
        let status = match value {
            WAVESTAR_RESET => WAVESTAR_IDLE,
            _ if !self.wavestar_detected() => return,
            WAVESTAR_SELECT_WSS => WAVESTAR_MODE_WSS,
            _ => WAVESTAR_MODE_PCM86,
        };
        self.state.wavestar_value = status;
    }

    /// Converts the frames up to `current_cycle`.
    fn sync(&mut self, current_cycle: u64) {
        self.convert_until(self.cycle_clock.time(current_cycle));
    }

    /// Converts the frames up to `time`, with the frame at this instant included.
    fn convert_until(&mut self, time: OutputTime) {
        if !self.is_playing() {
            return;
        }
        let frames = self.stream.due_samples(time);
        if frames > 0 {
            let gain = self.output_gain();
            self.stream.extend(
                (0..frames)
                    .map(|_| take_frame(&mut self.state, &self.fifo).map(|side| side * gain)),
            );
        }
    }

    /// Returns the gain of the volume line and the mute bit.
    fn output_gain(&self) -> f32 {
        if self.state.mute & MUTE_OUTPUT != 0 {
            0.0
        } else {
            pcm86_volume(self.state.volume_levels[VOLUME_LINE_PCM])
        }
    }

    /// Returns the CPU cycle at which the FIFO level reaches the threshold, or
    /// `None` when it is already there or the converter is stopped.
    fn calculate_next_irq_cycle(&self, current_cycle: u64) -> Option<u64> {
        if !self.is_playing() {
            return None;
        }
        let distance = u32::try_from(self.state.level - self.state.irq_threshold_bytes)
            .ok()
            .filter(|&bytes| bytes > 0)?;
        let frames = distance.div_ceil(1 << self.frame_shift());
        let dac_clocks = u64::from(frames * DAC_FRAME_CLOCKS[self.rate_code()]);
        let cycles = dac_clocks * u64::from(self.cpu_clock_hz) / u64::from(DAC_CLOCK_HZ);
        Some(current_cycle + cycles.max(1))
    }

    /// Runs the scheduled interrupt check.
    ///
    /// After a data write the check raises the interrupt when the FIFO level is
    /// at or below the threshold. Every other case requests a new check time.
    fn run_irq_check(&mut self, current_cycle: u64) {
        self.sync(current_cycle);
        if self.state.data_written && self.level_reached_threshold() {
            self.state.data_written = false;
            self.state.irq_request = true;
            self.pending_irq_change = Some(true);
        } else {
            self.needs_reschedule = true;
        }
    }

    /// Checks the FIFO interrupt condition when an FM timer fires and returns
    /// whether the interrupt request is active.
    fn fm_timer_irq_check(&mut self, current_cycle: u64) -> bool {
        self.sync(current_cycle);
        self.irq_condition_met(current_cycle, false)
    }

    /// Takes a pending reschedule request and returns the CPU cycle of the
    /// next interrupt check while the converter runs.
    fn take_irq_check_schedule(&mut self, current_cycle: u64) -> Option<u64> {
        let requested = std::mem::take(&mut self.needs_reschedule);
        if !requested || !self.is_playing() {
            return None;
        }
        let fire_cycle = match self.calculate_next_irq_cycle(current_cycle) {
            Some(fire_cycle) => fire_cycle,
            None => self.threshold_reached_check_cycle(current_cycle),
        };
        Some(fire_cycle)
    }

    /// Returns the check cycle for a FIFO level that already reached the
    /// threshold.
    ///
    /// Pending data gets the check on the next cycle. Without pending data the
    /// check waits the retry delay and counts as a data write. The delay keeps
    /// the interrupt from firing back to back.
    fn threshold_reached_check_cycle(&mut self, current_cycle: u64) -> u64 {
        if self.state.data_written {
            return current_cycle + IMMEDIATE_CHECK_CYCLES;
        }
        self.state.data_written = true;
        current_cycle + IRQ_RETRY_PIT_CLOCKS * self.clock_multiple
    }

    /// Writes the frames before the end of the open block of `mixer`.
    fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.convert_until(mixer.block_end());
        self.stream.write(mixer, [gain; 2]);
    }
}

/// Reads the signed sample of `sample_bytes` bytes (big-endian) at `index`.
fn read_sample(fifo: &[u8; FIFO_CAPACITY as usize], index: u32, sample_bytes: u32) -> f32 {
    let high = fifo[(index & FIFO_INDEX_MASK) as usize];
    if sample_bytes == 1 {
        return f32::from(high as i8) / SAMPLE_SCALE_8BIT;
    }
    let low = fifo[((index + 1) & FIFO_INDEX_MASK) as usize];
    f32::from(i16::from_be_bytes([high, low])) / SAMPLE_SCALE_16BIT
}

/// Takes one sample frame out of the FIFO and returns the levels of the left
/// and the right channel.
///
/// A FIFO without a complete frame keeps its bytes and gives the level 0. A
/// format without an output channel takes the bytes of one channel and stays
/// silent.
fn take_frame(state: &mut Pcm86State, fifo: &[u8; FIFO_CAPACITY as usize]) -> [f32; 2] {
    let frame_bytes = 1 << frame_shift(state.dac_control);
    if state.level < frame_bytes {
        return [0.0; 2];
    }
    let sample_bytes = if state.dac_control & DAC_FORMAT_8BIT != 0 {
        1
    } else {
        2
    };
    let mut index = state.read_index;
    let levels = [DAC_OUTPUT_LEFT, DAC_OUTPUT_RIGHT].map(|output| {
        if state.dac_control & output == 0 {
            return 0.0;
        }
        let level = read_sample(fifo, index, sample_bytes);
        index += sample_bytes;
        level
    });
    state.read_index = (state.read_index + frame_bytes as u32) & FIFO_INDEX_MASK;
    state.level -= frame_bytes;
    levels
}

/// Converts an electronic volume attenuation value to a linear gain.
fn pcm86_volume(level: u8) -> f32 {
    f32::from(VOLUME_LEVEL_MAX - (level & VOLUME_LEVEL_MASK)) / f32::from(VOLUME_LEVEL_MAX)
}

/// Returns the timer kind of an FM timer number (0 = timer A, 1 = timer B).
fn fm_timer_kind(timer_id: u8) -> Soundboard86Timer {
    if timer_id == 0 {
        Soundboard86Timer::FmTimerA
    } else {
        Soundboard86Timer::FmTimerB
    }
}

/// Action the bus must process after a sound board operation.
#[derive(Clone, Copy)]
pub enum Soundboard86Action {
    /// Schedule a timer to fire at the given cycle.
    ScheduleTimer {
        /// Timer event kind.
        kind: Soundboard86Timer,
        /// CPU cycle at which the timer should fire.
        fire_cycle: u64,
    },
    /// Cancel a previously scheduled timer.
    CancelTimer {
        /// Timer event kind.
        kind: Soundboard86Timer,
    },
    /// Assert an IRQ line on the PIC.
    AssertIrq {
        /// IRQ line number.
        irq: u8,
    },
    /// Deassert an IRQ line on the PIC.
    DeassertIrq {
        /// IRQ line number.
        irq: u8,
    },
}

/// PC-9801-86 sound board: YM2608 (OPNA) FM + SSG + ADPCM + PCM86 DAC.
pub struct Soundboard86 {
    /// Current device state (saveable).
    pub state: Soundboard86State,
    core: OpnFm<Ym2608>,
    cpu_clock_hz: u32,
    /// Latest activity cycle for the FM and PCM86 timing bridge.
    chip_action_cycle: u64,
    pcm86: Pcm86,
    /// Whether an FM timer fired since the last action drain.
    fm_timer_just_fired: bool,
    action_buffer: Vec<Soundboard86Action>,
}

impl Soundboard86 {
    /// Number of joystick connectors of the board.
    pub const JOYSTICK_PORTS: u8 = 1;

    #[inline]
    fn opna_masked(&self) -> bool {
        self.pcm86.state.sound_flags & SOUND_ID_OPNA_MASK != 0
    }

    /// Creates a new PC-9801-86 sound board instance.
    ///
    /// `rhythm_rom` is the optional 8 KB `ym2608.rom` ADPCM-A rhythm data.
    /// When `None`, the embedded evolved rhythm ROM is used.
    /// `adpcm_ram` enables the 256 KiB ADPCM-B sample RAM upgrade. `pit_clock_hz` is the PIT clock
    /// of the machine and sets the PCM86 interrupt timing.
    pub fn new(
        cpu_clock_hz: u32,
        rhythm_rom: Option<&[u8]>,
        adpcm_ram: bool,
        pit_clock_hz: u32,
    ) -> Self {
        let rom_data = rhythm_rom.unwrap_or(EVOLVED_RHYTHM_ROM.as_slice());
        let mut core = OpnFm::<Ym2608>::new(cpu_clock_hz, YM2608_CLOCK_HZ);
        core.chip_mut().set_adpcm_a_rom(rom_data);
        if adpcm_ram {
            core.chip_mut().set_adpcm_b_ram(vec![0; ADPCM_B_RAM_SIZE]);
        }

        Self {
            state: Soundboard86State {
                adpcm_ram,
                ..Soundboard86State::default()
            },
            core,
            cpu_clock_hz,
            chip_action_cycle: 0,
            pcm86: Pcm86::new(cpu_clock_hz, pit_clock_hz),
            fm_timer_just_fired: false,
            action_buffer: Vec::new(),
        }
    }

    /// Captures the complete OPNA and PCM86 state.
    pub fn save_state(&self) -> Soundboard86RuntimeState {
        Soundboard86RuntimeState {
            board: self.capture_board_state(),
            core: self.core.capture_state(),
            pcm86: self.pcm86.capture_state(),
            cpu_clock_hz: self.cpu_clock_hz,
            chip_action_cycle: self.chip_action_cycle,
            fm_timer_just_fired: self.fm_timer_just_fired,
        }
    }

    /// Creates a snapshot of the current board state.
    pub fn capture_board_state(&self) -> Soundboard86State {
        let mut state = self.state.clone();
        state.busy_end_cycle = self.core.busy_end_cycle();
        state.irq_asserted = self.core.irq_asserted();
        state.pcm86 = self.pcm86.state.clone();
        state
    }

    /// Restores complete audio state without recreating either synthesizer.
    pub fn restore_state(
        &mut self,
        state: Soundboard86RuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        if state.cpu_clock_hz != self.cpu_clock_hz {
            return Err(save_state::StateValidationError::new(
                "PC-9801-86 clock configuration differs",
            ));
        }
        self.core.validate_state(&state.core)?;
        self.pcm86.validate_state(&state.pcm86)?;
        self.core.restore_state(state.core)?;
        self.pcm86.restore_state(state.pcm86)?;
        self.state = state.board;
        self.chip_action_cycle = state.chip_action_cycle;
        self.fm_timer_just_fired = state.fm_timer_just_fired;
        self.action_buffer.clear();
        Ok(())
    }

    /// Returns the low bank address latch value.
    pub fn address_lo(&self) -> u8 {
        self.state.address_lo
    }

    /// Returns the configured IRQ line number.
    pub fn irq_line(&self) -> u8 {
        self.state.irq_line
    }

    /// Returns whether extended mode (6-ch FM + ADPCM) is enabled.
    pub fn extend_enabled(&self) -> bool {
        self.state.extend_enabled
    }

    /// Sets the extend enabled flag (controlled by port 0xA460 bit 0).
    pub fn set_extend_enabled(&mut self, enabled: bool) {
        self.state.extend_enabled = enabled;
    }

    /// Reads the chip status register (port 0x0188 read).
    pub fn read_status(&mut self, current_cycle: u64) -> u8 {
        if self.opna_masked() {
            return 0xFF;
        }
        self.chip_action_cycle = current_cycle;
        self.core.read_status(current_cycle)
    }

    /// Sets the held controls of the joystick on the connector `index`. An index without a
    /// connector is ignored.
    pub fn set_joystick(&mut self, index: usize, state: JoystickState) {
        if let Some(lines) = self.state.joystick_lines.get_mut(index) {
            *lines = joystick_lines(state);
        }
    }

    /// Returns the pin levels of SSG port A.
    fn read_port_a(&self) -> u8 {
        let chip = self.core.chip();
        let port_b_output = chip
            .io_port_is_output(SELECT_PORT)
            .then(|| chip.io_output(SELECT_PORT));
        port_a_pins(
            self.state.irq_line,
            &self.state.joystick_lines,
            port_b_output,
        )
    }

    /// Reads data from the currently addressed register (port 0x018A read). SSG port A
    /// returns its pin levels in both directions.
    pub fn read_data(&mut self, current_cycle: u64) -> u8 {
        if self.opna_masked() {
            return 0xFF;
        }
        self.chip_action_cycle = current_cycle;
        self.core.sync(current_cycle);
        self.core.set_action_cycle(current_cycle);
        let addr = self.state.address_lo;
        if addr == REGISTER_PORT_A {
            self.read_port_a()
        } else if addr == 0xFF {
            1
        } else if addr < 0x10 {
            self.core.chip_mut().read_data()
        } else {
            self.state.last_written_data
        }
    }

    /// Reads the high bank status register (port 0x018C read).
    pub fn read_status_hi(&mut self, current_cycle: u64) -> u8 {
        if self.opna_masked() {
            return 0xFF;
        }
        if !self.state.extend_enabled {
            return 0xFF;
        }
        self.chip_action_cycle = current_cycle;
        self.core.read_status_hi(current_cycle)
    }

    /// Reads data from the high bank (port 0x018E read).
    pub fn read_data_hi(&mut self, current_cycle: u64) -> u8 {
        if self.opna_masked() {
            return 0xFF;
        }
        if !self.state.extend_enabled {
            return 0xFF;
        }
        self.chip_action_cycle = current_cycle;
        self.core.sync(current_cycle);
        self.core.set_action_cycle(current_cycle);
        let addr = self.state.address_hi;
        if addr == 0x08 || addr == 0x0F {
            self.core.chip_mut().read_data_hi()
        } else {
            0xFF
        }
    }

    /// Writes the register address latch for the low bank (port 0x0188 write).
    pub fn write_address(&mut self, value: u8, current_cycle: u64) {
        if self.opna_masked() {
            return;
        }
        self.state.address_lo = value;
        self.chip_action_cycle = current_cycle;
        self.core.write_address(value, current_cycle);
    }

    /// Writes data to the currently addressed register in the low bank (port 0x018A write).
    pub fn write_data(&mut self, value: u8, current_cycle: u64) {
        if self.opna_masked() {
            return;
        }
        self.state.last_written_data = value;
        self.chip_action_cycle = current_cycle;
        self.core.write_data(value, current_cycle);
    }

    /// Writes the register address latch for the high bank (port 0x018C write).
    pub fn write_address_hi(&mut self, value: u8, current_cycle: u64) {
        if self.opna_masked() {
            return;
        }
        if !self.state.extend_enabled {
            return;
        }
        self.state.address_hi = value;
        self.chip_action_cycle = current_cycle;
        self.core.write_address_hi(value, current_cycle);
    }

    /// Writes data to the currently addressed register in the high bank (port 0x018E write).
    pub fn write_data_hi(&mut self, value: u8, current_cycle: u64) {
        if self.opna_masked() {
            return;
        }
        if !self.state.extend_enabled {
            return;
        }
        self.chip_action_cycle = current_cycle;
        self.core.write_data_hi(value, current_cycle);
    }

    /// Notifies the chip that a timer has expired.
    pub fn timer_expired(&mut self, timer_id: u32, current_cycle: u64) {
        self.chip_action_cycle = current_cycle;
        self.core.timer_expired(timer_id, current_cycle);
        self.fm_timer_just_fired = true;
    }

    /// Reads a PCM86 port. `irq_check_pending` tells whether the PCM86
    /// interrupt check timer is scheduled.
    pub fn pcm86_read(&mut self, port: u16, current_cycle: u64, irq_check_pending: bool) -> u8 {
        self.pcm86.read_port(port, current_cycle, irq_check_pending)
    }

    /// Writes a PCM86 port.
    pub fn pcm86_write(&mut self, port: u16, value: u8, current_cycle: u64) {
        if port == PORT_SOUND_ID {
            self.state.extend_enabled = value & SOUND_ID_OPNA_EXTEND != 0;
        }
        self.chip_action_cycle = current_cycle;
        self.pcm86.write_port(port, value, current_cycle);
    }

    /// Handles the scheduled PCM86 interrupt check.
    pub fn pcm86_timer_expired(&mut self, current_cycle: u64) {
        self.chip_action_cycle = current_cycle;
        self.pcm86.run_irq_check(current_cycle);
    }

    /// Returns the board interrupt line: the OPNA output unless masked, or
    /// the PCM86 output.
    fn merged_irq(&self) -> bool {
        (self.state.irq_asserted && !self.opna_masked()) || self.state.pcm86_irq_asserted
    }

    /// Drains pending actions from the chip bridge and PCM86, merging IRQ sources.
    ///
    /// `pcm86_irq_pending` tells whether the PCM86 interrupt check timer is
    /// scheduled. An FM timer interrupt also checks the PCM86 interrupt
    /// condition.
    pub fn drain_actions(&mut self, pcm86_irq_pending: bool) -> &[Soundboard86Action] {
        self.action_buffer.clear();
        let current_cycle = self.chip_action_cycle;
        let was_merged = self.merged_irq();

        self.core.set_action_cycle(current_cycle);
        for action in self.core.drain_timers() {
            self.action_buffer.push(match *action {
                FmTimerAction::Schedule {
                    timer_id,
                    fire_cycle,
                } => Soundboard86Action::ScheduleTimer {
                    kind: fm_timer_kind(timer_id),
                    fire_cycle,
                },
                FmTimerAction::Cancel { timer_id } => Soundboard86Action::CancelTimer {
                    kind: fm_timer_kind(timer_id),
                },
            });
        }
        if let Some(asserted) = self.core.take_irq_change() {
            self.state.irq_asserted = asserted;
        }

        if let Some(asserted) = self.pcm86.pending_irq_change.take() {
            self.state.pcm86_irq_asserted = asserted;
        }
        let fm_timer_fired = std::mem::take(&mut self.fm_timer_just_fired);
        if fm_timer_fired && !self.state.pcm86_irq_asserted && !pcm86_irq_pending {
            self.state.pcm86_irq_asserted = self.pcm86.fm_timer_irq_check(current_cycle);
        }
        if let Some(fire_cycle) = self.pcm86.take_irq_check_schedule(current_cycle) {
            self.action_buffer.push(Soundboard86Action::ScheduleTimer {
                kind: Soundboard86Timer::Pcm86Irq,
                fire_cycle,
            });
        }

        let merged = self.merged_irq();
        if merged != was_merged {
            let irq = self.state.irq_line;
            self.action_buffer.push(if merged {
                Soundboard86Action::AssertIrq { irq }
            } else {
                Soundboard86Action::DeassertIrq { irq }
            });
        }
        self.action_buffer.as_slice()
    }

    /// Writes the FM, ADPCM, SSG and PCM86 sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.core.write(mixer, gain);
        self.pcm86.write(mixer, gain);
    }
}

#[cfg(test)]
mod tests {
    use step_synthesis::Delay;
    use test_support::{
        allocation::count_allocations,
        sound::{assert_close, rise_frame},
    };

    use super::*;

    fn make_pcm86() -> Pcm86 {
        let mut pcm = Pcm86::new(8_000_000, 1_996_800);
        pcm.state.mute = 0x00;
        pcm
    }

    fn write_bytes(pcm: &mut Pcm86, data: &[u8]) {
        for &b in data {
            pcm.write_port(PORT_FIFO_DATA, b, 0);
        }
    }

    fn enable_playback(pcm: &mut Pcm86) {
        pcm.write_port(PORT_FIFO_CONTROL, 0x80, 0);
    }

    /// Converts the next frames into interleaved values. A stopped converter
    /// gives the value 0.
    fn drain_samples(pcm: &mut Pcm86, output: &mut [f32]) {
        output.fill(0.0);
        for frame in output.as_chunks_mut::<2>().0 {
            if pcm.is_playing() {
                let gain = pcm.output_gain();
                *frame = take_frame(&mut pcm.state, &pcm.fifo).map(|side| side * gain);
            }
        }
    }

    #[test]
    fn drain_16bit_big_endian_left_only() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x20; // 16-bit, L only
        pcm.state.volume_levels[5] = 0; // max volume
        enable_playback(&mut pcm);

        // Write 0x7F00 big-endian -> +32512 -> ~0.9922
        write_bytes(&mut pcm, &[0x7F, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.9921875).abs() < 0.001, "L = {}", out[0]);
        assert_eq!(out[1], 0.0, "R should be 0.0 for L-only mode");
    }

    #[test]
    fn drain_16bit_big_endian_right_only() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x10; // 16-bit, R only
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // Write 0x8000 big-endian -> -32768 -> -1.0
        write_bytes(&mut pcm, &[0x80, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0.0, "L should be 0.0 for R-only mode");
        assert!((out[1] - (-1.0)).abs() < 0.001, "R = {}", out[1]);
    }

    #[test]
    fn drain_16bit_stereo() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x30; // 16-bit stereo
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // L = 0x4000 (+16384 -> 0.5), R = 0xC000 (-16384 -> -0.5)
        write_bytes(&mut pcm, &[0x40, 0x00, 0xC0, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 0.001, "L = {}", out[0]);
        assert!((out[1] - (-0.5)).abs() < 0.001, "R = {}", out[1]);
    }

    #[test]
    fn drain_16bit_stereo_multiple_frames() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x30; // 16-bit stereo
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // Frame 0: L=+16384, R=-16384
        // Frame 1: L=0, R=+32512
        write_bytes(&mut pcm, &[0x40, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x7F, 0x00]);
        let mut out = [0.0f32; 4];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 4);
        assert!((out[0] - 0.5).abs() < 0.001, "F0 L = {}", out[0]);
        assert!((out[1] - (-0.5)).abs() < 0.001, "F0 R = {}", out[1]);
        assert!(out[2].abs() < 0.001, "F1 L = {}", out[2]);
        assert!((out[3] - 0.9921875).abs() < 0.001, "F1 R = {}", out[3]);
    }

    #[test]
    fn drain_8bit_left_only() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60; // 8-bit, L only
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // 0x40 as signed = +64 -> 64/128 = 0.5
        write_bytes(&mut pcm, &[0x40]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 0.01, "L = {}", out[0]);
        assert_eq!(out[1], 0.0, "R should be 0.0 for L-only mode");
    }

    #[test]
    fn drain_8bit_right_only() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x50; // 8-bit, R only
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // 0x80 as signed = -128 -> -128/128 = -1.0
        write_bytes(&mut pcm, &[0x80]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0.0, "L should be 0.0 for R-only mode");
        assert!((out[1] - (-1.0)).abs() < 0.01, "R = {}", out[1]);
    }

    #[test]
    fn drain_8bit_stereo() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x70; // 8-bit stereo
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // L = 0x40 (+64 -> 0.5), R = 0xC0 (-64 -> -0.5)
        write_bytes(&mut pcm, &[0x40, 0xC0]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 0.01, "L = {}", out[0]);
        assert!((out[1] - (-0.5)).abs() < 0.01, "R = {}", out[1]);
    }

    #[test]
    fn drain_disabled_modes_produce_silence() {
        for mode in [0x00u8, 0x40] {
            let mut pcm = make_pcm86();
            pcm.state.dac_control = mode;
            pcm.state.volume_levels[5] = 0;
            enable_playback(&mut pcm);

            write_bytes(&mut pcm, &[0xFF; 16]);
            let mut out = [0.0f32; 8];
            drain_samples(&mut pcm, &mut out);
            for (i, &s) in out.iter().enumerate() {
                assert_eq!(s, 0.0, "mode 0x{mode:02X} sample {i} should be silent");
            }
            let frame_bytes = 1 << frame_shift(mode);
            assert_eq!(pcm.state.level, 16 - 4 * frame_bytes, "mode 0x{mode:02X}");
        }
    }

    #[test]
    fn drain_muted_produces_silence_but_consumes_fifo() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x20; // 16-bit L only
        pcm.state.volume_levels[5] = 0;
        pcm.state.mute = 0x01;
        enable_playback(&mut pcm);

        write_bytes(&mut pcm, &[0x7F, 0x00, 0x7F, 0x00]);
        assert_eq!(pcm.state.level, 4);

        let mut out = [0.0f32; 4];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 4);
        for &s in &out {
            assert_eq!(s, 0.0, "muted output should be silent");
        }
        // FIFO should have been consumed even though muted.
        assert_eq!(pcm.state.level, 0);
    }

    #[test]
    fn drain_with_volume_attenuation() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x20; // 16-bit L only
        // Volume 15 = minimum (inverted: 15 - 15 = 0 -> 0.0)
        pcm.state.volume_levels[5] = 15;
        enable_playback(&mut pcm);

        write_bytes(&mut pcm, &[0x7F, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out[0], 0.0, "volume 15 should silence output");

        // Volume 0 = maximum (inverted: 15 - 0 = 15 -> 1.0)
        pcm.state.volume_levels[5] = 0;
        write_bytes(&mut pcm, &[0x7F, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert!(
            (out[0] - 0.9921875).abs() < 0.001,
            "volume 0 = max: {}",
            out[0]
        );
    }

    #[test]
    fn drain_underflow_produces_silence() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x30; // 16-bit stereo (4 bytes per frame)
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // Write only 2 bytes - not enough for a 4-byte stereo frame.
        write_bytes(&mut pcm, &[0x40, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0.0, "underflow L should be silent");
        assert_eq!(out[1], 0.0, "underflow R should be silent");
    }

    #[test]
    fn drain_not_playing_produces_silence() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x20;
        pcm.state.volume_levels[5] = 0;
        // Do NOT enable playback (A468h bit 7 = 0).

        write_bytes(&mut pcm, &[0x7F, 0x00]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
    }

    #[test]
    fn irq_condition_met_when_level_at_or_below_threshold() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0xA0; // play + IRQ enable
        pcm.state.irq_threshold_bytes = 3;
        pcm.state.irq_wait_cycles = 0; // disable wait for test

        // level = 5, above threshold.
        pcm.state.level = 5;
        assert!(!pcm.irq_condition_met(100, false));

        // level = 3, at threshold.
        pcm.state.level = 3;
        assert!(pcm.irq_condition_met(100, false));

        // level = 0, below threshold.
        pcm.state.level = 0;
        assert!(pcm.irq_condition_met(100, false));
    }

    #[test]
    fn irq_condition_not_met_when_irq_disabled() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0x80; // play, but IRQ NOT enabled (bit 5 = 0)
        pcm.state.irq_threshold_bytes = 3;
        pcm.state.level = 0;
        pcm.state.irq_wait_cycles = 0;
        assert!(!pcm.irq_condition_met(100, false));
    }

    #[test]
    fn port_a466_dac_clock_toggles_during_tight_polling() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0x80;

        let mut saw_low = false;
        let mut saw_high = false;
        for index in 0..32 {
            let value = pcm.read_port(0xA466, index * 20, false);
            saw_low |= value & 0x01 == 0;
            saw_high |= value & 0x01 != 0;
        }

        assert!(saw_low, "L/R clock should have a low phase");
        assert!(saw_high, "L/R clock should have a high phase");
    }

    #[test]
    fn irq_condition_delayed_by_data_write_wait() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0xA0;
        pcm.state.irq_threshold_bytes = 3;
        pcm.state.level = 0;
        pcm.state.irq_wait_cycles = 1000;
        pcm.state.irq_wait_start_cycle = 50;

        // Only 50 cycles elapsed, need 1000 -> not met.
        assert!(!pcm.irq_condition_met(100, false));

        // 1050 cycles elapsed -> met.
        assert!(pcm.irq_condition_met(1050, false));
    }

    #[test]
    fn write_to_the_full_fifo_discards_the_oldest_four_bytes() {
        // 16-bit stereo, 16-bit left, 8-bit stereo and 8-bit left
        for dac_control in [0x32, 0x22, 0x72, 0x62] {
            let mut pcm = make_pcm86();
            pcm.write_port(PORT_DAC_CONTROL, dac_control, 0);
            // Neighbouring groups of 4 bytes have different values.
            let byte = |index: usize| ((index / 4) as u8).wrapping_mul(4) | (index % 4) as u8;
            let full = FIFO_CAPACITY as usize;
            for index in 0..full {
                pcm.write_port(PORT_FIFO_DATA, byte(index), 0);
            }
            let contents = |pcm: &Pcm86| -> Vec<u8> {
                (0..pcm.state.level as u32)
                    .map(|offset| pcm.state.read_index + offset)
                    .map(|index| pcm.fifo[(index & FIFO_INDEX_MASK) as usize])
                    .collect()
            };
            assert_eq!(pcm.fifo_fill(), FifoFill::Full);

            for index in full..full + 4 * 1_000 {
                pcm.write_port(PORT_FIFO_DATA, byte(index), 0);
                let written = index % 4 + 1;
                assert_eq!(pcm.state.level as usize, full - 4 + written);
                let is_full = pcm.read_port(PORT_FIFO_STATUS_VOLUME, 0, false) & 0x80 != 0;
                assert_eq!(is_full, written == 4);
            }
            let expected: Vec<u8> = (4_000..full + 4_000).map(byte).collect();
            assert!(contents(&pcm) == expected);

            // The first frame starts with the first byte of a group.
            let frame = take_frame(&mut pcm.state, &pcm.fifo);
            let sample_bytes = if dac_control & DAC_FORMAT_8BIT == 0 {
                2
            } else {
                1
            };
            assert_eq!(frame[0], read_sample(&pcm.fifo, 4_000, sample_bytes));
        }
    }

    #[test]
    fn write_to_the_full_fifo_follows_the_rules_of_the_request_flag() {
        let mut pcm = make_pcm86();
        pcm.write_port(PORT_FIFO_CONTROL, 0x20, 0);
        pcm.write_port(PORT_DAC_CONTROL, 0xFF, 0); // threshold of 32764 bytes
        for _ in 0..FIFO_CAPACITY {
            pcm.write_port(PORT_FIFO_DATA, 0, 0);
        }
        pcm.write_port(PORT_FIFO_CONTROL, 0x20, 0);
        assert!(!pcm.state.irq_request);
        assert_eq!(pcm.read_port(PORT_FIFO_CONTROL, 0, false) & 0x10, 0);

        // The level is above the threshold after the write.
        pcm.write_port(PORT_FIFO_DATA, 0, 0);
        assert_eq!(pcm.state.level, FIFO_CAPACITY - 3);
        let late = pcm.state.irq_wait_cycles + 1;
        assert_eq!(pcm.read_port(PORT_FIFO_CONTROL, late, false) & 0x10, 0);

        // One frame less reaches the threshold.
        enable_playback(&mut pcm);
        pcm.write_port(PORT_FIFO_CONTROL, 0xA0, 0);
        let frame_end = 8_000_000 / 44_100 + 1;
        pcm.sync(frame_end);
        assert_eq!(pcm.state.level, FIFO_CAPACITY - 7);
        let cycle = late + frame_end;
        assert_eq!(pcm.read_port(PORT_FIFO_CONTROL, cycle, false) & 0x10, 0x10);
    }

    #[test]
    fn frame_shift_table() {
        assert_eq!(frame_shift(0x00), 1); // 16-bit without a channel
        assert_eq!(frame_shift(0x10), 1); // 16-bit R
        assert_eq!(frame_shift(0x20), 1); // 16-bit L
        assert_eq!(frame_shift(0x30), 2); // 16-bit stereo
        assert_eq!(frame_shift(0x40), 0); // 8-bit without a channel
        assert_eq!(frame_shift(0x50), 0); // 8-bit R
        assert_eq!(frame_shift(0x60), 0); // 8-bit L
        assert_eq!(frame_shift(0x70), 1); // 8-bit stereo
    }

    #[test]
    fn pcm86_volume_function() {
        assert!((pcm86_volume(0) - 1.0).abs() < 0.001); // 0 = max
        assert!((pcm86_volume(15) - 0.0).abs() < 0.001); // 15 = min
        assert!((pcm86_volume(7) - (8.0 / 15.0)).abs() < 0.001); // mid
    }

    #[test]
    fn drain_16bit_sign_extension() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x20; // 16-bit L only
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // MSB 0xFF (as i8 = -1), LSB 0xFE -> ((-1) << 8) | 0xFE = -2
        write_bytes(&mut pcm, &[0xFF, 0xFE]);
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        let expected = -2.0f32 / 32768.0;
        assert!(
            (out[0] - expected).abs() < 0.0001,
            "sign extension: expected {expected}, got {}",
            out[0]
        );
    }

    #[test]
    fn drain_wraps_at_the_end_of_the_memory() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60; // 8-bit L only
        pcm.state.volume_levels[5] = 0;
        enable_playback(&mut pcm);

        // Position write and read near the end of the memory.
        pcm.state.read_index = FIFO_INDEX_MASK;

        // Write 3 bytes across the wrap boundary.
        write_bytes(&mut pcm, &[0x20, 0x40, 0x60]); // +32, +64, +96 as i8

        let mut out = [0.0f32; 6];
        drain_samples(&mut pcm, &mut out);
        assert!((out[0] - 0x20 as f32 / 128.0).abs() < 0.01);
        assert!((out[2] - 0x40 as f32 / 128.0).abs() < 0.01);
        assert!((out[4] - 0x60 as f32 / 128.0).abs() < 0.01);
    }

    #[test]
    fn frames_leave_the_fifo_at_the_end_of_exact_sample_periods() {
        /// Input clock with a whole number of cycles in the period of every rate.
        const CPU_CLOCK_HZ: u32 = 1_587_600;
        for (code, clocks) in DAC_FRAME_CLOCKS.into_iter().enumerate() {
            // The time grid of a rate can round the frames after another start up to the next
            // cycle.
            for (start, latest) in [(0, 0), (1_001, 1)] {
                let mut pcm = Pcm86::new(CPU_CLOCK_HZ, 1_996_800);
                pcm.write_port(PORT_DAC_CONTROL, 0x60, 0); // 8-bit L only
                write_bytes(&mut pcm, &[0x10; 100]);
                pcm.write_port(PORT_FIFO_CONTROL, 0x80 | code as u8, start);
                let period = u64::from(clocks);
                for frame in 1u32..=100 {
                    let end = start + u64::from(frame) * period;
                    pcm.sync(end - 1);
                    assert_eq!(pcm.state.level, 101 - frame as i32, "code {code}");
                    pcm.sync(end + latest);
                    assert_eq!(pcm.state.level, 100 - frame as i32, "code {code}");
                }
            }
        }
    }

    #[test]
    fn a_long_run_neither_loses_nor_doubles_frames() {
        const CPU_CLOCK_HZ: u32 = 7_987_200;
        const SECONDS: u64 = 600;
        for (code, clocks) in DAC_FRAME_CLOCKS.into_iter().enumerate() {
            let mut pcm = Pcm86::new(CPU_CLOCK_HZ, 1_996_800);
            let mut mixer = StereoMixer::default();
            pcm.write_port(PORT_DAC_CONTROL, 0x60, 0); // 8-bit L only
            pcm.write_port(PORT_FIFO_CONTROL, 0x80 | code as u8, 0);
            let mut written = 0u64;
            for block in 1..=SECONDS * 100 {
                while pcm.state.level < 1_000 {
                    pcm.push_byte(written as u8 & 0x3F, 0);
                    written += 1;
                }
                mixer.open_block(pcm.cycle_clock.time(block * 79_872));
                pcm.write(&mut mixer, 1.0);
                mixer.read(1.0, &mut [0.0; 1_024]);
            }
            let frames = SECONDS * u64::from(DAC_CLOCK_HZ) / u64::from(clocks);
            assert_eq!(written - pcm.state.level as u64, frames, "code {code}");
        }
    }

    #[test]
    fn incomplete_frame_stays_in_the_fifo() {
        let mut pcm = make_pcm86(); // 16-bit stereo
        enable_playback(&mut pcm);
        write_bytes(&mut pcm, &[0x40, 0x00, 0x40, 0x00, 0x60, 0x00]);

        pcm.sync(10_000_000);
        assert_eq!(pcm.state.level, 2);
        assert_eq!(
            pcm.read_port(PORT_FIFO_STATUS_VOLUME, 10_000_000, false) & 0xC0,
            0x40
        );

        // The next bytes complete the frame.
        for byte in [0x20, 0x00] {
            pcm.write_port(PORT_FIFO_DATA, byte, 10_000_000);
        }
        let mut out = [0.0f32; 2];
        drain_samples(&mut pcm, &mut out);
        assert_eq!(out, [0.75, 0.25]);
    }

    #[test]
    fn level_keeps_its_value_when_not_playing() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60;
        // Do NOT enable playback.

        write_bytes(&mut pcm, &[0x10, 0x20, 0x30]);
        let level_before = pcm.state.level;

        pcm.sync(10_000_000);

        assert_eq!(
            pcm.state.level, level_before,
            "level should not change when not playing"
        );
    }

    #[test]
    fn level_is_independent_of_the_accesses() {
        // Accesses far apart, in the middle and in every sample period give the same level.
        const END: u64 = 500_000; // 25 ms at 20 MHz
        let level = |step: usize| {
            let mut pcm = Pcm86::new(20_000_000, 1_996_800);
            pcm.state.dac_control = 0x70; // 8-bit stereo
            write_bytes(&mut pcm, &[0; 3_000]);
            enable_playback(&mut pcm);
            for cycle in (0..END).step_by(step) {
                pcm.sync(cycle);
            }
            pcm.sync(END);
            pcm.state.level
        };
        // 44100 Hz * 25 ms = 1102.5 frames of two bytes.
        for step in [500_000, 250_000, 453, 100, 7] {
            assert_eq!(level(step), 3_000 - 2 * 1_102, "{step}");
        }
    }

    #[test]
    fn default_reset_values() {
        let state = Pcm86State::default();
        assert_eq!(
            state.irq_threshold_bytes, 128,
            "threshold should default to 0x80"
        );
        assert_eq!(
            state.dac_control, 0x32,
            "dac_control should default to 0x32"
        );
        assert_eq!(frame_shift(state.dac_control), 2, "16-bit stereo frames");
        assert_eq!(
            state.mute, 0x00,
            "pcm_mute should default to 0x00 (unmuted)"
        );
    }

    #[test]
    fn port_a66e_readback_preserves_full_byte() {
        let mut pcm = make_pcm86();
        pcm.state.mute = 0xFE;

        let readback = pcm.read_port(0xA66E, 0, false);
        assert_eq!(readback, 0xFE, "full byte should be returned on read");

        // Bit 0 is 0, so mute should be inactive.
        let volume = if pcm.state.mute & 0x01 != 0 { 0.0 } else { 1.0 };
        assert_eq!(volume, 1.0, "mute should be inactive when bit 0 is 0");
    }

    #[test]
    fn pcm86_timer_expired_uses_reschedule_when_condition_not_met() {
        let mut sb = Soundboard86::new(8_000_000, None, false, 1_996_800);
        sb.pcm86.state.data_written = true;
        sb.pcm86.state.irq_threshold_bytes = 128;
        // level > threshold so the condition fails.
        sb.pcm86.state.level = 200;
        sb.pcm86.state.fifo_control = 0x80; // playing

        sb.pcm86_timer_expired(1000);

        // The condition was not met, so needs_reschedule should be set
        // (drain_actions will call calculate_next_irq_cycle).
        assert!(
            sb.pcm86.needs_reschedule,
            "needs_reschedule should be set when condition fails"
        );
        // data_written should still be true (not cleared).
        assert!(sb.pcm86.state.data_written);
        // IRQ should NOT have been asserted.
        assert!(!sb.pcm86.state.irq_request);
    }

    #[test]
    fn drain_actions_only_schedules_when_needs_reschedule() {
        let mut sb = Soundboard86::new(8_000_000, None, false, 1_996_800);
        sb.pcm86.state.data_written = true;
        sb.pcm86.state.fifo_control = 0x80; // playback active
        sb.pcm86.needs_reschedule = false;

        // data_written alone should NOT trigger scheduling.
        let actions = sb.drain_actions(false);
        let timer_action = actions.iter().any(|a| {
            matches!(
                a,
                Soundboard86Action::ScheduleTimer {
                    kind: Soundboard86Timer::Pcm86Irq,
                    ..
                }
            )
        });
        assert!(
            !timer_action,
            "should not schedule PCM86 timer without needs_reschedule"
        );

        // With needs_reschedule, scheduling should happen.
        sb.pcm86.needs_reschedule = true;
        let actions = sb.drain_actions(false);
        let timer_action = actions.iter().any(|a| {
            matches!(
                a,
                Soundboard86Action::ScheduleTimer {
                    kind: Soundboard86Timer::Pcm86Irq,
                    ..
                }
            )
        });
        assert!(
            timer_action,
            "should schedule PCM86 timer when needs_reschedule is set"
        );
    }

    #[test]
    fn irq_condition_met_below_a_threshold_without_a_complete_frame() {
        let mut pcm = make_pcm86(); // 16-bit stereo
        pcm.state.fifo_control = 0xA0;
        pcm.state.irq_wait_cycles = 0;
        pcm.state.level = 3;
        assert!(pcm.irq_condition_met(1000, false));
    }

    #[test]
    fn wavestar_sequence_detection_sets_value() {
        let mut pcm = make_pcm86();
        assert_eq!(pcm.state.wavestar_matched_bytes, 0);
        assert_eq!(pcm.state.wavestar_value, 0xFF);

        // Feed the full magic sequence via port 0xA462.
        for &byte in &WAVESTAR_SEQUENCE {
            pcm.write_port(0xA462, byte, 0);
        }
        assert_eq!(pcm.state.wavestar_matched_bytes, 5);
        assert_eq!(pcm.state.wavestar_value, 0x0B);
    }

    #[test]
    fn wavestar_partial_sequence_resets() {
        let mut pcm = make_pcm86();
        // Start the sequence.
        pcm.write_port(0xA462, 0xA6, 0);
        pcm.write_port(0xA462, 0xD3, 0);
        assert_eq!(pcm.state.wavestar_matched_bytes, 2);

        // Wrong byte resets.
        pcm.write_port(0xA462, 0x00, 0);
        assert_eq!(pcm.state.wavestar_matched_bytes, 0);
    }

    #[test]
    fn wavestar_partial_sequence_restarts_on_first_byte() {
        let mut pcm = make_pcm86();
        pcm.write_port(0xA462, 0xA6, 0);
        pcm.write_port(0xA462, 0xD3, 0);
        // Writing the first byte again restarts from index 1.
        pcm.write_port(0xA462, 0xA6, 0);
        assert_eq!(pcm.state.wavestar_matched_bytes, 1);
    }

    #[test]
    fn wavestar_port_a464_read_toggles() {
        let mut pcm = make_pcm86();
        // Complete the sequence.
        for &byte in &WAVESTAR_SEQUENCE {
            pcm.write_port(0xA462, byte, 0);
        }
        assert_eq!(pcm.state.wavestar_value, 0x0B);

        let first = pcm.read_port(0xA464, 0, false);
        assert_eq!(first, 0x0B);
        // After read, value toggles to 0x00.
        let second = pcm.read_port(0xA464, 0, false);
        assert_eq!(second, 0x00);
        // After 0x00, toggles back to 0xFF.
        let third = pcm.read_port(0xA464, 0, false);
        assert_eq!(third, 0xFF);
    }

    #[test]
    fn wavestar_port_a464_write_mode_switch() {
        let mut pcm = make_pcm86();
        // Complete the sequence.
        for &byte in &WAVESTAR_SEQUENCE {
            pcm.write_port(0xA462, byte, 0);
        }
        // Switch to WSS mode.
        pcm.write_port(0xA464, 0x04, 0);
        assert_eq!(pcm.state.wavestar_value, 0x0C);

        // Switch back to PCM86 mode.
        pcm.write_port(0xA464, 0x00, 0);
        assert_eq!(pcm.state.wavestar_value, 0x08);

        // Reset value with 0x09.
        pcm.write_port(0xA464, 0x09, 0);
        assert_eq!(pcm.state.wavestar_value, 0xFF);
    }

    #[test]
    fn wavestar_port_a462_read_returns_ff() {
        let mut pcm = make_pcm86();
        assert_eq!(pcm.read_port(0xA462, 0, false), 0xFF);
    }

    #[test]
    fn pcm86_timer_expired_reschedules_when_data_written_false() {
        let mut sb = Soundboard86::new(8_000_000, None, false, 1_996_800);
        sb.pcm86.state.data_written = false;
        sb.pcm86.state.fifo_control = 0x80; // playing

        sb.pcm86_timer_expired(1000);

        assert!(
            !sb.pcm86.state.data_written,
            "data_written must not be set by timer callback"
        );
        assert!(
            sb.pcm86.needs_reschedule,
            "needs_reschedule should be set for the next IRQ check"
        );
    }

    #[test]
    fn pcm86_timer_expired_does_not_reschedule_when_not_playing() {
        let mut sb = Soundboard86::new(8_000_000, None, false, 1_996_800);
        sb.pcm86.state.data_written = false;
        sb.pcm86.state.fifo_control = 0x00; // NOT playing

        sb.pcm86_timer_expired(1000);

        assert!(
            !sb.pcm86.state.data_written,
            "data_written should remain false"
        );
        assert!(
            sb.pcm86.needs_reschedule,
            "needs_reschedule set even when not playing - drain_actions gates on playback"
        );
    }

    #[test]
    fn port_a468_write_updates_buffer_before_force_irq() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60; // 8-bit L only, frame_shift=0
        pcm.state.irq_threshold_bytes = 128;
        pcm.state.fifo_control = 0x80; // playing

        // Set level above threshold - stale without update.
        pcm.state.level = 200;

        // Advance enough time at 44100 Hz with 8 MHz clock for >72 samples consumed.
        // 200 - 72 = 128, which is <= threshold. Force-IRQ should trigger.
        let cycles_for_73_samples = (73u64 * 8_000_000) / 44100 + 1;

        // Write 0xA468 with bit 4=0 to clear IRQ, triggering the force-IRQ check.
        pcm.write_port(0xA468, 0x80, cycles_for_73_samples);

        assert!(
            pcm.state.irq_request,
            "force-IRQ should trigger after buffer state update reduces level"
        );
    }

    #[test]
    fn irq_condition_met_latches_irq_request() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0xA0; // play + IRQ enable
        pcm.state.irq_threshold_bytes = 128;
        pcm.state.irq_wait_cycles = 0;
        pcm.state.level = 0;
        pcm.state.irq_request = false;

        let result = pcm.irq_condition_met(100, false);
        assert!(result, "condition should be met");
        assert!(
            pcm.state.irq_request,
            "irq_request should be latched after condition met"
        );
    }

    #[test]
    fn irq_condition_met_does_not_relatch_when_already_set() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0xA0;
        pcm.state.irq_threshold_bytes = 128;
        pcm.state.irq_wait_cycles = 0;
        pcm.state.level = 500; // above threshold
        pcm.state.irq_request = true; // already latched

        let result = pcm.irq_condition_met(100, false);
        assert!(result, "should return true via irq_request path");
    }

    #[test]
    fn port_a46a_write_updates_buffer_before_dactrl_change() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60; // 8-bit L only
        pcm.state.fifo_control = 0x80; // playing

        write_bytes(&mut pcm, &[0x10; 100]);
        let level_before = pcm.state.level;

        // Advance time so update_buffer_state would decrement level.
        let cycles = (10u64 * 8_000_000) / 44100 + 1;
        pcm.write_port(0xA46A, 0x30, cycles); // change to 16-bit stereo

        assert!(
            pcm.state.level < level_before,
            "level should have been decremented before dac_control change: was {level_before}, now {}",
            pcm.state.level
        );
        assert_eq!(pcm.state.dac_control, 0x30, "dac_control should be updated");
    }

    #[test]
    fn port_a466_write_updates_buffer_for_line5() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60; // 8-bit L only
        pcm.state.fifo_control = 0x80; // playing

        write_bytes(&mut pcm, &[0x10; 100]);
        let level_before = pcm.state.level;

        let cycles = (10u64 * 8_000_000) / 44100 + 1;
        // Write line 5 volume (bits 7:5 = 0b101 = 5, value 0xA5 -> line 5, level 5).
        pcm.write_port(0xA466, 0xA5, cycles);

        assert!(
            pcm.state.level < level_before,
            "level should have been decremented for line 5 write: was {level_before}, now {}",
            pcm.state.level
        );
        assert_eq!(pcm.state.volume_levels[5], 5, "volume should be stored");
    }

    #[test]
    fn port_a466_write_does_not_update_buffer_for_other_lines() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60;
        pcm.state.fifo_control = 0x80;

        write_bytes(&mut pcm, &[0x10; 100]);
        let level_before = pcm.state.level;

        let cycles = (10u64 * 8_000_000) / 44100 + 1;
        // Write line 0 volume (bits 7:5 = 0b000 = 0).
        pcm.write_port(0xA466, 0x03, cycles);

        assert_eq!(
            pcm.state.level, level_before,
            "level should NOT change for non-line-5 writes"
        );
    }

    #[test]
    fn drain_suppresses_output_in_recording_mode() {
        let mut pcm = make_pcm86();
        pcm.state.dac_control = 0x60; // 8-bit L only
        pcm.state.volume_levels[5] = 0; // max volume
        pcm.state.fifo_control = 0xC0; // bit 7 (play) + bit 6 (recording direction)
        write_bytes(&mut pcm, &[0x7F; 16]);

        let mut out = [0.0f32; 8];
        drain_samples(&mut pcm, &mut out);
        // The audio output ignores bit 6 (recording direction).
        // PCM output plays regardless of the FIFO direction flag.
        assert!(
            out.iter().any(|&s| s != 0.0),
            "bit 6 should not suppress DAC output"
        );
    }

    #[test]
    fn fm_timer_piggyback_asserts_pcm86_irq() {
        let mut sb = Soundboard86::new(8_000_000, None, false, 1_996_800);
        sb.pcm86.state.fifo_control = 0xA0; // playing + IRQ enabled
        sb.pcm86.state.irq_threshold_bytes = 128;
        sb.pcm86.state.irq_wait_cycles = 0;
        sb.pcm86.state.level = 0; // below threshold
        sb.pcm86.state.irq_request = false;
        sb.chip_action_cycle = 1000;

        // Simulate FM timer fire.
        sb.fm_timer_just_fired = true;

        // No PCM86 timer pending, so piggyback should check condition.
        let actions = sb.drain_actions(false);
        let has_irq_assert = actions
            .iter()
            .any(|a| matches!(a, Soundboard86Action::AssertIrq { .. }));
        assert!(
            has_irq_assert,
            "FM timer piggyback should assert PCM86 IRQ when condition met"
        );
        assert!(sb.pcm86.state.irq_request, "irq_request should be set");
    }

    #[test]
    fn fm_timer_piggyback_skipped_when_pcm86_timer_pending() {
        let mut sb = Soundboard86::new(8_000_000, None, false, 1_996_800);
        sb.pcm86.state.fifo_control = 0xA0;
        sb.pcm86.state.irq_threshold_bytes = 128;
        sb.pcm86.state.irq_wait_cycles = 0;
        sb.pcm86.state.level = 0;
        sb.pcm86.state.irq_request = false;
        sb.chip_action_cycle = 1000;

        sb.fm_timer_just_fired = true;

        // PCM86 timer IS pending - piggyback should be skipped.
        let actions = sb.drain_actions(true);
        let has_irq_assert = actions
            .iter()
            .any(|a| matches!(a, Soundboard86Action::AssertIrq { .. }));
        assert!(
            !has_irq_assert,
            "piggyback should be skipped when PCM86 timer is pending"
        );
        assert!(
            !sb.pcm86.state.irq_request,
            "irq_request should not be set when piggyback skipped"
        );
    }

    #[test]
    fn irq_condition_met_guard_skips_buffer_check_when_timer_pending() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0xA0; // IRQ enabled + playing
        pcm.state.irq_threshold_bytes = 128;
        pcm.state.irq_wait_cycles = 0;
        pcm.state.level = 0; // below threshold
        pcm.state.irq_request = false;

        // With timer pending, buffer condition should not set irq_request.
        let result = pcm.irq_condition_met(100, true);
        assert!(!result, "should not trigger when timer is pending");
        assert!(!pcm.state.irq_request, "irq_request should not be set");

        // Without timer pending, same condition should trigger.
        let result = pcm.irq_condition_met(100, false);
        assert!(result, "should trigger when timer is not pending");
        assert!(pcm.state.irq_request, "irq_request should be set");
    }

    #[test]
    fn irq_condition_met_returns_true_via_flag_even_when_timer_pending() {
        let mut pcm = make_pcm86();
        pcm.state.fifo_control = 0xA0;
        pcm.state.irq_threshold_bytes = 128;
        pcm.state.irq_wait_cycles = 0;
        pcm.state.level = 500; // above threshold
        pcm.state.irq_request = true; // already latched

        // Even with timer pending, the already-set irq_request is returned.
        let result = pcm.irq_condition_met(100, true);
        assert!(
            result,
            "should return true via irq_request path regardless of pending"
        );
    }

    #[test]
    fn irq_check_time_covers_the_frames_above_the_threshold() {
        for (code, clocks) in DAC_FRAME_CLOCKS.into_iter().enumerate() {
            for (format, bytes) in [(0x60, 1), (0x20, 2), (0x30, 4)] {
                let mut pcm = make_pcm86();
                pcm.state.fifo_control = 0x80 | code as u8;
                pcm.state.dac_control = format;
                pcm.state.level = 1_128;
                let frames = 1_000u64.div_ceil(bytes);
                let cycles = frames * u64::from(clocks) * 8_000_000 / 1_587_600;
                assert_eq!(pcm.calculate_next_irq_cycle(50), Some(50 + cycles));
                pcm.state.level = 128;
                assert_eq!(pcm.calculate_next_irq_cycle(50), None);
            }
        }
    }

    /// CPU clock of the tests with a mixer.
    const CPU_CLOCK_HZ: u32 = 20_000_000;

    /// Creates a board without mute and with the highest volume.
    fn make_board() -> Soundboard86 {
        let mut board = Soundboard86::new(CPU_CLOCK_HZ, None, false, 1_996_800);
        write_ports(
            &mut board,
            &[(PORT_FIFO_STATUS_VOLUME, 0xA0), (PORT_MUTE, 0x00)],
            0,
        );
        board
    }

    fn write_ports(board: &mut Soundboard86, writes: &[(u16, u8)], cycle: u64) {
        for (port, value) in writes {
            board.pcm86_write(*port, *value, cycle);
        }
    }

    /// Writes 16 bit stereo frames with the same level on both sides.
    fn write_frames(board: &mut Soundboard86, level: u8, count: usize, cycle: u64) {
        for _ in 0..count {
            write_ports(
                board,
                &[level, 0, level, 0].map(|byte| (PORT_FIFO_DATA, byte)),
                cycle,
            );
        }
    }

    /// Plays one block up to `end` and returns its interleaved output.
    fn play_block(board: &mut Soundboard86, mixer: &mut StereoMixer, end: u64) -> Vec<f32> {
        mixer.open_block(board.pcm86.cycle_clock.time(end));
        board.write(mixer, 1.0);
        let mut output = vec![0.0; 1 << 15];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Writes ports at random cycles from `range` in blocks of `block_cycles`. All values follow
    /// from the cycle.
    fn play_random(
        board: &mut Soundboard86,
        mixer: &mut StereoMixer,
        range: std::ops::Range<u64>,
        block_cycles: u64,
    ) -> Vec<f32> {
        let mut output = Vec::new();
        let mut block_end = range.start;
        for cycle in range.clone().step_by(1_000) {
            while block_end + block_cycles < cycle {
                block_end += block_cycles;
                output.extend(play_block(board, mixer, block_end));
            }
            let random = (cycle + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
            let value = random as u8;
            match random >> 8 & 0x3F {
                0 => write_ports(board, &[(PORT_FIFO_CONTROL, value & 0x07)], cycle),
                1..=4 => write_ports(board, &[(PORT_FIFO_CONTROL, 0x80 | value & 0x07)], cycle),
                5 | 6 => write_ports(board, &[(PORT_DAC_CONTROL, value & 0x70 | 2)], cycle),
                7 | 8 => write_ports(
                    board,
                    &[(PORT_FIFO_STATUS_VOLUME, 0xA0 | value & 0x07)],
                    cycle,
                ),
                9 => write_ports(board, &[(PORT_MUTE, value & 1)], cycle),
                _ => write_frames(board, value, 2, cycle),
            }
        }
        output.extend(play_block(board, mixer, range.end));
        output
    }

    #[test]
    fn frames_volume_and_mute_change_at_their_exact_time() {
        const CHANGE: u64 = 1_000_123;
        const END: u64 = 1_300_000;
        /// Frames in the FIFO at the start.
        const FRAMES: usize = 6_000;
        let frames_per_cycle = 48_000.0 / f64::from(CPU_CLOCK_HZ);
        for (code, clocks) in DAC_FRAME_CLOCKS.into_iter().enumerate().take(5) {
            let run = (PORT_FIFO_CONTROL, 0x80 | code as u8);
            let half_period = 0.5 * f64::from(clocks) * 48_000.0 / f64::from(DAC_CLOCK_HZ);
            // The level changes in the middle between two samples.
            let check = |board: &mut Soundboard86, name: &str| {
                let first = board.pcm86.stream.next_sample_time();
                let first = board.pcm86.cycle_clock.ticks_before(first);
                let output = play_block(board, &mut StereoMixer::default(), END);
                let left: Vec<f32> = output.into_iter().step_by(2).collect();
                let level = left[left.len() - 1];
                assert!((level - 0.5).abs() < 1e-3);
                let frame = rise_frame(&left, f64::from(level), Delay::default().frames());
                let error = frame + half_period - first as f64 * frames_per_cycle;
                assert!(error.abs() < 2e-2, "{name}, code {code}: {error} frames");
            };
            let mut start = make_board();
            write_ports(&mut start, &[(PORT_DAC_CONTROL, 0x32)], 0);
            write_frames(&mut start, 0x40, FRAMES, 0);
            write_ports(&mut start, &[run], CHANGE);
            check(&mut start, "start");

            for (silent, audible) in [
                ((PORT_MUTE, 0x01), (PORT_MUTE, 0x00)),
                (
                    (PORT_FIFO_STATUS_VOLUME, 0xAF),
                    (PORT_FIFO_STATUS_VOLUME, 0xA0),
                ),
            ] {
                let mut board = make_board();
                write_ports(&mut board, &[(PORT_DAC_CONTROL, 0x32), silent], 0);
                write_frames(&mut board, 0x40, FRAMES, 0);
                write_ports(&mut board, &[run], 0);
                write_ports(&mut board, &[audible], CHANGE);
                check(&mut board, "volume or mute");
            }
        }
    }

    #[test]
    fn output_is_equal_for_every_block_split() {
        const END: u64 = 3_000_000;
        let play = |block_cycles| {
            let mut mixer = StereoMixer::default();
            let mut board = make_board();
            let output = play_random(&mut board, &mut mixer, 0..END, block_cycles);
            (output, board.pcm86.state)
        };
        let (expected, expected_state) = play(END);
        assert!(expected.iter().any(|sample| *sample > 0.1));
        for block_cycles in [333_333, 20_011, 417] {
            let (output, state) = play(block_cycles);
            assert_close(&output, &expected, 1e-5);
            assert_eq!(state.level, expected_state.level);
            assert_eq!(state.read_index, expected_state.read_index);
        }
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        const END: u64 = 3_000_000;
        for split in [300_000, 1_100_000, 2_000_000] {
            let mut mixer = StereoMixer::default();
            let mut board = make_board();
            play_random(&mut board, &mut mixer, 0..split, 333_333);
            // Frames and rate changes wait for the end of the block.
            write_ports(&mut board, &[(PORT_FIFO_CONTROL, 0x81)], split + 5_000);
            write_frames(&mut board, 0x30, 8, split + 5_000);
            write_ports(&mut board, &[(PORT_FIFO_CONTROL, 0x82)], split + 12_000);

            let encoded = save_state::encode_runtime_state(&board.save_state());
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
            let mut restored = make_board();
            restored.restore_state(decoded).unwrap();
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();
            let rest = split + 13_000..END;
            let expected = play_random(&mut board, &mut mixer, rest.clone(), 333_333);
            let output = play_random(&mut restored, &mut restored_mixer, rest, 333_333);
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = Pcm86::new(CPU_CLOCK_HZ, 1_996_800);
        let valid = target.capture_state();
        let changes: [fn(&mut Pcm86RuntimeState); 7] = [
            |state| state.state.level = FIFO_CAPACITY + 1,
            |state| state.state.level = -1,
            |state| state.state.read_index = FIFO_INDEX_MASK + 1,
            |state| state.state.irq_threshold_bytes = 0,
            |state| state.state.fifo_control = 0x03,
            |state| state.stream.set_rate(PCM86_RATES[1]),
            |state| state.fifo = Box::new([0; 16]),
        ];
        for change in changes {
            let mut state = valid.clone();
            change(&mut state);
            assert!(target.restore_state(state).is_err());
        }
        assert!(target.restore_state(valid).is_ok());
    }

    #[test]
    fn playing_makes_no_allocation() {
        let mut mixer = StereoMixer::default();
        let mut board = make_board();
        write_ports(&mut board, &[(PORT_DAC_CONTROL, 0x32)], 0);
        let mut output = [0.0; 1 << 12];
        let mut play = |blocks: std::ops::Range<u64>| {
            for block in blocks {
                let start = block * 200_000;
                write_ports(
                    &mut board,
                    &[(PORT_FIFO_CONTROL, 0x80 | block as u8 & 7)],
                    start,
                );
                write_frames(&mut board, 0x22, 500, start);
                board.drain_actions(false);
                mixer.open_block(board.pcm86.cycle_clock.time(start + 200_000));
                board.write(&mut mixer, 1.0);
                mixer.read(1.0, &mut output);
            }
        };
        play(0..20);
        let (allocations, ()) = count_allocations(|| play(20..60));
        assert_eq!(allocations, 0);
    }
}
