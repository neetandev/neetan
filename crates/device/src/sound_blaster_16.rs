//! Creative Sound Blaster 16: YMF262 (OPL3) + CT1741 DSP + CT1745 mixer.
//!
//! The same device serves two host buses. On the PC-98 (CT2720 card) the mixer
//! maps ISA IRQ/DMA selections onto the machine's PC-98 IRQ lines and its single
//! 8-bit DMA controller. On the PC/AT the mixer uses the standard ISA IRQ lines
//! and a real 8-bit low channel plus 16-bit high channel. The `PLATFORM` const
//! generic ([`SB16_PLATFORM_PC98`] or [`SB16_PLATFORM_ISA_AT`]) selects between
//! the two at compile time.
//!
//! The converter clock of the DSP gives the time of every sample frame. The bus transfers one frame
//! by DMA at each tick. The DMA counters, the end of a block and the sound thus follow one clock.

mod converter;

use std::collections::VecDeque;

use step_synthesis::{Clock, Rate, StereoMixer};

use self::converter::{DspConverter, unsigned_level};
use crate::opn_fm::{FmTimerAction, OpnFm, Ymf262, Ymf262RuntimeState};

save_state::runtime_state_enum! {
/// OPL timer outputs exposed by the Sound Blaster 16.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundboardSb16Timer {
    /// OPL timer A.
    OplTimerA = 0,
    /// OPL timer B.
    OplTimerB = 1,
}}

/// Host bus platform selector for [`SoundBlaster16`] (const generic parameter).
///
/// Selects the mixer IRQ/DMA register semantics (registers 0x80/0x81) and the
/// DMA channel picked for a transfer. Chosen at compile time like the i386 CPU
/// model, so each platform's paths fold to a zero-cost specialization.
///
/// PC-98 CT2720 card: ISA IRQ/DMA bits map onto PC-98 IRQ lines and the single
/// 8-bit DMA controller (channel 0 or 3).
pub const SB16_PLATFORM_PC98: u8 = 0;
/// PC/AT ISA card: standard ISA IRQ lines and separate 8-bit low / 16-bit high
/// DMA channels.
pub const SB16_PLATFORM_ISA_AT: u8 = 1;

/// Input clock of the YMF262 in Hz.
const YMF262_CLOCK_HZ: u32 = 14_318_181;

const DSP_VERSION_MAJOR: u8 = 4;
const DSP_VERSION_MINOR: u8 = 12;

/// Sample rate of the DSP after power-on in Hz.
const DEFAULT_SAMPLE_RATE: u32 = 22_050;

/// Lowest sample rate of the DSP in Hz. A lower rate of a program plays and transfers its data at
/// this rate.
const LOWEST_SAMPLE_RATE: u32 = 2_000;

/// Highest sample rate that a program selects in whole Hz.
const HIGHEST_SAMPLE_RATE: u32 = u16::MAX as u32;

/// Clock of the sample rates of a time constant in Hz.
const TIME_CONSTANT_CLOCK_HZ: u32 = 1_000_000;

/// Divisor of a sample rate for the time constant 0.
const LARGEST_RATE_DIVISOR: u32 = 256;

/// Largest DMA block in bytes. It has 65536 samples of 16 bits.
const LARGEST_DMA_BLOCK_BYTES: u32 = 0x2_0000;

/// Largest block size of 8-bit samples in bytes that a program selects.
const LARGEST_PROGRAMMED_BLOCK_BYTES: u32 = 0x1_0000;

/// Block size of 8-bit samples in bytes after a reset.
const RESET_BLOCK_BYTES: u32 = 0x8000;

/// Largest number of parameter bytes of a DSP command.
const MOST_COMMAND_PARAMETERS: usize = 3;

/// Sample rates of common programs.
pub const COMMON_DSP_RATES: [Rate; 21] = [
    Rate::from_hertz(8_000),
    Rate::from_hertz(11_000),
    Rate::from_hertz(11_025),
    Rate::from_hertz(12_000),
    Rate::from_hertz(16_000),
    Rate::from_hertz(22_000),
    Rate::from_hertz(22_050),
    Rate::from_hertz(24_000),
    Rate::from_hertz(32_000),
    Rate::from_hertz(44_000),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 100),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 91),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 90),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 63),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 62),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 50),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 46),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 45),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 32),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 31),
    Rate::new(TIME_CONSTANT_CLOCK_HZ, 23),
];

const COPYRIGHT_STRING: &[u8] = b"COPYRIGHT (C) CREATIVE TECHNOLOGY LTD, 1992.\0";

/// PC/AT mixer register 0x80 value selecting IRQ 5 (bit 1).
const AT_MIXER_IRQ_5: u8 = 0x02;
/// PC/AT mixer register 0x81 value selecting 8-bit DMA 1 (bit 1) and 16-bit DMA 5 (bit 5).
const AT_MIXER_DMA_1_AND_5: u8 = 0x22;

/// Mixer register 0x81 bits that select a high DMA channel.
const MIXER_HIGH_DMA_CHANNELS: u8 = 0xE0;

/// Mode byte bit of the commands 0xBx and 0xCx for signed samples.
const TRANSFER_MODE_SIGNED: u8 = 0x10;
/// Mode byte bit of the commands 0xBx and 0xCx for stereo samples.
const TRANSFER_MODE_STEREO: u8 = 0x20;

/// DMA format without flags, unsigned 8-bit mono samples.
const DMA_FORMAT_UNSIGNED_8_MONO: u8 = 0;
/// DMA format flag of two channels.
const DMA_FORMAT_STEREO: u8 = 0x01;
/// DMA format flag of 16-bit samples.
const DMA_FORMAT_16BIT: u8 = 0x02;
/// DMA format flag of signed samples.
const DMA_FORMAT_SIGNED: u8 = 0x04;
/// All flags of a DMA format.
const DMA_FORMAT_FLAGS: u8 = DMA_FORMAT_STEREO | DMA_FORMAT_16BIT | DMA_FORMAT_SIGNED;

/// Bytes of the largest sample frame.
const LARGEST_FRAME_BYTES: usize = 4;

/// Returns the number of bytes per sample frame for the given DMA format.
pub(crate) fn dma_format_bytes_per_sample(format: u8) -> u32 {
    (1 + u32::from(dma_format_is_16bit(format))) * (1 + u32::from(dma_format_is_stereo(format)))
}

/// Returns whether the given DMA format uses 16-bit samples.
fn dma_format_is_16bit(format: u8) -> bool {
    format & DMA_FORMAT_16BIT != 0
}

/// Returns whether the given DMA format has two channels.
fn dma_format_is_stereo(format: u8) -> bool {
    format & DMA_FORMAT_STEREO != 0
}

/// Returns whether the given DMA format uses signed samples.
fn dma_format_is_signed(format: u8) -> bool {
    format & DMA_FORMAT_SIGNED != 0
}

/// Returns the DMA format of a command 0xBx or 0xCx with the mode byte `mode`.
fn dma_format_of_mode(mode: u8, is_16bit: bool) -> u8 {
    let mut format = DMA_FORMAT_UNSIGNED_8_MONO;
    if is_16bit {
        format |= DMA_FORMAT_16BIT;
    }
    if mode & TRANSFER_MODE_STEREO != 0 {
        format |= DMA_FORMAT_STEREO;
    }
    if mode & TRANSFER_MODE_SIGNED != 0 {
        format |= DMA_FORMAT_SIGNED;
    }
    format
}

/// Returns the bytes of a silent sample frame in the given DMA format.
fn silent_frame(format: u8) -> [u8; LARGEST_FRAME_BYTES] {
    match (dma_format_is_signed(format), dma_format_is_16bit(format)) {
        (true, _) => [0x00; LARGEST_FRAME_BYTES],
        (false, false) => [0x80; LARGEST_FRAME_BYTES],
        (false, true) => [0x00, 0x80, 0x00, 0x80],
    }
}

fn mixer_default_registers() -> [u8; 256] {
    let mut regs = [0u8; 256];
    // Master L/R
    regs[0x30] = 0xC0;
    regs[0x31] = 0xC0;
    // Voice/DAC L/R
    regs[0x32] = 0xC0;
    regs[0x33] = 0xC0;
    // FM/MIDI L/R
    regs[0x34] = 0xC0;
    regs[0x35] = 0xC0;
    // DMA channel (DMA 3 = bit 3)
    regs[0x81] = 0x08;
    // Output switch
    regs[0x3C] = 0x1F;
    // Input switch L/R
    regs[0x3D] = 0x15;
    regs[0x3E] = 0x0B;
    // Treble/Bass
    regs[0x44] = 0x80;
    regs[0x45] = 0x80;
    regs[0x46] = 0x80;
    regs[0x47] = 0x80;
    regs
}

fn mixer_volume_scale(register_value: u8) -> f32 {
    let level = (register_value >> 3) & 0x1F;
    if level == 0 {
        return 0.0;
    }
    let normalized = level as f32 / 31.0;
    normalized * normalized
}

save_state::runtime_state! {
/// Authoritative Sound Blaster DSP state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sb16DspState {
    /// Whether the DSP is in reset.
    pub reset_active: bool,
    /// Current command byte being assembled.
    pub command: u8,
    /// Remaining parameter bytes for the current command.
    pub params_needed: u8,
    /// Accumulated command parameter bytes.
    pub input_buffer: Vec<u8>,
    /// DSP->CPU output FIFO.
    pub output_buffer: VecDeque<u8>,
    /// Test register (written via 0xE4, read via 0xE8).
    pub test_register: u8,
    /// Speaker status that the command 0xD8 returns.
    pub speaker_enabled: bool,
    /// Clock of the sample rate in Hz.
    pub rate_clock_hz: u32,
    /// Divisor of the clock of the sample rate.
    pub rate_divisor: u32,
    /// Time constant (legacy rate setting).
    pub time_constant: u8,
    /// Whether DMA transfer is active.
    pub dma_active: bool,
    /// Whether auto-init mode is enabled.
    pub dma_auto_init: bool,
    /// DMA PCM format (DMA_FORMAT_* flags).
    pub dma_format: u8,
    /// Block size in bytes for the 8-bit start commands without a length parameter and for the
    /// next blocks of an 8-bit auto-init transfer.
    pub programmed_block_size: u32,
    /// Block size in bytes of the last 16-bit start command for the next blocks of a 16-bit
    /// auto-init transfer.
    pub block_size_16bit: u32,
    /// Bytes remaining in current block.
    pub dma_bytes_remaining: u32,
    /// Active DMA channel used for the current transfer.
    pub dma_channel: u8,
    /// Selected 8-bit (low) DMA channel on the PC/AT (mixer 0x81 bits 0/1/3).
    pub dma_channel_low: u8,
    /// Selected 16-bit (high) DMA channel on the PC/AT (mixer 0x81 bits 5/6/7).
    pub dma_channel_high: u8,
    /// Raw mixer register 0x81 value (low + high DMA channel bits).
    pub dma_channel_register: u8,
    /// Whether the current DMA transfer is recording (device->memory) rather than playback.
    pub dma_is_recording: bool,
    /// 8-bit IRQ pending flag.
    pub irq_pending_8bit: bool,
    /// 16-bit IRQ pending flag.
    pub irq_pending_16bit: bool,
}}

impl Default for Sb16DspState {
    fn default() -> Self {
        Self {
            reset_active: false,
            command: 0,
            params_needed: 0,
            input_buffer: Vec::new(),
            output_buffer: VecDeque::new(),
            test_register: 0,
            speaker_enabled: false,
            rate_clock_hz: DEFAULT_SAMPLE_RATE,
            rate_divisor: 1,
            time_constant: 0,
            dma_active: false,
            dma_auto_init: false,
            dma_format: DMA_FORMAT_UNSIGNED_8_MONO,
            programmed_block_size: RESET_BLOCK_BYTES,
            block_size_16bit: 0,
            dma_bytes_remaining: 0,
            dma_channel: 3,
            dma_channel_low: 1,
            dma_channel_high: 5,
            dma_channel_register: 0x08,
            dma_is_recording: false,
            irq_pending_8bit: false,
            irq_pending_16bit: false,
        }
    }
}

impl Sb16DspState {
    /// Sample rate of the converter.
    fn sample_rate(&self) -> Rate {
        Rate::new(self.rate_clock_hz, self.rate_divisor)
    }

    /// Returns whether a program can reach the values of the state.
    fn is_valid(&self, platform: u8) -> bool {
        let is_rate_valid = matches!(
            (self.rate_clock_hz, self.rate_divisor),
            (LOWEST_SAMPLE_RATE..=HIGHEST_SAMPLE_RATE, 1)
                | (TIME_CONSTANT_CLOCK_HZ, 1..=LARGEST_RATE_DIVISOR)
        );
        let is_low_channel = |channel| matches!(channel, 0 | 1 | 3);
        let is_high_channel = |channel| matches!(channel, 5..=7);
        let is_channel_valid = if platform == SB16_PLATFORM_PC98 {
            matches!(self.dma_channel, 0 | 3)
        } else if dma_format_is_16bit(self.dma_format) {
            is_high_channel(self.dma_channel)
        } else {
            is_low_channel(self.dma_channel)
        };
        is_rate_valid
            && is_channel_valid
            && is_low_channel(self.dma_channel_low)
            && is_high_channel(self.dma_channel_high)
            && self.dma_format <= DMA_FORMAT_FLAGS
            && (1..=LARGEST_PROGRAMMED_BLOCK_BYTES).contains(&self.programmed_block_size)
            && self.block_size_16bit <= LARGEST_DMA_BLOCK_BYTES
            && self.dma_bytes_remaining <= LARGEST_DMA_BLOCK_BYTES
            && self.input_buffer.len() + usize::from(self.params_needed) <= MOST_COMMAND_PARAMETERS
    }
}

save_state::runtime_state! {
/// Authoritative CT1745 mixer state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sb16MixerState {
    /// Latched mixer register address.
    pub address: u8,
    /// Raw register values.
    pub registers: Box<[u8]>,
}}

impl Default for Sb16MixerState {
    fn default() -> Self {
        Self {
            address: 0,
            registers: mixer_default_registers().to_vec().into_boxed_slice(),
        }
    }
}

save_state::runtime_state! {
/// Authoritative Sound Blaster register and DSP state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundBlaster16State {
    /// I/O base address (default 0xD2).
    pub base_port: u16,
    /// IRQ line the merged interrupt is asserted on (default 5).
    pub irq_line: u8,
    /// Whether the merged IRQ output is currently asserted.
    pub irq_asserted: bool,
    /// DSP state.
    pub dsp: Sb16DspState,
    /// Mixer state.
    pub mixer: Sb16MixerState,
}}

impl Default for SoundBlaster16State {
    fn default() -> Self {
        Self {
            base_port: 0xD2,
            irq_line: 5,
            irq_asserted: false,
            dsp: Sb16DspState::default(),
            mixer: Sb16MixerState::default(),
        }
    }
}

/// Actions emitted by the SB16 device for the bus to apply.
#[derive(Clone, Copy)]
pub enum SoundboardSb16Action {
    /// Schedule a timer to fire at the given cycle.
    ScheduleTimer {
        /// Timer event kind.
        kind: SoundboardSb16Timer,
        /// CPU cycle at which the timer should fire.
        fire_cycle: u64,
    },
    /// Cancel a previously scheduled timer.
    CancelTimer {
        /// Timer event kind.
        kind: SoundboardSb16Timer,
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
    /// Request a DMA transfer from system memory.
    StartDma {
        /// DMA channel number.
        channel: u8,
    },
    /// Cancel DMA transfer scheduling.
    StopDma,
}

impl save_state::StateEncode for SoundboardSb16Action {
    fn encode_state(&self, output: &mut Vec<u8>) {
        let (tag, value, fire_cycle): (u8, u8, u64) = match *self {
            Self::ScheduleTimer { kind, fire_cycle } => (0, kind as u8, fire_cycle),
            Self::CancelTimer { kind } => (1, kind as u8, 0),
            Self::AssertIrq { irq } => (2, irq, 0),
            Self::DeassertIrq { irq } => (3, irq, 0),
            Self::StartDma { channel } => (4, channel, 0),
            Self::StopDma => (5, 0, 0),
        };
        save_state::StateEncode::encode_state(&tag, output);
        save_state::StateEncode::encode_state(&value, output);
        save_state::StateEncode::encode_state(&fire_cycle, output);
    }
}

impl save_state::StateDecode for SoundboardSb16Action {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        let tag = <u8 as save_state::StateDecode>::decode_state(decoder)?;
        let value = <u8 as save_state::StateDecode>::decode_state(decoder)?;
        let fire_cycle = <u64 as save_state::StateDecode>::decode_state(decoder)?;
        match tag {
            0 => Ok(Self::ScheduleTimer {
                kind: match value {
                    0 => SoundboardSb16Timer::OplTimerA,
                    1 => SoundboardSb16Timer::OplTimerB,
                    _ => return Err(save_state::StateDecodeError::InvalidTag),
                },
                fire_cycle,
            }),
            1 => Ok(Self::CancelTimer {
                kind: match value {
                    0 => SoundboardSb16Timer::OplTimerA,
                    1 => SoundboardSb16Timer::OplTimerB,
                    _ => return Err(save_state::StateDecodeError::InvalidTag),
                },
            }),
            2 => Ok(Self::AssertIrq { irq: value }),
            3 => Ok(Self::DeassertIrq { irq: value }),
            4 => Ok(Self::StartDma { channel: value }),
            5 => Ok(Self::StopDma),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

save_state::runtime_state! {
/// Complete Sound Blaster 16 synthesis and streaming state.
#[derive(Clone)]
pub struct SoundBlaster16RuntimeState {
    board: SoundBlaster16State,
    opl3: Ymf262RuntimeState,
    converter: DspConverter,
    pending_dsp_actions: Vec<SoundboardSb16Action>,
}}

fn dsp_params_needed(cmd: u8) -> u8 {
    match cmd {
        0x02 => 1,        // Get ASP version
        0x04 => 1,        // Set ASP mode register
        0x05 => 2,        // Set ASP codec param
        0x0E => 2,        // Write ASP register
        0x0F => 1,        // Read ASP register
        0x10 => 1,        // 8-bit direct DAC
        0x14 => 2,        // 8-bit DMA single (length_lo, length_hi)
        0x16 | 0x17 => 2, // 2-bit ADPCM
        0x1C => 0,        // 8-bit auto-init
        0x24 => 2,        // 8-bit DMA single input (length_lo, length_hi)
        0x2C => 0,        // 8-bit auto-init input
        0x40 => 1,        // Set time constant
        0x41 | 0x42 => 2, // Set sample rate (rate_hi, rate_lo)
        0x48 => 2,        // Set block size (size_lo, size_hi)
        0x74..=0x77 => 2, // 4-bit ADPCM
        0x7D..=0x7F => 0, // ADPCM auto-init
        0x80 => 2,        // Pause DAC duration
        0x90 => 0,        // 8-bit high-speed auto-init
        0x91 => 0,        // 8-bit high-speed DMA single
        0xB0..=0xBF => 3, // 16-bit DMA (mode, length_lo, length_hi)
        0xC0..=0xCF => 3, // 8-bit DMA (mode, length_lo, length_hi)
        0xD0 => 0,        // Pause 8-bit DMA
        0xD1 => 0,        // Speaker on
        0xD3 => 0,        // Speaker off
        0xD4 => 0,        // Continue 8-bit DMA
        0xD5 => 0,        // Pause 16-bit DMA
        0xD6 => 0,        // Continue 16-bit DMA
        0xD8 => 0,        // Get speaker status
        0xD9 => 0,        // Exit 16-bit auto-init
        0xDA => 0,        // Exit 8-bit auto-init
        0xE0 => 1,        // DSP identification
        0xE1 => 0,        // Get version
        0xE3 => 0,        // Get copyright
        0xE4 => 1,        // Write test register
        0xE8 => 0,        // Read test register
        0xF2 => 0,        // Force 8-bit IRQ
        0xF3 => 0,        // Force 16-bit IRQ
        _ => 0,           // Unknown commands take no params
    }
}

/// DMA transfer of one sample frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sb16DmaRequest {
    /// DMA channel.
    pub channel: usize,
    /// Number of bytes.
    pub byte_count: usize,
    /// Whether the address and count registers of the channel count 16-bit words.
    pub counts_words: bool,
    /// Bytes that a recording stores in memory. A playback reads the bytes.
    pub recorded_data: Option<[u8; LARGEST_FRAME_BYTES]>,
}

/// Creative Sound Blaster 16, specialized at compile time for `PLATFORM`
/// (one of [`SB16_PLATFORM_PC98`] or [`SB16_PLATFORM_ISA_AT`]).
pub struct SoundBlaster16<const PLATFORM: u8> {
    /// Current device state (saveable).
    pub state: SoundBlaster16State,
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    opl3: OpnFm<Ymf262>,
    converter: DspConverter,
    pending_dsp_actions: Vec<SoundboardSb16Action>,
    action_buffer: Vec<SoundboardSb16Action>,
}

impl<const PLATFORM: u8> SoundBlaster16<PLATFORM> {
    /// Interrupt lines that the mixer selects.
    const IRQ_LINES: [u8; 4] = if PLATFORM == SB16_PLATFORM_ISA_AT {
        [9, 5, 7, 10]
    } else {
        [3, 10, 12, 5]
    };

    /// Creates a new SB16 sound board specialized for `PLATFORM`.
    pub fn new(cpu_clock_hz: u32) -> Self {
        let mut state = SoundBlaster16State::default();
        if PLATFORM == SB16_PLATFORM_ISA_AT {
            // Standard PC/AT SB16 power-on: IRQ 5, 8-bit DMA 1, 16-bit DMA 5.
            state.dsp.dma_channel_low = 1;
            state.dsp.dma_channel_high = 5;
            state.dsp.dma_channel = 1;
            state.mixer.registers[0x80] = AT_MIXER_IRQ_5;
            state.mixer.registers[0x81] = AT_MIXER_DMA_1_AND_5;
        }

        let cycle_clock = Clock::new(Rate::from_hertz(cpu_clock_hz));
        let converter = DspConverter::new(cycle_clock, state.dsp.sample_rate());
        let mut board = Self {
            state,
            cycle_clock,
            opl3: OpnFm::new(cpu_clock_hz, YMF262_CLOCK_HZ),
            converter,
            pending_dsp_actions: Vec::new(),
            action_buffer: Vec::new(),
        };
        board.apply_mixer_irq_config();
        board.apply_mixer_dma_config();
        board.apply_gains(0);
        board
    }

    /// Captures complete OPL3, DSP and mixer state.
    pub fn capture_state(&self) -> SoundBlaster16RuntimeState {
        SoundBlaster16RuntimeState {
            board: self.state.clone(),
            opl3: self.opl3.capture_state(),
            converter: self.converter.clone(),
            pending_dsp_actions: self.pending_dsp_actions.clone(),
        }
    }

    /// Restores complete audio state without resetting the OPL3 or DSP.
    pub fn restore_state(
        &mut self,
        state: SoundBlaster16RuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        let board = &state.board;
        if !board.dsp.is_valid(PLATFORM)
            || board.mixer.registers.len() != self.state.mixer.registers.len()
            || !Self::IRQ_LINES.contains(&board.irq_line)
        {
            return Err(save_state::StateValidationError::new(
                "Sound Blaster 16 state is invalid",
            ));
        }
        self.opl3.validate_state(&state.opl3)?;
        self.converter.validate_state(
            &state.converter,
            board.dsp.sample_rate(),
            board.dsp.dma_format,
            Self::transfer_bytes(&board.dsp),
        )?;
        self.opl3.restore_state(state.opl3)?;
        self.converter.replace_state(state.converter)?;
        self.state = state.board;
        self.pending_dsp_actions = state.pending_dsp_actions;
        self.action_buffer.clear();
        Ok(())
    }

    /// Returns the I/O base port.
    pub fn base_port(&self) -> u16 {
        self.state.base_port
    }

    /// Reads the OPL3 status register.
    pub fn read_opl3_status(&mut self, current_cycle: u64) -> u8 {
        self.opl3.read_status(current_cycle)
    }

    /// Writes the OPL3 low-bank address latch.
    pub fn write_opl3_address_lo(&mut self, value: u8, current_cycle: u64) {
        self.opl3.write_address(value, current_cycle);
    }

    /// Writes OPL3 data to the latched register of either bank.
    pub fn write_opl3_data(&mut self, value: u8, current_cycle: u64) {
        self.opl3.write_data(value, current_cycle);
    }

    /// Writes the OPL3 high-bank address latch.
    pub fn write_opl3_address_hi(&mut self, value: u8, current_cycle: u64) {
        self.opl3.write_address_hi(value, current_cycle);
    }

    /// Repeats the last sample frame up to `current_cycle` while no transfer is active.
    fn sync_converter(&mut self, current_cycle: u64) {
        if !self.state.dsp.dma_active {
            self.converter
                .hold_until(self.cycle_clock.time(current_cycle));
        }
    }

    /// Passes the volumes of the mixer to the OPL3 and the converter.
    fn apply_gains(&mut self, current_cycle: u64) {
        let registers = &self.state.mixer.registers;
        let volumes = |left: usize, right: usize| {
            [
                mixer_volume_scale(registers[left]) * mixer_volume_scale(registers[0x30]),
                mixer_volume_scale(registers[right]) * mixer_volume_scale(registers[0x31]),
            ]
        };
        let opl3_gain = volumes(0x34, 0x35);
        let voice_gain = volumes(0x32, 0x33);
        self.opl3.set_fm_gain(opl3_gain, current_cycle);
        self.sync_converter(current_cycle);
        self.converter.set_gain(voice_gain, current_cycle);
    }

    /// Writes to the DSP reset port.
    pub fn write_dsp_reset(&mut self, value: u8, current_cycle: u64) {
        self.sync_converter(current_cycle);
        if value == 0xC6 {
            // Special reset used by Creative's PC-98 driver for ASP detection.
            // Clears output buffer, pending interrupts and command state, but
            // does NOT push 0xAA and does NOT block subsequent commands.
            self.state.dsp.output_buffer.clear();
            self.state.dsp.command = 0;
            self.state.dsp.params_needed = 0;
            self.state.dsp.input_buffer.clear();
            self.clear_dsp_interrupts();
            if self.state.dsp.dma_active {
                self.state.dsp.dma_active = false;
                self.pending_dsp_actions.push(SoundboardSb16Action::StopDma);
            }
        } else if value & 1 != 0 {
            // Enter reset
            self.state.dsp.reset_active = true;
            self.state.dsp.command = 0;
            self.state.dsp.params_needed = 0;
            self.state.dsp.input_buffer.clear();
            self.state.dsp.output_buffer.clear();
            self.state.dsp.speaker_enabled = false;
            self.state.dsp.programmed_block_size = RESET_BLOCK_BYTES;
            self.clear_dsp_interrupts();
            self.converter.reset(current_cycle);
            if self.state.dsp.dma_active {
                self.state.dsp.dma_active = false;
                self.pending_dsp_actions.push(SoundboardSb16Action::StopDma);
            }
        } else if self.state.dsp.reset_active {
            // Exit reset: push ready byte
            self.state.dsp.reset_active = false;
            self.state.dsp.output_buffer.push_back(0xAA);
        }
    }

    /// Clears the pending 8-bit and 16-bit interrupts of the DSP.
    fn clear_dsp_interrupts(&mut self) {
        self.state.dsp.irq_pending_8bit = false;
        self.state.dsp.irq_pending_16bit = false;
        self.update_merged_irq();
    }

    /// Reads the DSP reset port.
    pub fn read_dsp_reset(&self) -> u8 {
        0xFF
    }

    /// Writes a command or parameter byte to the DSP.
    pub fn write_dsp_command(&mut self, value: u8, current_cycle: u64) {
        if self.state.dsp.reset_active {
            return;
        }

        if self.state.dsp.params_needed > 0 {
            self.state.dsp.input_buffer.push(value);
            self.state.dsp.params_needed -= 1;
            if self.state.dsp.params_needed == 0 {
                self.execute_dsp_command(current_cycle);
            }
        } else {
            self.state.dsp.command = value;
            self.state.dsp.input_buffer.clear();
            let needed = dsp_params_needed(value);
            if needed > 0 {
                self.state.dsp.params_needed = needed;
            } else {
                self.execute_dsp_command(current_cycle);
            }
        }
    }

    /// Reads data from the DSP output buffer.
    pub fn read_dsp_data(&mut self) -> u8 {
        self.state.dsp.output_buffer.pop_front().unwrap_or(0xFF)
    }

    /// Reads the DSP write status (bit 7 = not ready to accept data).
    pub fn read_dsp_write_status(&self) -> u8 {
        // Always ready
        0x00
    }

    /// Reads the DSP read-buffer status for 8-bit mode, clearing 8-bit IRQ.
    pub fn read_dsp_status_8bit(&mut self) -> u8 {
        self.state.dsp.irq_pending_8bit = false;
        self.update_merged_irq();
        if self.state.dsp.output_buffer.is_empty() {
            0x00
        } else {
            0x80
        }
    }

    /// Reads the DSP read-buffer status for 16-bit mode, clearing 16-bit IRQ.
    pub fn read_dsp_status_16bit(&mut self) -> u8 {
        self.state.dsp.irq_pending_16bit = false;
        self.update_merged_irq();
        if self.state.dsp.output_buffer.is_empty() {
            0x00
        } else {
            0x80
        }
    }

    fn execute_dsp_command(&mut self, current_cycle: u64) {
        self.sync_converter(current_cycle);
        let cmd = self.state.dsp.command;
        let params = &self.state.dsp.input_buffer;

        match cmd {
            // Get ASP version (stub)
            0x02 => {}

            // Set ASP mode register (stub)
            0x04 => {
                self.state.dsp.output_buffer.clear();
                self.state.dsp.output_buffer.push_back(0xFF);
            }

            // Set ASP codec param (stub)
            0x05 => {}

            // Write ASP register (stub)
            0x0E => {}

            // Read ASP register (stub)
            0x0F => {
                self.state.dsp.output_buffer.clear();
                self.state.dsp.output_buffer.push_back(0x00);
            }

            // 8-bit direct DAC output (PIO)
            0x10 if !params.is_empty() => {
                self.converter
                    .write_direct(unsigned_level(params[0]), current_cycle);
            }

            // 8-bit DMA single output or input
            0x14 | 0x24 if params.len() >= 2 => {
                let length = params[0] as u32 | ((params[1] as u32) << 8);
                self.start_dma(
                    DMA_FORMAT_UNSIGNED_8_MONO,
                    length + 1,
                    false,
                    cmd == 0x24,
                    current_cycle,
                );
            }

            // 8-bit auto-init DMA output or input
            0x1C | 0x2C | 0x90 => {
                self.start_dma(
                    DMA_FORMAT_UNSIGNED_8_MONO,
                    self.state.dsp.programmed_block_size,
                    true,
                    cmd == 0x2C,
                    current_cycle,
                );
            }

            // 8-bit high-speed DMA single output
            0x91 => {
                self.start_dma(
                    DMA_FORMAT_UNSIGNED_8_MONO,
                    self.state.dsp.programmed_block_size,
                    false,
                    false,
                    current_cycle,
                );
            }

            // Set time constant
            0x40 if !params.is_empty() => {
                let time_constant = params[0];
                self.state.dsp.time_constant = time_constant;
                self.set_sample_rate(
                    TIME_CONSTANT_CLOCK_HZ,
                    LARGEST_RATE_DIVISOR - u32::from(time_constant),
                );
            }

            // Set output/input sampling rate
            0x41 | 0x42 if params.len() >= 2 => {
                let rate = ((params[0] as u32) << 8) | params[1] as u32;
                if rate > 0 {
                    self.set_sample_rate(rate.max(LOWEST_SAMPLE_RATE), 1);
                }
            }

            // Set block size
            0x48 if params.len() >= 2 => {
                self.state.dsp.programmed_block_size =
                    (params[0] as u32 | ((params[1] as u32) << 8)) + 1;
            }

            // Pause DAC duration (stub)
            0x80 => {}

            // SB16-style 16-bit DMA (0xB0-0xBF)
            0xB0..=0xBF if params.len() >= 3 => {
                let auto_init = cmd & 0x04 != 0;
                let is_input = cmd & 0x08 != 0;
                let mode = params[0];
                let length = (params[1] as u32 | ((params[2] as u32) << 8)) + 1;
                let format = dma_format_of_mode(mode, true);
                // Length counts individual 16-bit samples (both channels
                // interleaved for stereo). Each sample is 2 bytes.
                let byte_length = length * 2;
                self.state.dsp.block_size_16bit = byte_length;
                self.start_dma(format, byte_length, auto_init, is_input, current_cycle);
            }

            // SB16-style 8-bit DMA (0xC0-0xCF)
            0xC0..=0xCF if params.len() >= 3 => {
                let auto_init = cmd & 0x04 != 0;
                let is_input = cmd & 0x08 != 0;
                let mode = params[0];
                let length = (params[1] as u32 | ((params[2] as u32) << 8)) + 1;
                let format = dma_format_of_mode(mode, false);
                self.state.dsp.programmed_block_size = length;
                self.start_dma(format, length, auto_init, is_input, current_cycle);
            }

            // Pause 8-bit DMA
            0xD0 if self.state.dsp.dma_active => {
                self.state.dsp.dma_active = false;
                self.pending_dsp_actions.push(SoundboardSb16Action::StopDma);
            }

            // Speaker on
            0xD1 => {
                self.state.dsp.speaker_enabled = true;
            }

            // Speaker off
            0xD3 => {
                self.state.dsp.speaker_enabled = false;
            }

            // Continue 8-bit DMA
            0xD4 if !self.state.dsp.dma_active && self.state.dsp.dma_bytes_remaining > 0 => {
                self.continue_dma(current_cycle);
            }

            // Pause 16-bit DMA
            0xD5 if self.state.dsp.dma_active => {
                self.state.dsp.dma_active = false;
                self.pending_dsp_actions.push(SoundboardSb16Action::StopDma);
            }

            // Continue 16-bit DMA
            0xD6 if !self.state.dsp.dma_active && self.state.dsp.dma_bytes_remaining > 0 => {
                self.continue_dma(current_cycle);
            }

            // Get speaker status
            0xD8 => {
                self.state
                    .dsp
                    .output_buffer
                    .push_back(if self.state.dsp.speaker_enabled {
                        0xFF
                    } else {
                        0x00
                    });
            }

            // Exit 16-bit auto-init
            0xD9 => {
                self.state.dsp.dma_auto_init = false;
            }

            // Exit 8-bit auto-init
            0xDA => {
                self.state.dsp.dma_auto_init = false;
            }

            // DSP identification
            0xE0 if !params.is_empty() => {
                self.state.dsp.output_buffer.push_back(!params[0]);
            }

            // Get version
            0xE1 => {
                self.state.dsp.output_buffer.push_back(DSP_VERSION_MAJOR);
                self.state.dsp.output_buffer.push_back(DSP_VERSION_MINOR);
            }

            // Get copyright string
            0xE3 => {
                for &byte in COPYRIGHT_STRING {
                    self.state.dsp.output_buffer.push_back(byte);
                }
            }

            // Write test register
            0xE4 if !params.is_empty() => {
                self.state.dsp.test_register = params[0];
            }

            // Read test register
            0xE8 => {
                self.state
                    .dsp
                    .output_buffer
                    .push_back(self.state.dsp.test_register);
            }

            // Force 8-bit IRQ
            0xF2 => {
                self.state.dsp.irq_pending_8bit = true;
                self.update_merged_irq();
            }

            // Force 16-bit IRQ
            0xF3 => {
                self.state.dsp.irq_pending_16bit = true;
                self.update_merged_irq();
            }

            _ => {}
        }

        self.state.dsp.command = 0;
        self.state.dsp.input_buffer.clear();
    }

    /// Selects the sample rate `clock_hz` / `divisor`.
    fn set_sample_rate(&mut self, clock_hz: u32, divisor: u32) {
        self.state.dsp.rate_clock_hz = clock_hz;
        self.state.dsp.rate_divisor = divisor;
        self.converter.set_rate(self.state.dsp.sample_rate());
    }

    /// Starts the transfer of a new block.
    fn start_dma(
        &mut self,
        format: u8,
        byte_length: u32,
        auto_init: bool,
        recording: bool,
        current_cycle: u64,
    ) {
        self.state.dsp.dma_format = format;
        self.state.dsp.dma_auto_init = auto_init;
        self.state.dsp.dma_is_recording = recording;
        self.state.dsp.dma_bytes_remaining = byte_length;
        if PLATFORM == SB16_PLATFORM_ISA_AT {
            // The PC/AT routes 8-bit transfers through the low channel and
            // 16-bit transfers through the high channel.
            self.state.dsp.dma_channel = if dma_format_is_16bit(format) {
                self.state.dsp.dma_channel_high
            } else {
                self.state.dsp.dma_channel_low
            };
        }
        self.converter.discard_incomplete_frame();
        self.continue_dma(current_cycle);
    }

    /// Returns whether the registers of the DMA channel count 16-bit words.
    ///
    /// The PC/AT transfers 16-bit samples on a word channel. A PC-98 program that selects a high
    /// DMA channel in the mixer writes a word address and a word count to the single controller.
    fn counts_words(dsp: &Sb16DspState) -> bool {
        dma_format_is_16bit(dsp.dma_format)
            && (PLATFORM == SB16_PLATFORM_ISA_AT
                || dsp.dma_channel_register & MIXER_HIGH_DMA_CHANNELS != 0)
    }

    /// Bytes of one DMA cycle.
    fn transfer_bytes(dsp: &Sb16DspState) -> usize {
        1 + usize::from(Self::counts_words(dsp))
    }

    /// Transfers the rest of the present block.
    fn continue_dma(&mut self, current_cycle: u64) {
        self.converter.start(current_cycle);
        self.state.dsp.dma_active = true;
        self.pending_dsp_actions
            .push(SoundboardSb16Action::StartDma {
                channel: self.state.dsp.dma_channel,
            });
    }

    /// Writes to the mixer address register.
    pub fn write_mixer_address(&mut self, value: u8) {
        self.state.mixer.address = value;
    }

    /// Reads the mixer address register.
    pub fn read_mixer_address(&self) -> u8 {
        self.state.mixer.address
    }

    /// Writes to the mixer data register.
    pub fn write_mixer_data(&mut self, value: u8, current_cycle: u64) {
        let addr = self.state.mixer.address;
        match addr {
            0x00 => {
                // Reset mixer
                self.state
                    .mixer
                    .registers
                    .copy_from_slice(&mixer_default_registers());
                if PLATFORM == SB16_PLATFORM_ISA_AT {
                    self.state.mixer.registers[0x80] = AT_MIXER_IRQ_5;
                    self.state.mixer.registers[0x81] = AT_MIXER_DMA_1_AND_5;
                }
                self.apply_mixer_irq_config();
                self.apply_mixer_dma_config();
            }
            0x80 => {
                self.state.mixer.registers[addr as usize] = value;
                self.apply_mixer_irq_config();
            }
            0x81 => {
                self.state.mixer.registers[addr as usize] = value;
                self.apply_mixer_dma_config();
            }
            // Legacy SB Pro volume mapping
            0x04 => {
                // Voice volume (old stereo packed format)
                self.state.mixer.registers[0x32] = (value & 0xF0) | 0x08;
                self.state.mixer.registers[0x33] = ((value & 0x0F) << 4) | 0x08;
                self.state.mixer.registers[addr as usize] = value;
            }
            0x0A => {
                // Mic volume (old format)
                self.state.mixer.registers[0x3A] = (value & 0x07) << 5;
                self.state.mixer.registers[addr as usize] = value;
            }
            0x22 => {
                // Master volume (old stereo packed format)
                self.state.mixer.registers[0x30] = (value & 0xF0) | 0x08;
                self.state.mixer.registers[0x31] = ((value & 0x0F) << 4) | 0x08;
                self.state.mixer.registers[addr as usize] = value;
            }
            0x26 => {
                // FM/MIDI volume (old stereo packed format)
                self.state.mixer.registers[0x34] = (value & 0xF0) | 0x08;
                self.state.mixer.registers[0x35] = ((value & 0x0F) << 4) | 0x08;
                self.state.mixer.registers[addr as usize] = value;
            }
            0x28 => {
                // CD volume (old stereo packed format)
                self.state.mixer.registers[0x36] = (value & 0xF0) | 0x08;
                self.state.mixer.registers[0x37] = ((value & 0x0F) << 4) | 0x08;
                self.state.mixer.registers[addr as usize] = value;
            }
            0x2E => {
                // Line volume (old stereo packed format)
                self.state.mixer.registers[0x38] = (value & 0xF0) | 0x08;
                self.state.mixer.registers[0x39] = ((value & 0x0F) << 4) | 0x08;
                self.state.mixer.registers[addr as usize] = value;
            }
            _ => {
                self.state.mixer.registers[addr as usize] = value;
            }
        }
        self.apply_gains(current_cycle);
    }

    /// Reads from the mixer data register.
    pub fn read_mixer_data(&self) -> u8 {
        let addr = self.state.mixer.address;
        match addr {
            0x80 => {
                // IRQ config readback (IRQ line -> mixer register value).
                if PLATFORM == SB16_PLATFORM_ISA_AT {
                    match self.state.irq_line {
                        9 => 0x01,
                        5 => 0x02,
                        7 => 0x04,
                        10 => 0x08,
                        _ => 0x00,
                    }
                } else {
                    match self.state.irq_line {
                        3 => 0x01,
                        10 => 0x02,
                        12 => 0x04,
                        5 => 0x08,
                        _ => 0x00,
                    }
                }
            }
            0x81 => {
                // DMA config readback.
                self.state.mixer.registers[addr as usize]
            }
            0x82 => {
                // IRQ pending status
                let mut status = 0u8;
                if self.state.dsp.irq_pending_8bit {
                    status |= 0x01;
                }
                if self.state.dsp.irq_pending_16bit {
                    status |= 0x02;
                }
                status
            }
            _ => self.state.mixer.registers[addr as usize],
        }
    }

    /// Recomputes the IRQ line from mixer register 0x80 for the current platform.
    fn apply_mixer_irq_config(&mut self) {
        let value = self.state.mixer.registers[0x80];
        self.state.irq_line = if PLATFORM == SB16_PLATFORM_ISA_AT {
            match value & 0x0F {
                0x01 => 9, // ISA IRQ 2 is wired to IRQ 9
                0x02 => 5,
                0x04 => 7,
                0x08 => 10,
                _ => self.state.irq_line,
            }
        } else {
            match value & 0x0F {
                0x01 => 3,  // ISA IRQ 2 -> PC-98 IRQ 3
                0x02 => 10, // ISA IRQ 5 -> PC-98 IRQ 10
                0x04 => 12, // ISA IRQ 7 -> PC-98 IRQ 12
                0x08 => 5,  // ISA IRQ 10 -> PC-98 IRQ 5
                _ => self.state.irq_line,
            }
        };
    }

    /// Recomputes the DMA channels from mixer register 0x81 for the current platform.
    fn apply_mixer_dma_config(&mut self) {
        let value = self.state.mixer.registers[0x81];
        if PLATFORM == SB16_PLATFORM_ISA_AT {
            self.state.dsp.dma_channel_register = value;
            // Low (8-bit) channel select: bits 0/1/3 -> channel 0/1/3.
            if value & 0x01 != 0 {
                self.state.dsp.dma_channel_low = 0;
            } else if value & 0x02 != 0 {
                self.state.dsp.dma_channel_low = 1;
            } else if value & 0x08 != 0 {
                self.state.dsp.dma_channel_low = 3;
            }
            // High (16-bit) channel select: bits 5/6/7 -> channel 5/6/7.
            if value & 0x20 != 0 {
                self.state.dsp.dma_channel_high = 5;
            } else if value & 0x40 != 0 {
                self.state.dsp.dma_channel_high = 6;
            } else if value & 0x80 != 0 {
                self.state.dsp.dma_channel_high = 7;
            }
        } else {
            // Reserved bits 2 and 4 are masked off. The result is stored for
            // high-DMA detection during 16-bit transfers, and both low and
            // high channels collapse onto PC-98 DMA channel 0 or 3.
            let masked = value & !0x14;
            let counted_words = Self::counts_words(&self.state.dsp);
            self.state.dsp.dma_channel_register = masked;
            if Self::counts_words(&self.state.dsp) != counted_words {
                // A word cycle does not fit into a frame with an odd number of bytes.
                self.converter.discard_incomplete_frame();
            }
            if masked & 0x21 != 0 {
                self.state.dsp.dma_channel = 0;
            }
            if masked & 0xCA != 0 {
                self.state.dsp.dma_channel = 3;
            }
        }
    }

    fn update_merged_irq(&mut self) {
        let dsp_irq = self.state.dsp.irq_pending_8bit || self.state.dsp.irq_pending_16bit;
        let merged = self.opl3.irq_asserted() || dsp_irq;
        if merged != self.state.irq_asserted {
            self.state.irq_asserted = merged;
            if merged {
                self.pending_dsp_actions
                    .push(SoundboardSb16Action::AssertIrq {
                        irq: self.state.irq_line,
                    });
            } else {
                self.pending_dsp_actions
                    .push(SoundboardSb16Action::DeassertIrq {
                        irq: self.state.irq_line,
                    });
            }
        }
    }

    /// Notifies the OPL3 chip that a timer has expired.
    pub fn timer_expired(&mut self, timer_id: u32, current_cycle: u64) {
        self.opl3.timer_expired(timer_id, current_cycle);
    }

    /// Returns the CPU cycle of the next DMA transfer while a transfer is active.
    pub fn next_dma_cycle(&self) -> Option<u64> {
        self.state
            .dsp
            .dma_active
            .then(|| self.converter.next_sample_cycle())
    }

    /// Returns the DMA transfer of the next sample frame when its time is at or before
    /// `current_cycle`.
    pub fn dma_request(&self, current_cycle: u64) -> Option<Sb16DmaRequest> {
        let dsp = &self.state.dsp;
        if !dsp.dma_active || !self.converter.is_sample_due(current_cycle) {
            return None;
        }
        Some(Sb16DmaRequest {
            channel: usize::from(dsp.dma_channel),
            byte_count: self.converter.missing_bytes(dsp.dma_format),
            counts_words: Self::counts_words(dsp),
            recorded_data: dsp.dma_is_recording.then(|| silent_frame(dsp.dma_format)),
        })
    }

    /// Completes the transfer of [`Self::dma_request`].
    ///
    /// `data` holds the transferred bytes. The DMA controller transfers less than requested in
    /// verify mode or while its channel is masked. Only the transferred bytes count for the block
    /// of the DSP.
    pub fn complete_dma_request(&mut self, data: &[u8], current_cycle: u64) {
        let dsp = &mut self.state.dsp;
        if dsp.dma_is_recording {
            self.converter.hold();
        } else {
            self.converter.play(dsp.dma_format, data, current_cycle);
        }
        dsp.dma_bytes_remaining = dsp.dma_bytes_remaining.saturating_sub(data.len() as u32);
        if dsp.dma_bytes_remaining == 0 {
            self.dma_block_complete();
        }
    }

    /// Ends the present block with its interrupt. An auto-init transfer starts the next block.
    fn dma_block_complete(&mut self) {
        let is_16bit = dma_format_is_16bit(self.state.dsp.dma_format);
        // Fire IRQ
        if is_16bit {
            self.state.dsp.irq_pending_16bit = true;
        } else {
            self.state.dsp.irq_pending_8bit = true;
        }
        self.update_merged_irq();

        if self.state.dsp.dma_auto_init {
            // Restart block
            self.state.dsp.dma_bytes_remaining = if is_16bit {
                self.state.dsp.block_size_16bit
            } else {
                self.state.dsp.programmed_block_size
            };
        } else {
            // Stop DMA
            self.state.dsp.dma_bytes_remaining = 0;
            self.state.dsp.dma_active = false;
            self.pending_dsp_actions.push(SoundboardSb16Action::StopDma);
        }
    }

    /// Drains pending actions from OPL3 and DSP.
    pub fn drain_actions(&mut self) -> &[SoundboardSb16Action] {
        self.action_buffer.clear();

        let was_merged = self.state.irq_asserted;

        for action in self.opl3.drain_timers() {
            self.action_buffer.push(match *action {
                FmTimerAction::Schedule {
                    timer_id,
                    fire_cycle,
                } => SoundboardSb16Action::ScheduleTimer {
                    kind: opl_timer(timer_id),
                    fire_cycle,
                },
                FmTimerAction::Cancel { timer_id } => SoundboardSb16Action::CancelTimer {
                    kind: opl_timer(timer_id),
                },
            });
        }
        self.opl3.take_irq_change();

        // Drain DSP actions
        self.action_buffer.append(&mut self.pending_dsp_actions);

        // Update merged IRQ
        let dsp_irq = self.state.dsp.irq_pending_8bit || self.state.dsp.irq_pending_16bit;
        let merged = self.opl3.irq_asserted() || dsp_irq;
        if merged != was_merged {
            self.state.irq_asserted = merged;
            if merged {
                self.action_buffer.push(SoundboardSb16Action::AssertIrq {
                    irq: self.state.irq_line,
                });
            } else {
                self.action_buffer.push(SoundboardSb16Action::DeassertIrq {
                    irq: self.state.irq_line,
                });
            }
        }

        self.action_buffer.as_slice()
    }

    /// Writes the OPL3 and DSP sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.opl3.write(mixer, gain);
        if !self.state.dsp.dma_active {
            self.converter.hold_until(mixer.block_end());
        }
        self.converter.write(mixer, gain);
    }

    /// Creates a snapshot of the current state.
    pub fn save_state(&self) -> SoundBlaster16State {
        self.state.clone()
    }
}

/// Returns the timer of an OPL3 timer number (0 = timer A, 1 = timer B).
fn opl_timer(timer_id: u8) -> SoundboardSb16Timer {
    if timer_id == 0 {
        SoundboardSb16Timer::OplTimerA
    } else {
        SoundboardSb16Timer::OplTimerB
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

    const CPU_CLOCK_HZ: u32 = 8_000_000;
    /// Cycles of a block of 5 ms.
    const BLOCK_CYCLES: u64 = 40_000;

    fn make_sb16() -> SoundBlaster16<SB16_PLATFORM_PC98> {
        SoundBlaster16::new(CPU_CLOCK_HZ)
    }

    /// Plays one block up to `end` and returns its interleaved output.
    fn play_block<const PLATFORM: u8>(
        sb16: &mut SoundBlaster16<PLATFORM>,
        mixer: &mut StereoMixer,
        end: u64,
    ) -> Vec<f32> {
        mixer.open_block(sb16.cycle_clock.time(end));
        sb16.write(mixer, 1.0);
        let mut output = vec![0.0; 1 << 16];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Starts a note with a silent modulator and a carrier with a full level and the fastest attack
    /// on channel 0.
    fn start_opl3_note(sb16: &mut SoundBlaster16<SB16_PLATFORM_PC98>, cycle: u64) {
        for (register, value) in [
            (0x40, 0x3F),
            (0x23, 0x21),
            (0x43, 0x00),
            (0x63, 0xF0),
            (0x83, 0x0F),
            (0xC0, 0x30),
            (0xA0, 0x98),
            (0xB0, 0x35),
        ] {
            sb16.write_opl3_address_lo(register, cycle);
            sb16.write_opl3_data(value, cycle);
        }
    }

    /// Returns the output frames between an OPL3 key-on and the first audible
    /// sample after `warmup_frames` audio frames of 60 Hz.
    fn opl3_key_on_delay(warmup_frames: u64) -> usize {
        const FRAME_CYCLES: u64 = 133_333;
        let mut sb16 = make_sb16();
        let mut mixer = StereoMixer::default();
        for frame in 1..=warmup_frames {
            play_block(&mut sb16, &mut mixer, frame * FRAME_CYCLES);
        }
        start_opl3_note(&mut sb16, warmup_frames * FRAME_CYCLES);
        let mut output = Vec::new();
        for frame in 1..=10 {
            let end = (warmup_frames + frame) * FRAME_CYCLES;
            output.extend(play_block(&mut sb16, &mut mixer, end));
        }
        output
            .iter()
            .position(|sample| sample.abs() > 0.01)
            .expect("the note is audible")
            / 2
    }

    #[test]
    fn opl3_note_sounds_from_its_first_block_on() {
        let mut sb16 = make_sb16();
        let mut mixer = StereoMixer::default();
        start_opl3_note(&mut sb16, 0);
        let peaks = [1, 2, 3, 4].map(|block| {
            play_block(&mut sb16, &mut mixer, block * BLOCK_CYCLES)
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
        });
        assert!(peaks[1] > 0.01);
        assert!((peaks[3] - peaks[1]).abs() < peaks[1] * 0.1, "{peaks:?}");
    }

    #[test]
    fn opl3_output_delay_is_constant_over_the_playing_time() {
        let expected = opl3_key_on_delay(0);
        for warmup_frames in [1, 60, 3_600] {
            let delay = opl3_key_on_delay(warmup_frames);
            assert!(
                delay.abs_diff(expected) <= 1,
                "{delay} frames instead of {expected} after {warmup_frames} audio frames"
            );
        }
    }

    #[test]
    fn dsp_reset_returns_ready_byte() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_reset(0x01, 0);
        sb16.write_dsp_reset(0x00, 0);
        assert_eq!(sb16.read_dsp_data(), 0xAA);
    }

    #[test]
    fn dsp_version_returns_4_12() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xE1, 0);
        assert_eq!(sb16.read_dsp_data(), DSP_VERSION_MAJOR);
        assert_eq!(sb16.read_dsp_data(), DSP_VERSION_MINOR);
    }

    #[test]
    fn dsp_id_returns_complement() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xE0, 0);
        sb16.write_dsp_command(0x55, 0);
        assert_eq!(sb16.read_dsp_data(), !0x55);
    }

    #[test]
    fn dsp_test_register_round_trip() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xE4, 0);
        sb16.write_dsp_command(0xAB, 0);
        sb16.write_dsp_command(0xE8, 0);
        assert_eq!(sb16.read_dsp_data(), 0xAB);
    }

    #[test]
    fn dsp_speaker_on_off() {
        let mut sb16 = make_sb16();
        assert!(!sb16.state.dsp.speaker_enabled);
        sb16.write_dsp_command(0xD1, 0);
        assert!(sb16.state.dsp.speaker_enabled);
        sb16.write_dsp_command(0xD3, 0);
        assert!(!sb16.state.dsp.speaker_enabled);
    }

    #[test]
    fn dsp_speaker_status() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xD1, 0);
        sb16.write_dsp_command(0xD8, 0);
        assert_eq!(sb16.read_dsp_data(), 0xFF);

        sb16.write_dsp_command(0xD3, 0);
        sb16.write_dsp_command(0xD8, 0);
        assert_eq!(sb16.read_dsp_data(), 0x00);
    }

    #[test]
    fn dsp_set_sample_rate() {
        let mut sb16 = make_sb16();
        // Set rate to 44100 (0xAC44)
        sb16.write_dsp_command(0x41, 0);
        sb16.write_dsp_command(0xAC, 0);
        sb16.write_dsp_command(0x44, 0);
        assert_eq!(sb16.state.dsp.sample_rate(), Rate::from_hertz(44_100));
    }

    #[test]
    fn dsp_set_time_constant() {
        let mut sb16 = make_sb16();
        // TC = 211 -> rate = 1000000 / (256 - 211) = 22222.2
        sb16.write_dsp_command(0x40, 0);
        sb16.write_dsp_command(211, 0);
        assert_eq!(
            sb16.state.dsp.sample_rate(),
            Rate::new(1_000_000, 256 - 211)
        );
    }

    #[test]
    fn dsp_set_block_size() {
        let mut sb16 = make_sb16();
        // Block size = 0x07FF + 1 = 2048
        sb16.write_dsp_command(0x48, 0);
        sb16.write_dsp_command(0xFF, 0);
        sb16.write_dsp_command(0x07, 0);
        assert_eq!(sb16.state.dsp.programmed_block_size, 2048);
    }

    #[test]
    fn mixer_reset_restores_defaults() {
        let mut sb16 = make_sb16();
        sb16.write_mixer_address(0x30);
        sb16.write_mixer_data(0x00, 0);
        assert_eq!(sb16.state.mixer.registers[0x30], 0x00);

        sb16.write_mixer_address(0x00);
        sb16.write_mixer_data(0x00, 0);
        assert_eq!(sb16.state.mixer.registers[0x30], 0xC0);
    }

    #[test]
    fn mixer_register_round_trip() {
        let mut sb16 = make_sb16();
        sb16.write_mixer_address(0x32);
        sb16.write_mixer_data(0xA8, 0);
        sb16.write_mixer_address(0x32);
        assert_eq!(sb16.read_mixer_data(), 0xA8);
    }

    #[test]
    fn mixer_irq_config() {
        let mut sb16 = make_sb16();
        sb16.write_mixer_address(0x80);
        sb16.write_mixer_data(0x01, 0); // IRQ 3
        assert_eq!(sb16.state.irq_line, 3);

        sb16.write_mixer_address(0x80);
        sb16.write_mixer_data(0x04, 0); // ISA IRQ 7 -> PC-98 IRQ 12
        assert_eq!(sb16.state.irq_line, 12);

        sb16.write_mixer_address(0x80);
        assert_eq!(sb16.read_mixer_data(), 0x04);
    }

    #[test]
    fn mixer_dma_config() {
        let mut sb16 = make_sb16();
        sb16.write_mixer_address(0x81);
        sb16.write_mixer_data(0x01, 0); // DMA 0
        assert_eq!(sb16.state.dsp.dma_channel, 0);

        sb16.write_mixer_address(0x81);
        sb16.write_mixer_data(0x08, 0); // DMA 3
        assert_eq!(sb16.state.dsp.dma_channel, 3);

        sb16.write_mixer_address(0x81);
        assert_eq!(sb16.read_mixer_data(), 0x08);
    }

    fn make_at_sb16() -> SoundBlaster16<SB16_PLATFORM_ISA_AT> {
        SoundBlaster16::new(CPU_CLOCK_HZ)
    }

    #[test]
    fn at_power_on_defaults() {
        let sb16 = make_at_sb16();
        assert_eq!(sb16.state.irq_line, 5);
        assert_eq!(sb16.state.dsp.dma_channel_low, 1);
        assert_eq!(sb16.state.dsp.dma_channel_high, 5);
    }

    #[test]
    fn at_mixer_irq_config() {
        let mut sb16 = make_at_sb16();
        sb16.write_mixer_address(0x80);
        sb16.write_mixer_data(0x02, 0); // IRQ 5
        assert_eq!(sb16.state.irq_line, 5);

        sb16.write_mixer_address(0x80);
        sb16.write_mixer_data(0x04, 0); // IRQ 7
        assert_eq!(sb16.state.irq_line, 7);

        sb16.write_mixer_address(0x80);
        sb16.write_mixer_data(0x01, 0); // IRQ 2 -> wired to IRQ 9
        assert_eq!(sb16.state.irq_line, 9);

        sb16.write_mixer_address(0x80);
        assert_eq!(sb16.read_mixer_data(), 0x01);
    }

    #[test]
    fn at_mixer_dma_config() {
        let mut sb16 = make_at_sb16();
        sb16.write_mixer_address(0x81);
        sb16.write_mixer_data(0x22, 0); // 8-bit DMA 1 (bit 1) + 16-bit DMA 5 (bit 5)
        assert_eq!(sb16.state.dsp.dma_channel_low, 1);
        assert_eq!(sb16.state.dsp.dma_channel_high, 5);

        sb16.write_mixer_address(0x81);
        sb16.write_mixer_data(0x48, 0); // 8-bit DMA 3 (bit 3) + 16-bit DMA 6 (bit 6)
        assert_eq!(sb16.state.dsp.dma_channel_low, 3);
        assert_eq!(sb16.state.dsp.dma_channel_high, 6);

        sb16.write_mixer_address(0x81);
        assert_eq!(sb16.read_mixer_data(), 0x48);
    }

    #[test]
    fn at_selects_low_channel_for_8bit_and_high_for_16bit() {
        let mut sb16 = make_at_sb16();
        sb16.write_mixer_address(0x81);
        sb16.write_mixer_data(0x22, 0); // low = 1, high = 5

        // 8-bit auto-init DMA (0x1C) uses the low channel.
        sb16.state.dsp.programmed_block_size = 64;
        sb16.write_dsp_command(0x1C, 0);
        assert_eq!(sb16.state.dsp.dma_channel, 1);

        // 16-bit DMA (0xB0) uses the high channel.
        sb16.write_dsp_command(0xB0, 0);
        sb16.write_dsp_command(0x10, 0); // mode: 16-bit mono
        sb16.write_dsp_command(0x3F, 0); // length low
        sb16.write_dsp_command(0x00, 0); // length high
        assert_eq!(sb16.state.dsp.dma_channel, 5);
    }

    #[test]
    fn mixer_irq_pending_status() {
        let mut sb16 = make_sb16();
        sb16.state.dsp.irq_pending_8bit = true;
        sb16.write_mixer_address(0x82);
        assert_eq!(sb16.read_mixer_data(), 0x01);

        sb16.state.dsp.irq_pending_16bit = true;
        assert_eq!(sb16.read_mixer_data(), 0x03);
    }

    #[test]
    fn dsp_force_8bit_irq() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xF2, 0);
        assert!(sb16.state.dsp.irq_pending_8bit);
        assert!(sb16.state.irq_asserted);
    }

    #[test]
    fn dsp_read_status_clears_irq() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xF2, 0);
        assert!(sb16.state.dsp.irq_pending_8bit);
        sb16.read_dsp_status_8bit();
        assert!(!sb16.state.dsp.irq_pending_8bit);
    }

    #[test]
    fn dsp_copyright_string() {
        let mut sb16 = make_sb16();
        sb16.write_dsp_command(0xE3, 0);
        let mut result = Vec::new();
        while let Some(&front) = sb16.state.dsp.output_buffer.front() {
            result.push(sb16.read_dsp_data());
            if front == 0 {
                break;
            }
        }
        assert_eq!(
            &result[..result.len() - 1],
            COPYRIGHT_STRING[..COPYRIGHT_STRING.len() - 1].as_ref()
        );
    }

    /// Reset, speaker on and all volumes at their highest value.
    fn make_playing_sb16() -> SoundBlaster16<SB16_PLATFORM_PC98> {
        let mut sb16 = make_sb16();
        for register in 0x30..=0x35 {
            write_mixer(&mut sb16, register, 0xF8, 0);
        }
        write_command(&mut sb16, &[0xD1], 0);
        sb16
    }

    fn write_command<const PLATFORM: u8>(
        sb16: &mut SoundBlaster16<PLATFORM>,
        bytes: &[u8],
        cycle: u64,
    ) {
        for byte in bytes {
            sb16.write_dsp_command(*byte, cycle);
        }
    }

    fn write_mixer<const PLATFORM: u8>(
        sb16: &mut SoundBlaster16<PLATFORM>,
        register: u8,
        value: u8,
        cycle: u64,
    ) {
        sb16.write_mixer_address(register);
        sb16.write_mixer_data(value, cycle);
    }

    /// Transfers `byte` to the DSP at all ticks up to `end`. Returns the cycles of the transfers.
    fn transfer<const PLATFORM: u8>(
        sb16: &mut SoundBlaster16<PLATFORM>,
        byte: impl Fn(u64) -> u8,
        end: u64,
    ) -> Vec<u64> {
        let mut cycles = Vec::new();
        while let Some(cycle) = sb16.next_dma_cycle().filter(|cycle| *cycle <= end) {
            let request = sb16.dma_request(cycle).expect("a sample is due");
            let mut data = [0; 4];
            let data = &mut data[..request.byte_count];
            for (index, slot) in (0..).zip(data.iter_mut()) {
                *slot = byte(cycle + index);
            }
            sb16.complete_dma_request(data, cycle);
            cycles.push(cycle);
        }
        cycles
    }

    /// Plays from cycle 0 to `end` with a constant byte and returns the left side.
    fn play_constant(
        sb16: &mut SoundBlaster16<SB16_PLATFORM_PC98>,
        byte: u8,
        end: u64,
    ) -> Vec<f32> {
        transfer(sb16, |_| byte, end);
        let output = play_block(sb16, &mut StereoMixer::default(), end);
        output.into_iter().step_by(2).collect()
    }

    /// Plays a constant byte and returns the time in frames of the rise from silence to its level.
    fn rise_of_constant(sb16: &mut SoundBlaster16<SB16_PLATFORM_PC98>, byte: u8, end: u64) -> f64 {
        let output = play_constant(sb16, byte, end);
        let level = f64::from(output[output.len() - 1]);
        rise_frame(&output, level, Delay::default().frames())
    }

    /// Commands and mixer writes that use all parts of the converter.
    const SCRIPT: [(u64, &[u8]); 16] = [
        (1_000, &[0x41, 0x56, 0x22, 0xC6, 0x20, 0x4F, 0x00]),
        (60_123, &[0x40, 0xD3]),
        (90_001, &[0xD0]),
        (117_777, &[0xD4]),
        (140_000, &[0x10, 0xE0]),
        (150_500, &[0xD3]),
        (161_501, &[0xD1]),
        (175_000, &[0xDA]),
        (190_010, &[0xB0, 0x30, 0xFF, 0x00]),
        (233_333, &[0x41, 0xAC, 0x44]),
        (260_000, &[0x10, 0x20]),
        (260_300, &[0x10, 0xF0]),
        (281_111, &[0x14, 0x06, 0x00]),
        (300_123, &[0x48, 0x10, 0x00, 0x1C]),
        (340_777, &[0xD0]),
        (355_001, &[0x10, 0x60]),
    ];
    /// End of the script in cycles.
    const SCRIPT_END: u64 = 400_000;

    /// Runs the script from `start` to `end` in blocks of `block_cycles` and returns the output.
    fn play_script(
        sb16: &mut SoundBlaster16<SB16_PLATFORM_PC98>,
        mixer: &mut StereoMixer,
        [start, end]: [u64; 2],
        block_cycles: u64,
    ) -> Vec<f32> {
        let byte = |cycle: u64| (cycle / 64) as u8;
        let mut output = Vec::new();
        let mut block_end = start;
        for (event_cycle, command) in SCRIPT.into_iter().chain([(end, [].as_slice())]) {
            if !(start..=end).contains(&event_cycle) {
                continue;
            }
            while block_end + block_cycles < event_cycle {
                block_end += block_cycles;
                transfer(sb16, byte, block_end);
                output.extend(play_block(sb16, mixer, block_end));
            }
            transfer(sb16, byte, event_cycle);
            write_command(sb16, command, event_cycle);
            write_mixer(sb16, 0x32, (event_cycle / 100) as u8, event_cycle);
        }
        output.extend(play_block(sb16, mixer, end));
        output
    }

    #[test]
    fn transfers_have_exact_times_on_one_clock() {
        /// Cycle of the start.
        const START: u64 = 1_003;
        let mut sb16 = make_playing_sb16();
        // 44100 Hz, one block of 1000 samples with 8 bits
        write_command(&mut sb16, &[0x41, 0xAC, 0x44], 0);
        write_command(&mut sb16, &[0xC0, 0x00, 0xE7, 0x03], START);
        let expected = |sample: u64| START + (sample * u64::from(CPU_CLOCK_HZ)).div_ceil(44_100);
        let first = transfer(&mut sb16, |_| 0x90, 100_000);
        assert!(first.len() > 500);
        write_command(&mut sb16, &[0xD0], 100_000);
        assert_eq!(sb16.next_dma_cycle(), None);
        play_block(&mut sb16, &mut StereoMixer::default(), 150_000);

        write_command(&mut sb16, &[0xD4], 160_000);
        let second = transfer(&mut sb16, |_| 0x90, 400_000);
        assert_eq!(first.len() + second.len(), 1_000);
        assert!(!sb16.state.dsp.dma_active && sb16.state.dsp.irq_pending_8bit);
        let mut sample = 0;
        for cycle in first.into_iter().chain(second) {
            sample += 1;
            while expected(sample) + 1 < cycle {
                sample += 1;
            }
            assert!((expected(sample)..=expected(sample) + 1).contains(&cycle));
        }
    }

    #[test]
    fn long_transfer_neither_loses_nor_doubles_samples() {
        const SECONDS: u64 = 60;
        let commands: [&[u8]; 4] = [
            &[0x41, 0xAC, 0x44],
            &[0x41, 0x2B, 0x11],
            &[0x40, 211],
            &[0x40, 131],
        ];
        for (command, rate) in commands.into_iter().zip([
            Rate::from_hertz(44_100),
            Rate::from_hertz(11_025),
            Rate::new(1_000_000, 45),
            Rate::new(1_000_000, 125),
        ]) {
            let mut mixer = StereoMixer::default();
            mixer.prepare_rates(&[rate]);
            let mut sb16 = make_playing_sb16();
            write_command(&mut sb16, command, 0);
            write_command(&mut sb16, &[0xC6, 0x00, 0xFF, 0xFF], 0);
            let mut transfers = 0;
            for block in 1..=SECONDS * 100 {
                let end = block * u64::from(CPU_CLOCK_HZ) / 100;
                transfers += transfer(&mut sb16, |_| 0x80, end).len() as u64;
                play_block(&mut sb16, &mut mixer, end);
            }
            let end = sb16.cycle_clock.time(SECONDS * u64::from(CPU_CLOCK_HZ));
            assert_eq!(transfers, Clock::new(rate).ticks_until(end) - 1, "{rate:?}");
        }
    }

    #[test]
    fn stopped_transfer_holds_the_last_level() {
        const END: u64 = 800_000;
        let mut running = make_playing_sb16();
        let mut paused = make_playing_sb16();
        for sb16 in [&mut running, &mut paused] {
            write_command(sb16, &[0x41, 0xAC, 0x44, 0xC6, 0x00, 0x63, 0x00], 0);
            transfer(sb16, |_| 0xC0, 200_000);
        }
        write_command(&mut paused, &[0xD0], 200_000);
        let expected = play_constant(&mut running, 0xC0, END);
        let output = play_block(&mut paused, &mut StereoMixer::default(), END);
        assert!((expected[4_000] - 0.5).abs() < 1e-4);
        assert!(output.iter().step_by(2).eq(&expected));
    }

    #[test]
    fn converter_and_direct_output_change_at_their_exact_time() {
        const CHANGE: u64 = 100_123;
        const END: u64 = 200_000;
        let frames_per_cycle = 48_000.0 / f64::from(CPU_CLOCK_HZ);

        let mut direct = make_playing_sb16();
        write_command(&mut direct, &[0x10, 0xC0], CHANGE);
        let frame = rise_of_constant(&mut direct, 0x80, END);
        let error = frame - CHANGE as f64 * frames_per_cycle;
        assert!(error.abs() < 2e-3, "direct output: {error} frames");

        // The level changes in the middle between two samples.
        let mut converter = make_playing_sb16();
        let command = [0x41, 0xAC, 0x44, 0xC0, 0x00, 0xFF, 0x0F];
        write_command(&mut converter, &command, CHANGE);
        let first = converter.converter.next_sample_cycle();
        let frame = rise_of_constant(&mut converter, 0xC0, END);
        let half_period = 0.5 * 48_000.0 / 44_100.0;
        let error = frame + half_period - first as f64 * frames_per_cycle;
        assert!(error.abs() < 1e-2, "converter: {error} frames");
    }

    #[test]
    fn volume_acts_on_the_next_sample() {
        const CHANGE: u64 = 100_000;
        const END: u64 = 200_000;
        for (register, value) in [(0x32, 0x00), (0x30, 0x00)] {
            let mut sb16 = make_playing_sb16();
            write_mixer(&mut sb16, register, value, 0);
            write_command(&mut sb16, &[0x41, 0xAC, 0x44, 0xC6, 0x00, 0xFF, 0x0F], 0);
            transfer(&mut sb16, |_| 0xC0, CHANGE);
            let next = sb16.converter.next_sample_cycle();
            write_mixer(&mut sb16, register, 0xF8, CHANGE);
            let frame = rise_of_constant(&mut sb16, 0xC0, END);
            let error = frame + 0.5 * 48_000.0 / 44_100.0 - next as f64 * 0.006;
            assert!(error.abs() < 1e-2, "{register:02X}: {error} frames");
        }
    }

    #[test]
    fn speaker_commands_change_only_the_status() {
        const END: u64 = 200_000;
        let play = |speaker_command: u8| {
            let mut sb16 = make_playing_sb16();
            write_command(&mut sb16, &[0x41, 0xAC, 0x44, 0xC6, 0x00, 0xFF, 0x0F], 0);
            transfer(&mut sb16, |_| 0xC0, END / 2);
            write_command(&mut sb16, &[speaker_command], END / 2);
            play_constant(&mut sb16, 0xC0, END)
        };
        let speaker_off = play(0xD3);
        assert!((speaker_off[speaker_off.len() - 1] - 0.5).abs() < 1e-3);
        assert_eq!(speaker_off, play(0xD1));
    }

    #[test]
    fn reset_clears_the_interrupts_and_the_speaker_status() {
        for command in [0xF2, 0xF3] {
            for (reset_value, speaker_status) in [(0x01, 0x00), (0xC6, 0xFF)] {
                let mut sb16 = make_sb16();
                write_command(&mut sb16, &[0xD1, command], 0);
                sb16.drain_actions();
                sb16.write_dsp_reset(reset_value, 0);
                assert!(!sb16.state.irq_asserted);
                assert!(
                    sb16.drain_actions()
                        .iter()
                        .any(|action| matches!(action, SoundboardSb16Action::DeassertIrq { .. }))
                );
                sb16.write_mixer_address(0x82);
                assert_eq!(sb16.read_mixer_data(), 0x00);
                sb16.write_dsp_reset(0x00, 0);
                sb16.state.dsp.output_buffer.clear();
                write_command(&mut sb16, &[0xD8], 0);
                assert_eq!(sb16.read_dsp_data(), speaker_status);
            }
        }
    }

    #[test]
    fn mode_byte_selects_signed_and_stereo_samples() {
        const END: u64 = 400_000;
        // The levels 0.5 on the left and -0.25 on the right side.
        let cases: [(u8, u8, &[u8]); 8] = [
            (0xC6, 0x00, &[0xC0]),
            (0xC6, 0x10, &[0x40]),
            (0xC6, 0x20, &[0xC0, 0x60]),
            (0xC6, 0x30, &[0x40, 0xE0]),
            (0xB6, 0x00, &[0x00, 0xC0]),
            (0xB6, 0x10, &[0x00, 0x40]),
            (0xB6, 0x20, &[0x00, 0xC0, 0x00, 0x60]),
            (0xB6, 0x30, &[0x00, 0x40, 0x00, 0xE0]),
        ];
        for (command, mode, frame) in cases {
            let mut sb16 = make_playing_sb16();
            write_command(&mut sb16, &[command, mode, 0xFF, 0x0F], 0);
            while let Some(request) = sb16.dma_request(END) {
                assert_eq!(request.byte_count, frame.len());
                sb16.complete_dma_request(frame, END);
            }
            let output = play_block(&mut sb16, &mut StereoMixer::default(), END);
            let [.., left, right] = output[..] else {
                panic!("the block has no output");
            };
            let expected_right = if mode & 0x20 != 0 { -0.25 } else { 0.5 };
            assert!(
                (left - 0.5).abs() < 1e-3,
                "{command:02X} {mode:02X}: {left}"
            );
            assert!(
                (right - expected_right).abs() < 1e-3,
                "{command:02X} {mode:02X}: {right}"
            );
        }
    }

    #[test]
    fn recording_stores_the_silence_of_the_format() {
        for stereo in [0x00, 0x20] {
            for (command, mode, silence) in [
                (0xCE, 0x00, [0x80; 4]),
                (0xCE, 0x10, [0x00; 4]),
                (0xBE, 0x00, [0x00, 0x80, 0x00, 0x80]),
                (0xBE, 0x10, [0x00; 4]),
            ] {
                let mut sb16 = make_sb16();
                write_command(&mut sb16, &[command, mode | stereo, 0xFF, 0x0F], 0);
                let request = sb16.dma_request(10_000).unwrap();
                assert_eq!(request.recorded_data, Some(silence));
            }
        }
    }

    #[test]
    fn legacy_transfer_commands_use_their_block_size() {
        const BLOCK_SIZE: usize = 0x105;
        // Command, bytes that set the block size, auto-init, recording.
        let cases: [(&[u8], bool, bool); 6] = [
            (&[0x14, 0x04, 0x01], false, false),
            (&[0x24, 0x04, 0x01], false, true),
            (&[0x48, 0x04, 0x01, 0x1C], true, false),
            (&[0x48, 0x04, 0x01, 0x2C], true, true),
            (&[0x48, 0x04, 0x01, 0x90], true, false),
            (&[0x48, 0x04, 0x01, 0x91], false, false),
        ];
        for (command, is_auto_init, is_recording) in cases {
            let mut sb16 = make_sb16();
            write_command(&mut sb16, command, 0);
            assert_eq!(sb16.state.dsp.params_needed, 0);
            for sample in 1..=BLOCK_SIZE {
                assert!(!sb16.state.dsp.irq_pending_8bit, "{command:02X?}");
                let request = sb16.dma_request(u64::from(CPU_CLOCK_HZ)).unwrap();
                assert_eq!(request.byte_count, 1);
                assert_eq!(request.recorded_data.is_some(), is_recording);
                sb16.complete_dma_request(&[sample as u8], u64::from(CPU_CLOCK_HZ));
            }
            assert!(sb16.state.dsp.irq_pending_8bit, "{command:02X?}");
            assert_eq!(sb16.state.dsp.dma_active, is_auto_init, "{command:02X?}");
        }
    }

    #[test]
    fn commands_without_a_length_use_the_programmed_block_size() {
        // Commands before the start command and the expected block size.
        let cases: [(&[u8], u32); 6] = [
            (&[], RESET_BLOCK_BYTES),
            (&[0x48, 0xFF, 0x00, 0x14, 0x09, 0x00], 256),
            (&[0x48, 0xFF, 0x00, 0x24, 0x09, 0x00], 256),
            (&[0x48, 0xFF, 0x00, 0xB0, 0x10, 0x09, 0x00], 256),
            (&[0xC0, 0x00, 0x09, 0x00], 10),
            (&[0xC8, 0x20, 0x09, 0x00, 0x48, 0xFF, 0x00], 256),
        ];
        for (commands, block_size) in cases {
            for start_command in [0x1C, 0x2C, 0x90, 0x91] {
                let mut sb16 = make_sb16();
                write_command(&mut sb16, commands, 0);
                write_command(&mut sb16, &[start_command], 0);
                assert_eq!(sb16.state.dsp.dma_bytes_remaining, block_size);
            }
        }
    }

    #[test]
    fn new_block_size_applies_from_the_next_8_bit_block_on() {
        // Start of an auto-init transfer with 10 samples, bytes of the next blocks.
        let cases: [(&[u8], u32); 7] = [
            (&[0x48, 0x09, 0x00, 0x1C], 256),
            (&[0x48, 0x09, 0x00, 0x2C], 256),
            (&[0x48, 0x09, 0x00, 0x90], 256),
            (&[0xC4, 0x00, 0x09, 0x00], 256),
            (&[0xCC, 0x00, 0x09, 0x00], 256),
            (&[0xB4, 0x10, 0x09, 0x00], 20),
            (&[0xBC, 0x10, 0x09, 0x00], 20),
        ];
        for (start_command, next_block_bytes) in cases {
            let mut sb16 = make_sb16();
            write_command(&mut sb16, start_command, 0);
            let first_block_bytes = sb16.state.dsp.dma_bytes_remaining;
            sb16.complete_dma_request(&[0x80; 2], 0);
            write_command(&mut sb16, &[0x48, 0xFF, 0x00, 0xD0, 0xD4], 0);
            let mut remaining = first_block_bytes - 2;
            for next_block in [next_block_bytes, next_block_bytes] {
                while remaining > 0 {
                    assert_eq!(sb16.state.dsp.dma_bytes_remaining, remaining);
                    sb16.complete_dma_request(&[0x80; 2], 0);
                    remaining -= 2;
                }
                remaining = next_block;
            }
            assert_eq!(sb16.state.dsp.dma_bytes_remaining, next_block_bytes);
        }
    }

    #[test]
    fn reset_restores_the_programmed_block_size() {
        for (reset_value, block_size) in [(0x01, RESET_BLOCK_BYTES), (0xC6, 256)] {
            let mut sb16 = make_sb16();
            write_command(&mut sb16, &[0x48, 0xFF, 0x00], 0);
            sb16.write_dsp_reset(reset_value, 0);
            assert_eq!(sb16.state.dsp.programmed_block_size, block_size);
        }
    }

    #[test]
    fn high_dma_channels_count_words_for_16_bit_samples() {
        fn counts_words<const PLATFORM: u8>(channels: u8, command: u8) -> bool {
            let mut sb16 = SoundBlaster16::<PLATFORM>::new(CPU_CLOCK_HZ);
            write_mixer(&mut sb16, 0x81, channels, 0);
            write_command(&mut sb16, &[command, 0x30, 0xFF, 0x0F], 0);
            sb16.dma_request(10_000).unwrap().counts_words
        }
        assert!(counts_words::<SB16_PLATFORM_PC98>(0x42, 0xB6));
        assert!(!counts_words::<SB16_PLATFORM_PC98>(0x42, 0xC6));
        assert!(!counts_words::<SB16_PLATFORM_PC98>(0x02, 0xB6));
        assert!(counts_words::<SB16_PLATFORM_ISA_AT>(0x22, 0xB6));
        assert!(!counts_words::<SB16_PLATFORM_ISA_AT>(0x22, 0xC6));
    }

    #[test]
    fn change_to_words_discards_an_incomplete_frame() {
        let mut sb16 = make_sb16();
        write_command(&mut sb16, &[0xB6, 0x30, 0xFF, 0x0F], 0);
        assert_eq!(sb16.dma_request(400).unwrap().byte_count, 4);
        sb16.complete_dma_request(&[0x00], 400);
        assert_eq!(sb16.dma_request(800).unwrap().byte_count, 3);
        write_mixer(&mut sb16, 0x81, 0x42, 400);
        assert_eq!(sb16.dma_request(800).unwrap().byte_count, 4);
    }

    #[test]
    fn reset_stops_the_converter_at_the_level_0() {
        const RESET: u64 = 100_000;
        const END: u64 = 200_000;
        let mut sb16 = make_playing_sb16();
        write_command(&mut sb16, &[0x41, 0xAC, 0x44, 0xC6, 0x00, 0xFF, 0x0F], 0);
        transfer(&mut sb16, |_| 0xC0, RESET);
        sb16.write_dsp_reset(1, RESET);
        sb16.write_dsp_reset(0, RESET + 100);
        assert_eq!(sb16.next_dma_cycle(), None);
        let output = play_constant(&mut sb16, 0xC0, END);
        assert!((output[500] - 0.5).abs() < 1e-3);
        assert!(output[750..].iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn rate_change_applies_after_the_present_period() {
        let mut sb16 = make_playing_sb16();
        write_command(&mut sb16, &[0x41, 0x1F, 0x40, 0xC6, 0x00, 0xFF, 0x0F], 0);
        assert_eq!(transfer(&mut sb16, |_| 0, 2_500), [1_000, 2_000]);
        write_command(&mut sb16, &[0x41, 0x3E, 0x80], 2_500);
        assert_eq!(transfer(&mut sb16, |_| 0, 4_000), [3_000, 3_500, 4_000]);
    }

    #[test]
    fn low_rates_play_at_the_lowest_sample_rate() {
        let mut sb16 = make_sb16();
        for hertz in [1, 1_999] {
            let [low, high] = u16::to_le_bytes(hertz);
            write_command(&mut sb16, &[0x41, high, low], 0);
            assert_eq!(
                sb16.state.dsp.sample_rate(),
                Rate::from_hertz(LOWEST_SAMPLE_RATE)
            );
        }
    }

    #[test]
    fn transfer_with_missing_bytes_completes_the_frame_later() {
        let mut sb16 = make_playing_sb16();
        // 16 bit stereo
        write_command(&mut sb16, &[0x41, 0x1F, 0x40, 0xB6, 0x30, 0xFF, 0x00], 0);
        assert_eq!(sb16.dma_request(1_000).unwrap().byte_count, 4);
        sb16.complete_dma_request(&[0x00, 0x40, 0x00], 1_000);
        assert_eq!(sb16.dma_request(1_999), None);
        assert_eq!(sb16.dma_request(2_000).unwrap().byte_count, 1);
        sb16.complete_dma_request(&[0xC0], 2_000);
        transfer(
            &mut sb16,
            |cycle| if cycle % 1_000 == 1 { 0x40 } else { 0 },
            3_000,
        );
        write_command(&mut sb16, &[0xD5], 3_000);
        let output = play_block(&mut sb16, &mut StereoMixer::default(), 400_000);
        assert!((output[output.len() - 2] - 0.5).abs() < 1e-3);
        assert!(output[output.len() - 1].abs() < 1e-3);
        assert!(output.iter().skip(1).step_by(2).any(|right| *right < -0.05));
    }

    #[test]
    fn output_is_equal_for_every_block_split() {
        let play = |block_cycles| {
            let range = [0, SCRIPT_END];
            let mut sb16 = make_playing_sb16();
            play_script(&mut sb16, &mut StereoMixer::default(), range, block_cycles)
        };
        let expected = play(SCRIPT_END);
        assert!(expected.iter().any(|sample| *sample > 0.1));
        for block_cycles in [133_333, 40_000, 1_237, 167, 41] {
            assert_close(&play(block_cycles), &expected, 1e-5);
        }
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        for split in [70_000, 100_000, 145_000, 200_001, 310_000, 345_000] {
            let mut mixer = StereoMixer::default();
            let mut sb16 = make_playing_sb16();
            start_opl3_note(&mut sb16, 0);
            play_script(&mut sb16, &mut mixer, [0, split], 13_000);
            // Samples and direct levels wait for the end of the block.
            transfer(&mut sb16, |_| 0xE0, split + 900);
            write_command(&mut sb16, &[0x10, 0x40], split + 900);

            let encoded = save_state::encode_runtime_state(&sb16.capture_state());
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
            let mut restored = make_sb16();
            restored.restore_state(decoded).unwrap();
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();
            let rest = [split + 1_000, SCRIPT_END];
            let expected = play_script(&mut sb16, &mut mixer, rest, 13_000);
            assert_eq!(
                play_script(&mut restored, &mut restored_mixer, rest, 13_000),
                expected
            );
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = make_playing_sb16();
        let valid = target.capture_state();
        let other_clock: SoundBlaster16<SB16_PLATFORM_PC98> = SoundBlaster16::new(20_000_000);
        assert!(target.restore_state(other_clock.capture_state()).is_err());
        let changes: [fn(&mut SoundBlaster16RuntimeState); 8] = [
            |state| state.board.dsp.programmed_block_size = 0,
            |state| state.board.dsp.programmed_block_size = 0x1_0001,
            |state| state.board.dsp.rate_divisor = 0,
            |state| state.board.dsp.rate_clock_hz = 1_999,
            |state| state.board.dsp.rate_clock_hz = 8_000,
            |state| state.board.dsp.dma_channel = 5,
            |state| state.board.dsp.dma_format = 0xFF,
            |state| state.board.mixer.registers = Box::new([0; 4]),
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
        mixer.prepare_rates(&COMMON_DSP_RATES);
        let mut sb16 = make_playing_sb16();
        start_opl3_note(&mut sb16, 0);
        write_command(&mut sb16, &[0x41, 0xAC, 0x44, 0xB6, 0x30, 0xFF, 0x0F], 0);
        let mut output = [0.0; 1 << 12];
        let mut play = |blocks: std::ops::Range<u64>| {
            for block in blocks {
                let end = (block + 1) * BLOCK_CYCLES;
                while let Some(cycle) = sb16.next_dma_cycle().filter(|cycle| *cycle <= end) {
                    let request = sb16.dma_request(cycle).expect("a sample is due");
                    sb16.complete_dma_request(&[0x55; 4][..request.byte_count], cycle);
                    sb16.drain_actions();
                }
                mixer.open_block(sb16.cycle_clock.time(end));
                sb16.write(&mut mixer, 1.0);
                mixer.read(1.0, &mut output);
            }
        };
        play(0..20);
        let (allocations, ()) = count_allocations(|| play(20..60));
        assert_eq!(allocations, 0);
    }
}
