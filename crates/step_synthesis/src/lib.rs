//! Band limited step synthesis at the output rate.
//!
//! A [`StereoMixer`] sums sources of any rate into stereo frames of [`OUTPUT_SAMPLE_RATE`]. Every
//! source has the same [`Delay`]. The gain is flat up to 20 kHz, and aliasing in this range is below
//! -96 dB for level changes and for sample streams from 44100 Hz. Slower sample streams have a low pass for
//! their own rate. [`Delay`] lists its limits.
//!
//! # Sources
//!
//! A [`LevelSource`] holds a level and changes it at ticks of its [`Clock`]. Every change adds a
//! band limited step. A [`SampleSource`] has a uniform [`Rate`]. Every sample adds a band limited
//! impulse. The rate can change while the stream runs. [`StereoMixer::prepare_rates`] prepares the low
//! passes for the rates below 44100 Hz.
//!
//! The sources write into an open block. A [`LevelLog`] keeps the changes of a level between two
//! blocks. A [`SampleStream`] keeps samples and their rate changes. Its rate changes at a sample or at
//! any time inside of a sample period. A [`SampleFrame`] is a mono or a stereo sample of these logs.
//!
//! # Kernels
//!
//! All impulses and steps are values of minimax low pass kernels with linear phase, also known as
//! equiripple filters. A kernel is a finite cosine series with numerically optimized coefficients.
//!
//! # Time
//!
//! An [`OutputTime`] is an exact instant since the start of the output. A [`Clock`] maps its integer
//! ticks to output time without an accumulated error.
//!
//! # Blocks
//!
//! The output is made in blocks. [`StereoMixer::open_block`] sets the end of the block. All sources
//! then write what happened before this end. [`StereoMixer::read`] closes the block and returns the
//! complete frames. The end of a block can be inside a frame.
//!
//! ```
//! use step_synthesis::{Clock, LevelSource, Rate, SampleSource, StereoMixer};
//!
//! let cycle_clock = Clock::new(Rate::from_hertz(3_993_600));
//! let mut mixer = StereoMixer::default();
//! let mut converter = LevelSource::new(cycle_clock);
//! let mut stream = SampleSource::new(Rate::new(3_993_600, 72), cycle_clock.time(0));
//!
//! mixer.open_block(cycle_clock.time(20_000));
//! converter.write_mono(&mut mixer, [0.5, 0.5], [(1_000, 1.0), (9_000, -1.0)]);
//! let samples = vec![0.25; stream.samples_before(mixer.block_end())];
//! stream.write_mono(&mut mixer, [0.5, 0.5], &samples);
//!
//! let mut output = [0.0; 512];
//! assert_eq!(mixer.read(1.0, &mut output), 480);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

#[cfg(test)]
use test_support::allocation::CountingAllocator;

mod accumulate;
mod coefficients;
mod delay;
mod design;
mod kernel;
mod level_log;
mod level_source;
mod low_rate;
mod mixer;
mod sample_frame;
mod sample_source;
mod sample_stream;
mod selection;
mod stream_start;
mod table;
mod time;
mod timeline;

pub use delay::Delay;
pub use level_log::LevelLog;
pub use level_source::LevelSource;
pub use mixer::{StereoMixer, StereoMixerState};
pub use sample_frame::SampleFrame;
pub use sample_source::SampleSource;
pub use sample_stream::SampleStream;
pub use time::{Clock, OutputTime, Rate};

/// The global allocator of the test binary. It counts the allocations of each thread.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Output rate in Hz.
pub const OUTPUT_SAMPLE_RATE: u32 = 48_000;
