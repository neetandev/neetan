//! Registers and waveform channels of the SCC.
//!
//! The level changes only at a CPU cycle in which a channel latches a sample, or with a change of the
//! output connection.

use save_state::StateValidationError;

use super::{SCC_VARIANT_PLUS, SCC_VARIANT_STANDARD};

/// Number of sound channels.
pub(super) const CHANNELS: usize = 5;
/// Number of signed samples in one waveform.
pub(super) const WAVEFORM_LENGTH: usize = 32;
/// Mask of a position in the waveform.
const POSITION_MASK: u8 = 0x1F;
/// Highest value of a frequency register.
const FREQUENCY_MASK: u16 = 0x0FFF;
/// Frequencies at or below this value halt a channel.
pub(super) const HALTED_FREQUENCY: u16 = 8;
/// Highest volume of a channel.
const FULL_VOLUME: u8 = 0x0F;
/// Bits that the chip drops from the product of a sample and the volume.
const PRODUCT_SHIFT: u32 = 4;

/// Address bits that select a frequency, volume or key register.
const CONTROL_REGISTER_MASK: u8 = 0x0F;
/// First waveform address that the channels 4 and 5 share in the standard variant.
const SHARED_WAVEFORM_START: u8 = 0x60;
/// Channel that plays the shared waveform first.
const FIRST_SHARED_CHANNEL: usize = 3;

/// Test register bit that rotates and protects all waveforms.
const TEST_ROTATE_ALL: u8 = 0x40;
/// Test register bit that rotates and protects the shared waveform.
const TEST_ROTATE_SHARED: u8 = 0x80;
/// Test register bits that rotate a waveform of the standard variant.
const TEST_ROTATE_MASK: u8 = TEST_ROTATE_ALL | TEST_ROTATE_SHARED;
/// Test register bit that starts the waveform again with a write of the frequency.
const TEST_RESTART: u8 = 0x20;

save_state::runtime_state! {
/// Sound channel with one waveform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Channel {
    /// Position of the latched sample in the waveform.
    position: u8,
    /// CPU cycle of the next latch. It has no meaning while the channel is halted.
    next_latch: u64,
    /// Whether the next latch takes the sample at the present position.
    is_restarting: bool,
    frequency: u16,
    volume: u8,
    key: bool,
    /// Product of the latched sample and the volume.
    product: i16,
    waveform: [i8; WAVEFORM_LENGTH],
}}

impl Channel {
    /// Creates a halted channel in the power-on state.
    const fn new() -> Self {
        Self {
            position: 0,
            next_latch: 0,
            is_restarting: false,
            frequency: 0,
            volume: FULL_VOLUME,
            key: false,
            product: 0,
            waveform: [0; WAVEFORM_LENGTH],
        }
    }

    /// Whether the channel holds its level and its position.
    const fn is_halted(&self) -> bool {
        self.frequency <= HALTED_FREQUENCY
    }

    /// Whether a latch can change the level.
    const fn is_audible(&self) -> bool {
        !self.is_halted() && (self.product != 0 || self.key && self.volume != 0)
    }

    /// Cycles between two latches.
    const fn period(&self) -> u64 {
        self.frequency as u64 + 1
    }

    /// Number of latches after the next one and before `end_cycle`. Without a latch before
    /// `end_cycle` it gives `None`.
    fn further_latches(&self, end_cycle: u64) -> Option<u64> {
        if self.is_halted() || self.next_latch >= end_cycle {
            return None;
        }
        Some((end_cycle - 1 - self.next_latch) / self.period())
    }

    /// Position in the waveform after the next latch and `further_latches`.
    fn position_after(&self, further_latches: u64) -> u8 {
        let first_step = u8::from(!self.is_restarting);
        self.position
            .wrapping_add(first_step)
            .wrapping_add(further_latches as u8)
            & POSITION_MASK
    }

    /// Position in the waveform before the cycle `end_cycle`.
    fn position_at(&self, end_cycle: u64) -> u8 {
        self.further_latches(end_cycle)
            .map_or(self.position, |latches| self.position_after(latches))
    }

    /// Executes the next latch and `further_latches`.
    fn latch(&mut self, further_latches: u64) {
        self.position = self.position_after(further_latches);
        self.next_latch += (further_latches + 1) * self.period();
        self.is_restarting = false;
        self.product = if self.key {
            i16::from(self.waveform[usize::from(self.position)]) * i16::from(self.volume)
        } else {
            0
        };
    }

    /// Output level.
    fn level(&self) -> i32 {
        i32::from(self.product >> PRODUCT_SHIFT)
    }

    /// Writes one byte of the frequency. The next latch is at `cycle`.
    fn write_frequency(&mut self, is_high_byte: bool, value: u8, cycle: u64) {
        let [low, high] = self.frequency.to_le_bytes();
        let bytes = if is_high_byte {
            [low, value]
        } else {
            [value, high]
        };
        self.frequency = u16::from_le_bytes(bytes) & FREQUENCY_MASK;
        self.next_latch = cycle;
        self.is_restarting = true;
    }

    /// Whether the chip can reach this state at `cycle`.
    fn is_valid(&self, cycle: u64) -> bool {
        self.position <= POSITION_MASK
            && self.frequency <= FREQUENCY_MASK
            && self.volume <= FULL_VOLUME
            && (self.is_halted()
                || self
                    .next_latch
                    .checked_sub(cycle)
                    .is_some_and(|distance| distance < self.period()))
    }
}

save_state::runtime_state! {
/// Registers and channels at one CPU cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Generators {
    channels: [Channel; CHANNELS],
    test: u8,
    is_output_connected: bool,
    /// End of the elapsed cycles. All latches before it are executed.
    cycle: u64,
}}

impl Generators {
    /// Creates the chip in the power-on state.
    pub(super) const fn new(is_output_connected: bool) -> Self {
        Self {
            channels: [Channel::new(); CHANNELS],
            test: 0,
            is_output_connected,
            cycle: 0,
        }
    }

    /// Whether the output of the chip is connected.
    pub(super) const fn is_output_connected(&self) -> bool {
        self.is_output_connected
    }

    /// Connects or disconnects the output of the chip.
    pub(super) fn set_output_connected(&mut self, is_connected: bool) {
        self.is_output_connected = is_connected;
    }

    /// Checks if the chip can reach this state.
    pub(super) fn validate_state(&self) -> Result<(), StateValidationError> {
        if self
            .channels
            .iter()
            .all(|channel| channel.is_valid(self.cycle))
        {
            Ok(())
        } else {
            Err(StateValidationError::new("SCC channel state is invalid"))
        }
    }

    /// Reads a register at `cycle`. Registers without a read function give `None`.
    ///
    /// The test register can rotate a waveform by the position of a channel at `cycle`.
    pub(super) fn read<const VARIANT: u8>(&self, address: u8, cycle: u64) -> Option<u8> {
        match address {
            0x00..=0x7F => Some(self.read_waveform::<VARIANT>(address, cycle)),
            0x80..=0x9F if VARIANT == SCC_VARIANT_PLUS => {
                Some(self.read_waveform::<VARIANT>(address, cycle))
            }
            0xC0..=0xDF if VARIANT == SCC_VARIANT_PLUS => Some(0xFF),
            0xE0..=0xFF if VARIANT == SCC_VARIANT_STANDARD => Some(0xFF),
            _ => None,
        }
    }

    fn read_waveform<const VARIANT: u8>(&self, address: u8, cycle: u64) -> u8 {
        let channel = usize::from(address >> 5);
        let rotating_channel = if VARIANT == SCC_VARIANT_PLUS {
            (self.test & TEST_ROTATE_ALL != 0).then_some(channel)
        } else {
            match self.test & TEST_ROTATE_MASK {
                0 => None,
                TEST_ROTATE_ALL if address >= SHARED_WAVEFORM_START => {
                    Some(FIRST_SHARED_CHANNEL + 1)
                }
                TEST_ROTATE_SHARED if address >= SHARED_WAVEFORM_START => {
                    Some(FIRST_SHARED_CHANNEL)
                }
                TEST_ROTATE_SHARED => None,
                _ => Some(channel),
            }
        };
        let rotation =
            rotating_channel.map_or(0, |channel| self.channels[channel].position_at(cycle));
        let index = address.wrapping_add(rotation) & POSITION_MASK;
        self.channels[channel].waveform[usize::from(index)] as u8
    }

    /// Writes a register and returns whether the chip decodes its address.
    pub(super) fn write<const VARIANT: u8>(&mut self, address: u8, value: u8) -> bool {
        match address {
            0x00..=0x7F => self.write_waveform::<VARIANT>(address, value),
            0x80..=0x9F if VARIANT == SCC_VARIANT_PLUS => {
                self.write_waveform::<VARIANT>(address, value);
            }
            0x80..=0x9F if VARIANT == SCC_VARIANT_STANDARD => {
                self.write_control(address & CONTROL_REGISTER_MASK, value);
            }
            0xA0..=0xBF if VARIANT == SCC_VARIANT_PLUS => {
                self.write_control(address & CONTROL_REGISTER_MASK, value);
            }
            0xC0..=0xDF if VARIANT == SCC_VARIANT_PLUS => self.test = value,
            0xE0..=0xFF if VARIANT == SCC_VARIANT_STANDARD => self.test = value,
            _ => return false,
        }
        true
    }

    /// Writes a waveform byte if the test register does not protect the waveform.
    fn write_waveform<const VARIANT: u8>(&mut self, address: u8, value: u8) {
        let is_shared = VARIANT == SCC_VARIANT_STANDARD && address >= SHARED_WAVEFORM_START;
        if self.test & TEST_ROTATE_ALL != 0 || is_shared && self.test & TEST_ROTATE_SHARED != 0 {
            return;
        }
        let channel = usize::from(address >> 5);
        let index = usize::from(address & POSITION_MASK);
        self.channels[channel].waveform[index] = value as i8;
        if is_shared {
            self.channels[FIRST_SHARED_CHANNEL + 1].waveform[index] = value as i8;
        }
    }

    /// Writes a frequency, volume or key register.
    fn write_control(&mut self, register: u8, value: u8) {
        match register {
            0x00..=0x09 => {
                let channel = &mut self.channels[usize::from(register >> 1)];
                channel.write_frequency(register & 1 != 0, value, self.cycle);
                if self.test & TEST_RESTART != 0 {
                    channel.position = 0;
                }
            }
            0x0A..=0x0E => {
                self.channels[usize::from(register - 0x0A)].volume = value & FULL_VOLUME;
            }
            _ => {
                for (index, channel) in self.channels.iter_mut().enumerate() {
                    channel.key = value & (1 << index) != 0;
                }
            }
        }
    }

    /// Executes all latches before `end_cycle`.
    pub(super) fn advance_to(&mut self, end_cycle: u64) {
        for channel in &mut self.channels {
            if let Some(further_latches) = channel.further_latches(end_cycle) {
                channel.latch(further_latches);
            }
        }
        self.cycle = self.cycle.max(end_cycle);
    }

    /// Executes the next latches that can change the level and returns their cycle. Without such a
    /// latch before `end_cycle` it executes all latches before `end_cycle`.
    #[inline]
    pub(super) fn advance_to_change(&mut self, end_cycle: u64) -> Option<u64> {
        let next_change = if self.is_output_connected {
            self.channels
                .iter()
                .filter(|channel| channel.is_audible())
                .map(|channel| channel.next_latch)
                .fold(end_cycle, u64::min)
        } else {
            end_cycle
        };
        if next_change == end_cycle {
            self.advance_to(end_cycle);
            return None;
        }
        for channel in &mut self.channels {
            if channel.next_latch == next_change && channel.is_audible() {
                channel.latch(0);
            }
        }
        Some(next_change)
    }

    /// Sum of the channel levels. A disconnected output has the level 0.
    #[inline]
    pub(super) fn level(&self) -> i32 {
        if self.is_output_connected {
            self.channels.iter().map(Channel::level).sum()
        } else {
            0
        }
    }
}
