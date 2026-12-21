//! Loops that add the contributions of a source to the timeline.
//!
//! All contributions of one output frame are summed in a local buffer and stored once. A source
//! with equal channels uses one buffer for both.

use crate::{
    Delay,
    selection::uses_shared_kernel,
    stream_start::{SHIFT, shift_weights},
    table::{
        KernelTable, PHASES, TABLE_FOR_DELAY_15, TABLE_FOR_DELAY_31, TABLE_FOR_DELAY_47,
        TAPS_FOR_DELAY_15, TAPS_FOR_DELAY_31, TAPS_FOR_DELAY_47,
    },
    time::Clock,
    timeline::{CHANNELS, Timeline},
};

/// Channel buffers of a source with equal channels.
const EQUAL_CHANNELS: usize = 1;

/// Highest number of level changes in one step.
pub(crate) const CHANGES_PER_STEP: usize = 64;

/// New level of a source at a tick of its clock.
#[derive(Clone, Copy)]
pub(crate) struct LevelChange {
    pub(crate) tick: u64,
    pub(crate) level: [f32; CHANNELS],
}

/// Adds up to [`CHANGES_PER_STEP`] level changes to the open block and updates `level`.
///
/// `equal_channels` states that both channels of all levels are equal. A change outside of the block
/// takes effect at the nearest time inside.
pub(crate) fn add_level_changes(
    delay: Delay,
    timeline: &mut Timeline,
    clock: &ClockInBlock,
    level: &mut [f32; CHANNELS],
    changes: &[LevelChange],
    equal_channels: bool,
) {
    macro_rules! add {
        ($table:expr) => {
            if equal_channels {
                add_level_change_rows::<_, EQUAL_CHANNELS>(timeline, $table, clock, level, changes)
            } else {
                add_level_change_rows::<_, CHANNELS>(timeline, $table, clock, level, changes)
            }
        };
    }
    match delay {
        Delay::_15 => add!(&TABLE_FOR_DELAY_15),
        Delay::_31 => add!(&TABLE_FOR_DELAY_31),
        Delay::_47 => add!(&TABLE_FOR_DELAY_47),
    }
}

/// Adds uniform samples. The first sample has the number `tick` of `clock`.
///
/// `impulse_table` holds the rows of a kernel with the length for `delay`.
pub(crate) fn add_samples<const INPUT_CHANNELS: usize>(
    delay: Delay,
    timeline: &mut Timeline,
    impulse_table: &[f32],
    clock: &ClockInBlock,
    tick: u64,
    gain: [f32; CHANNELS],
    samples: &[[f32; INPUT_CHANNELS]],
) {
    macro_rules! add {
        ($taps:expr) => {{
            let rows = impulse_table.as_chunks::<{ $taps }>().0;
            if INPUT_CHANNELS == EQUAL_CHANNELS && gain[0] == gain[1] {
                add_sample_rows::<_, EQUAL_CHANNELS, _>(timeline, rows, clock, tick, gain, samples)
            } else {
                add_sample_rows::<_, CHANNELS, _>(timeline, rows, clock, tick, gain, samples)
            }
        }};
    }
    match delay {
        Delay::_15 => add!(TAPS_FOR_DELAY_15),
        Delay::_31 => add!(TAPS_FOR_DELAY_31),
        Delay::_47 => add!(TAPS_FOR_DELAY_47),
    }
}

/// Joins two streams at a change of the rate with a constant level.
///
/// Both clocks have an impulse table. Tick 0 of `previous` is the first sample after the end of the
/// previous stream. Tick 0 of `next` is the first sample of the next stream and is in the open block. The
/// function adds the constant `level` as samples of the previous stream from its end on, and removes it
/// as samples of the next stream from its start on. Both parts cancel after the length of the kernel.
///
/// The streams stay separate when the next stream starts one previous period or more after the end of the
/// previous stream.
pub(crate) fn join_streams(
    delay: Delay,
    timeline: &mut Timeline,
    previous: (&ClockInBlock, &[f32]),
    next: (&ClockInBlock, &[f32]),
    level: [f32; CHANNELS],
) {
    let start = next.0.frames_at(0);
    if start - previous.0.frames_at(0) >= previous.0.clock.period() {
        return;
    }
    let frame = start as usize;
    let parts = [(previous, 1.0), (next, -1.0)];
    match delay {
        Delay::_15 => join_stream_rows(timeline, &TABLE_FOR_DELAY_15, frame, parts, level),
        Delay::_31 => join_stream_rows(timeline, &TABLE_FOR_DELAY_31, frame, parts, level),
        Delay::_47 => join_stream_rows(timeline, &TABLE_FOR_DELAY_47, frame, parts, level),
    }
}

/// Clock of a source together with the position of the open block.
pub(crate) struct ClockInBlock {
    pub(crate) clock: Clock,
    /// First frame of the block.
    pub(crate) start_frame: u64,
    /// End of the block in frames after the start.
    pub(crate) end: f64,
}

impl ClockInBlock {
    /// Time of `tick` in frames after the start of the block.
    pub(crate) fn frames_at(&self, tick: u64) -> f64 {
        self.clock.time(tick).frames_since(self.start_frame)
    }
}

fn add_level_change_rows<const TAPS: usize, const BUFFERS: usize>(
    timeline: &mut Timeline,
    table: &KernelTable<TAPS>,
    clock: &ClockInBlock,
    level: &mut [f32; CHANNELS],
    changes: &[LevelChange],
) {
    let Some(first) = changes.first() else {
        return;
    };
    let first_time = clock.frames_at(first.tick);
    let period = clock.clock.period();
    let mut times = [0.0; CHANGES_PER_STEP];
    for (time, change) in times.iter_mut().zip(changes) {
        let ticks = change.tick.wrapping_sub(first.tick) as i64;
        *time = (first_time + ticks as f64 * period).clamp(0.0, clock.end);
    }
    let last_frame = timeline.block_frames();
    let mut open_frame = None;
    let mut sums = [[0.0; TAPS]; BUFFERS];
    for (change, time) in changes.iter().zip(times) {
        if change.level == *level {
            continue;
        }
        let frame = (time as usize).min(last_frame);
        if open_frame != Some(frame) {
            if let Some(open_frame) = open_frame {
                store(timeline, open_frame, &sums);
                sums = [[0.0; TAPS]; BUFFERS];
            }
            open_frame = Some(frame);
        }
        for channel in 0..CHANNELS {
            let difference = f64::from(change.level[channel]) - f64::from(level[channel]);
            timeline.add_level_change(channel, frame, difference);
        }
        let differences = std::array::from_fn(|channel| change.level[channel] - level[channel]);
        let phase = (time - frame as f64) * PHASES as f64;
        add_row(&mut sums, &table.step_residue, phase, differences);
        *level = change.level;
    }
    if let Some(open_frame) = open_frame {
        store(timeline, open_frame, &sums);
    }
}

fn add_sample_rows<const TAPS: usize, const BUFFERS: usize, const INPUT_CHANNELS: usize>(
    timeline: &mut Timeline,
    rows: &[[f32; TAPS]],
    clock: &ClockInBlock,
    tick: u64,
    gain: [f32; CHANNELS],
    samples: &[[f32; INPUT_CHANNELS]],
) {
    let units_per_frame = clock.clock.units_per_frame();
    let phase_per_unit = PHASES as f64 / f64::from(units_per_frame);
    let (whole_step, partial_step) = clock.clock.split_step();
    let weight = clock.clock.period() as f32;
    let gain = gain.map(|gain| gain * weight);
    let first_time = clock.clock.time(tick);
    let mut frame = first_time.frame().saturating_sub(clock.start_frame);
    let mut units = first_time.remainder();
    let mut remaining = samples;
    while !remaining.is_empty() {
        let store_frame = frame;
        let mut sums = [[0.0; TAPS]; BUFFERS];
        while frame == store_frame
            && let Some((sample, rest)) = remaining.split_first()
        {
            let weights = std::array::from_fn(|channel| {
                gain[channel] * sample[channel.min(INPUT_CHANNELS - 1)]
            });
            add_row(&mut sums, rows, f64::from(units) * phase_per_unit, weights);
            remaining = rest;
            frame += whole_step;
            let next_units = u64::from(units) + u64::from(partial_step);
            if next_units >= u64::from(units_per_frame) {
                frame += 1;
                units = (next_units - u64::from(units_per_frame)) as u32;
            } else {
                units = next_units as u32;
            }
        }
        store(timeline, store_frame as usize, &sums);
    }
}

/// Adds `level` times the signed sum of constant streams to the timeline from `first_frame` on.
///
/// `table` belongs to the shared kernel. Every part has a clock, an impulse table and a sign.
fn join_stream_rows<const TAPS: usize>(
    timeline: &mut Timeline,
    table: &KernelTable<TAPS>,
    first_frame: usize,
    parts: [((&ClockInBlock, &[f32]), f32); 2],
    level: [f32; CHANNELS],
) {
    let mut window = StreamWindow([[0.0; TAPS]; 3]);
    for ((clock, impulse_table), sign) in parts {
        let start = clock.frames_at(0) - first_frame as f64;
        let period = clock.clock.period();
        if uses_shared_kernel(clock.clock.rate()) {
            window.add_shared_kernel_stream(table, start, period, sign);
        } else {
            let rows = impulse_table.as_chunks::<TAPS>().0;
            window.add_low_rate_stream(rows, start, period, sign);
        }
    }
    let [_, sum, _] = window.0;
    for (channel, level) in level.into_iter().enumerate() {
        timeline.add_samples(channel, first_frame, &sum.map(|value| value * level));
    }
}

/// Sum of constant streams for one kernel length. Times are in frames after the start of the middle part.
///
/// The parts before and after it take the ends of kernels that are only partly inside.
struct StreamWindow<const TAPS: usize>([[f32; TAPS]; 3]);

impl<const TAPS: usize> StreamWindow<TAPS> {
    /// Adds a stream of the shared kernel from `start` on, in the closed form of `stream_start.rs`.
    ///
    /// The number of added rows is the same for every period.
    fn add_shared_kernel_stream(
        &mut self,
        table: &KernelTable<TAPS>,
        start: f64,
        period: f64,
        level: f32,
    ) {
        let (frame, phase) = split_time(start);
        let step_target = self.0.as_flattened_mut();
        let first = ((frame + TAPS as f64) as usize).min(step_target.len());
        if let Some((step, complete)) = step_target[first..].split_first_chunk_mut::<TAPS>() {
            step.iter_mut().for_each(|sum| *sum += level);
            complete.iter_mut().for_each(|sum| *sum += level);
            let step = std::array::from_mut(step);
            add_row(step, &table.step_residue, phase, [level]);
        }
        self.add_kernel(&table.impulse, start, 0.5 * period as f32 * level);
        let weights = shift_weights(period);
        for (index, weight) in weights.into_iter().enumerate() {
            let shift = (index + 1) as f64 * SHIFT;
            let weight = weight as f32 * level;
            self.add_kernel(&table.impulse, start + shift, weight);
            self.add_kernel(&table.impulse, start - shift, -weight);
        }
    }

    /// Adds a stream of a low rate kernel from `start` on, sample by sample.
    ///
    /// A period of a low rate is longer than an output frame. It limits the number of added rows.
    fn add_low_rate_stream(&mut self, rows: &[[f32; TAPS]], start: f64, period: f64, level: f32) {
        let count = ((TAPS as f64 - start) / period).ceil() as usize;
        for index in 0..count {
            let time = start + index as f64 * period;
            self.add_kernel(rows, time, period as f32 * level);
        }
    }

    /// Adds the kernel for one sample at `time`.
    fn add_kernel(&mut self, rows: &[[f32; TAPS]], time: f64, weight: f32) {
        let (frame, phase) = split_time(time);
        let first = frame + TAPS as f64;
        if first < 0.0 {
            return;
        }
        let target = self.0.as_flattened_mut().get_mut(first as usize..);
        if let Some(target) = target.and_then(|values| values.first_chunk_mut::<TAPS>()) {
            add_row(std::array::from_mut(target), rows, phase, [weight]);
        }
    }
}

/// Splits a time in frames into its frame and its phase in table rows.
fn split_time(time: f64) -> (f64, f64) {
    let frame = time.floor();
    (frame, (time - frame) * PHASES as f64)
}

/// Adds the row at `phase` times every weight. `phase` is in table rows.
#[inline(always)]
fn add_row<const TAPS: usize, const BUFFERS: usize>(
    sums: &mut [[f32; TAPS]; BUFFERS],
    rows: &[[f32; TAPS]],
    phase: f64,
    weights: [f32; BUFFERS],
) {
    let row = (phase as usize).min(PHASES - 1);
    let fraction = (phase - row as f64) as f32;
    let (lower, upper) = (&rows[row], &rows[row + 1]);
    if BUFFERS == EQUAL_CHANNELS {
        let upper_weight = weights[0] * fraction;
        let lower_weight = weights[0] - upper_weight;
        for ((sum, lower), upper) in sums[0].iter_mut().zip(lower).zip(upper) {
            *sum = multiply_add(
                upper_weight,
                *upper,
                multiply_add(lower_weight, *lower, *sum),
            );
        }
    } else {
        let mut values = [0.0; TAPS];
        for ((value, lower), upper) in values.iter_mut().zip(lower).zip(upper) {
            *value = multiply_add(fraction, upper - lower, *lower);
        }
        for (sums, weight) in sums.iter_mut().zip(weights) {
            for (sum, value) in sums.iter_mut().zip(&values) {
                *sum = multiply_add(weight, *value, *sum);
            }
        }
    }
}

/// Adds the local buffers to the timeline from `frame` on.
#[inline(always)]
fn store<const TAPS: usize, const BUFFERS: usize>(
    timeline: &mut Timeline,
    frame: usize,
    sums: &[[f32; TAPS]; BUFFERS],
) {
    for channel in 0..CHANNELS {
        timeline.add_samples(channel, frame, &sums[channel.min(BUFFERS - 1)]);
    }
}

/// `factor * value + sum`, fused on targets with an instruction for it.
#[inline(always)]
fn multiply_add(factor: f32, value: f32, sum: f32) -> f32 {
    if cfg!(any(target_feature = "fma", target_arch = "aarch64")) {
        factor.mul_add(value, sum)
    } else {
        factor * value + sum
    }
}
