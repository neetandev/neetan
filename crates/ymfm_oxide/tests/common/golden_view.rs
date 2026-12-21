//! View of an FM chip with an SSG at the sample rates of the golden data.
//!
//! The golden data comes from the C++ library. It has one sample for a fixed number of input
//! clocks and holds the FM and the SSG part together. The view builds these samples from the FM
//! samples of a chip and the levels of an [`Ssg`]. An FM sample holds its value until the next one.
//! The SSG value is the mean level over the clocks of the golden sample.

use std::ops::{Deref, DerefMut};

use ymfm_oxide::{
    SSG_CHANNELS, SSG_VARIANT_OPN, Ssg, SsgWrite, Ym2203, Ym2608, Ym2610Family, Ymf288,
    YmfmOutput1, YmfmOutput2,
};

/// Sample rate of the golden data. The C++ library has one maximum, medium and minimum rate for
/// each chip.
#[derive(Clone, Copy, Debug)]
pub enum GoldenRate {
    Max,
    Med,
    Min,
}

/// FM chip with an SSG part.
pub trait SsgChip {
    /// Returns the input clocks of one golden sample.
    fn golden_sample_clocks(rate: GoldenRate) -> u32;
    fn sample_clocks(&self) -> u32;
    fn ssg_tick_clocks(&self) -> u32;
    fn take_ssg_write(&mut self) -> Option<SsgWrite>;
    /// Writes a register. Bit 8 of the address selects the high bank. Returns the busy clocks.
    fn write_register(&mut self, address: u16, data: u8) -> u32;
    /// Writes the data port of one bank. Returns the busy clocks.
    fn write_data_port(&mut self, is_high_bank: bool, data: u8) -> u32;
    /// Returns the next FM sample. A mono chip gives its output on the left side.
    fn next_fm_sample(&mut self) -> [i32; 2];
}

macro_rules! impl_ssg_chip_signals {
    () => {
        fn sample_clocks(&self) -> u32 {
            self.sample_clocks()
        }

        fn ssg_tick_clocks(&self) -> u32 {
            self.ssg_tick_clocks()
        }

        fn take_ssg_write(&mut self) -> Option<SsgWrite> {
            self.take_ssg_write()
        }
    };
}

macro_rules! impl_stereo_ssg_chip {
    ($chip:ident $(<const $mask:ident: $mask_type:ty>)?, [$max:expr, $med:expr, $min:expr]) => {
        impl$(<const $mask: $mask_type>)? SsgChip for $chip$(<$mask>)? {
            impl_ssg_chip_signals!();

            fn golden_sample_clocks(rate: GoldenRate) -> u32 {
                match rate {
                    GoldenRate::Max => $max,
                    GoldenRate::Med => $med,
                    GoldenRate::Min => $min,
                }
            }

            fn write_register(&mut self, address: u16, data: u8) -> u32 {
                let [register, bank] = address.to_le_bytes();
                if bank == 0 {
                    self.write_address(register);
                } else {
                    self.write_address_hi(register);
                }
                self.write_data_port(bank != 0, data)
            }

            fn write_data_port(&mut self, is_high_bank: bool, data: u8) -> u32 {
                if is_high_bank {
                    self.write_data_hi(data)
                } else {
                    self.write_data(data)
                }
            }

            fn next_fm_sample(&mut self) -> [i32; 2] {
                let mut output = [YmfmOutput2 { data: [0; 2] }];
                self.generate(&mut output);
                output[0].data
            }
        }
    };
}

impl_stereo_ssg_chip!(Ym2608, [8, 24, 48]);
impl_stereo_ssg_chip!(Ymf288, [16, 144, 144]);
impl_stereo_ssg_chip!(Ym2610Family<const FM_CHANNEL_MASK: u32>, [16, 144, 144]);

impl SsgChip for Ym2203 {
    impl_ssg_chip_signals!();

    fn golden_sample_clocks(rate: GoldenRate) -> u32 {
        match rate {
            GoldenRate::Max => 4,
            GoldenRate::Med => 12,
            GoldenRate::Min => 24,
        }
    }

    fn write_register(&mut self, address: u16, data: u8) -> u32 {
        self.write_address(u8::try_from(address).unwrap());
        self.write_data(data)
    }

    fn write_data_port(&mut self, is_high_bank: bool, data: u8) -> u32 {
        assert!(!is_high_bank);
        self.write_data(data)
    }

    fn next_fm_sample(&mut self) -> [i32; 2] {
        let mut output = [YmfmOutput1 { data: [0] }];
        self.generate(&mut output);
        [output[0].data[0], 0]
    }
}

/// Target of register writes.
pub trait RegisterWrite {
    /// Writes a register. Bit 8 of the address selects the high bank.
    fn write_register(&mut self, address: u16, data: u8);
}

impl<Chip: SsgChip> RegisterWrite for Chip {
    fn write_register(&mut self, address: u16, data: u8) {
        SsgChip::write_register(self, address, data);
    }
}

impl<Chip: SsgChip> RegisterWrite for GoldenView<Chip> {
    fn write_register(&mut self, address: u16, data: u8) {
        self.chip.write_register(address, data);
        self.play_ssg_write();
    }
}

/// FM chip together with the generators of its SSG part.
pub struct GoldenView<Chip> {
    chip: Chip,
    ssg: Ssg<SSG_VARIANT_OPN>,
    /// Input clocks of one golden sample.
    golden_sample_clocks: u64,
    /// Input clocks since the start.
    elapsed_clocks: u64,
    fm_sample: [i32; 2],
    ssg_levels: [i32; SSG_CHANNELS],
    /// Whether a register write can change the levels without an event of the generators.
    has_ssg_write: bool,
}

impl<Chip: SsgChip> GoldenView<Chip> {
    /// Creates a view of a chip after its reset.
    pub fn new(mut chip: Chip, rate: GoldenRate) -> Self {
        assert_eq!(chip.take_ssg_write(), None);
        Self {
            chip,
            ssg: Ssg::new(),
            golden_sample_clocks: u64::from(Chip::golden_sample_clocks(rate)),
            elapsed_clocks: 0,
            fm_sample: [0; 2],
            ssg_levels: [0; SSG_CHANNELS],
            has_ssg_write: false,
        }
    }

    /// Writes the data port of the low bank. Returns the busy clocks.
    pub fn write_data(&mut self, data: u8) -> u32 {
        let busy_clocks = self.chip.write_data_port(false, data);
        self.play_ssg_write();
        busy_clocks
    }

    fn play_ssg_write(&mut self) {
        if let Some(write) = self.chip.take_ssg_write() {
            self.has_ssg_write |= self.ssg.write(write.register, write.value);
        }
    }

    /// Returns the next FM sample and the sums of the SSG levels over the clocks of the sample.
    fn next_sample(&mut self) -> ([i32; 2], [i32; SSG_CHANNELS]) {
        let fm_clocks = u64::from(self.chip.sample_clocks());
        assert!(fm_clocks.is_multiple_of(self.golden_sample_clocks));
        if self.elapsed_clocks.is_multiple_of(fm_clocks) {
            self.fm_sample = self.chip.next_fm_sample();
        }
        let tick_clocks = u64::from(self.chip.ssg_tick_clocks());
        let end = self.elapsed_clocks + self.golden_sample_clocks;
        let mut sums = [0; SSG_CHANNELS];
        while self.elapsed_clocks < end {
            let tick = self.elapsed_clocks / tick_clocks;
            if self.elapsed_clocks == tick * tick_clocks {
                self.clock_ssg(tick);
            }
            let next = end.min((tick + 1) * tick_clocks);
            for (sum, level) in sums.iter_mut().zip(self.ssg_levels) {
                *sum += level * (next - self.elapsed_clocks) as i32;
            }
            self.elapsed_clocks = next;
        }
        (self.fm_sample, sums)
    }

    /// Counts one tick. Every change of a level needs an event or a register write.
    fn clock_ssg(&mut self, tick: u64) {
        let event = self.ssg.advance_to_event(tick + 1);
        let levels = self.ssg.channel_levels();
        if event.is_none() && !self.has_ssg_write {
            assert_eq!(levels, self.ssg_levels);
        }
        assert!(event.is_none_or(|event| event == tick));
        self.ssg_levels = levels;
        self.has_ssg_write = false;
    }

    /// Returns golden samples `[FM, SSG-A, SSG-B, SSG-C]`.
    pub fn generate_split_ssg(&mut self, count: usize) -> Vec<[i32; 4]> {
        let divisor = self.golden_sample_clocks as i32;
        let samples = std::iter::repeat_with(|| {
            let (fm, sums) = self.next_sample();
            let [a, b, c] = sums.map(|sum| sum / divisor);
            [fm[0], a, b, c]
        });
        samples.take(count).collect()
    }

    /// Returns golden samples `[FM_L, FM_R, SSG]`. Three channels at their peak have the value
    /// 32,764.
    pub fn generate_mixed_ssg(&mut self, count: usize) -> Vec<[i32; 3]> {
        let divisor = self.golden_sample_clocks as i32;
        let samples = std::iter::repeat_with(|| {
            let ([left, right], sums) = self.next_sample();
            [left, right, sums.iter().sum::<i32>() * 2 / (3 * divisor)]
        });
        samples.take(count).collect()
    }
}

impl<Chip> Deref for GoldenView<Chip> {
    type Target = Chip;

    fn deref(&self) -> &Chip {
        &self.chip
    }
}

impl<Chip> DerefMut for GoldenView<Chip> {
    fn deref_mut(&mut self) -> &mut Chip {
        &mut self.chip
    }
}
