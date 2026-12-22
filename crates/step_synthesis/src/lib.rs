//! Band limited step synthesis at the output rate.
//!
//! # Approach
//!
//! An emulated sound chip changes its output at exact instants of its own clock. These instants fall
//! between the output frames. An output that takes the present level at every frame shifts each
//! change to the next frame. This error is audible as aliasing: false tones that fold back from above
//! half of the output rate.
//!
//! The crate replaces every change by its band limited form, placed at the exact instant. A sample of
//! a stream becomes a band limited impulse. The impulse is the kernel, a low pass filter of a fixed
//! width in output frames. A level change becomes a band limited step, the integral of the kernel.
//! The sum of all these impulses and steps is the output. It holds the same signal as an ideal low
//! pass of the chip output, sampled at the output rate.
//!
//! ```text
//!   level change                   band limited step
//!
//!          +----------                       .-~--~-----
//!          |                                /
//!   -------+                  -----~--~--.-'
//!          ^                               ^
//!          exact instant                   exact instant + delay
//! ```
//!
//! The kernel is a linear phase minimax low pass, a short sum of cosines. Tables hold its values for
//! 256 positions of the instant inside of a frame, and the values between two positions are
//! interpolated. One impulse or step therefore costs one table row: a weighted addition to as many
//! output frames as the kernel is wide. A step never ends, and a table has an end. The crate splits
//! the step into two parts. The first part is a plain step, a level difference in a running sum over
//! the frames. The second part is the residue, the difference between the band limited step and the
//! plain step. The residue is zero outside of the kernel width and comes from a table. All sources
//! add their parts to one accumulation buffer for each channel.
//!
//! The kernel is symmetric and reaches half of its width before its center. The crate writes the
//! center of every kernel one delay after its instant. The delay is about half of the kernel width:
//! 47 frames for the default kernel of 96 frames. No kernel reaches a frame before the frame of its
//! instant. A frame is complete when the emulation has passed it. The delay is the same for every
//! source, and sources of different clocks stay aligned with each other.
//!
//! The gain is flat up to 20 kHz. The aliasing in this range stays below -96 dB for level changes and
//! for sample streams from 44100 Hz. A slower stream has images of its tones around the multiples of
//! its rate, and some of them are below 20 kHz. Such a stream uses a kernel of the same width with a
//! lower cutoff. Its transition is near half of the rate of the stream and removes the images.
//!
//! The emulation runs in blocks. A block covers the output frames up to the present time of the
//! machine. Every source adds all that happened in the block, and the complete frames are then read.
//! Exact integer arithmetic maps the ticks of every clock to output time without an accumulated
//! error.
//!
//! # Sources
//!
//! A level source is an output that holds a level and changes it at exact ticks of a [`Clock`].
//! Examples are a beeper, a PSG and a DAC that software writes. A [`LevelSource`] writes the changes
//! of one block directly into the [`StereoMixer`]. A [`LevelLog`] keeps the changes between two blocks
//! and writes them into the next block.
//!
//! A sample source is a stream of samples at a uniform [`Rate`]. Examples are an FM chip, PCM and CD
//! audio. A [`SampleSource`] writes the samples of one block directly into the mixer. A
//! [`SampleStream`] keeps samples and rate changes between two blocks. [`StereoMixer::prepare_rates`]
//! prepares the kernels for streams below 44100 Hz ahead of their first write.
//!
//! Both logs are generic over a [`SampleFrame`], a mono or a stereo value. [`Delay`] lists the
//! selectable delays and their limits.
//!
//! # Example
//!
//! ```
//! use step_synthesis::{Clock, LevelLog, Rate, SampleStream, StereoMixer};
//!
//! // All times of the machine are cycles of its 4 MHz CPU clock.
//! let cycle_clock = Clock::new(Rate::from_hertz(4_000_000));
//! let pcm_rate = Rate::from_hertz(22_050);
//!
//! let mut mixer = StereoMixer::default();
//! mixer.prepare_rates(&[pcm_rate]);
//!
//! // A mono beeper that changes its level at CPU cycles.
//! let mut beeper = LevelLog::<f32>::new(cycle_clock);
//! // A stereo PCM stream. Its first sample is at cycle 0.
//! let mut pcm = SampleStream::<[f32; 2]>::new(pcm_rate, cycle_clock.time(0), 1024);
//!
//! // The machine runs for 10 ms. The beeper logs every change with its cycle.
//! beeper.push(1_000, 1.0);
//! beeper.push(9_000, 0.0);
//!
//! // The block ends at the present cycle of the machine.
//! let block_end = cycle_clock.time(40_000);
//! mixer.open_block(block_end);
//!
//! // The PCM chip makes all samples that are due up to the end of the block.
//! let due_samples = pcm.due_samples(block_end);
//! pcm.extend(core::iter::repeat_n([0.25, -0.25], due_samples));
//!
//! // Every source writes into the open block with a gain for the left and the right channel.
//! beeper.write(&mut mixer, [0.5, 0.5]);
//! pcm.write(&mut mixer, [1.0, 1.0]);
//!
//! // The read closes the block and returns interleaved stereo values: 480 frames for 10 ms.
//! let mut output = [0.0; 1024];
//! assert_eq!(mixer.read(1.0, &mut output), 960);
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
