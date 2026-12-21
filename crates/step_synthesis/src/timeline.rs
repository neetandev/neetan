//! Accumulation buffers of the stereo output.

/// Number of output channels.
pub(crate) const CHANNELS: usize = 2;

/// Unread frames and block frames that fit into the buffers without an allocation.
const RESERVED_FRAMES: usize = 1_024;

/// Output frames of the open block, the unread frames before it and the tail after it.
pub(crate) struct Timeline {
    /// Finite contributions. The unread frames at the start are complete.
    samples: [Vec<f32>; CHANNELS],
    /// Level changes for every frame of the open block and for its partial last frame.
    changes: [Vec<f64>; CHANNELS],
    unread_frames: usize,
    block_frames: usize,
    tail_frames: usize,
}

impl Timeline {
    /// Creates a silent timeline with a tail of `tail_frames`.
    pub(crate) fn new(tail_frames: usize) -> Self {
        let samples = std::array::from_fn(|_| vec![0.0; tail_frames]);
        Self::from_samples(samples, 0, tail_frames)
    }

    /// Creates a timeline from the unread frames and the tail of every channel.
    pub(crate) fn from_samples(
        mut samples: [Vec<f32>; CHANNELS],
        unread_frames: usize,
        tail_frames: usize,
    ) -> Self {
        for samples in &mut samples {
            samples.reserve(RESERVED_FRAMES);
        }
        Self {
            samples,
            changes: std::array::from_fn(|_| Vec::with_capacity(RESERVED_FRAMES + 1)),
            unread_frames,
            block_frames: 0,
            tail_frames,
        }
    }

    /// Unread frames and tail of every channel.
    pub(crate) fn unread_and_tail(&self) -> [Vec<f32>; CHANNELS] {
        let frames = self.unread_frames + self.tail_frames;
        self.samples
            .each_ref()
            .map(|samples| samples[..frames].to_vec())
    }

    /// Number of complete frames that were not read.
    pub(crate) fn unread_frames(&self) -> usize {
        self.unread_frames
    }

    /// Number of complete frames in the open block.
    pub(crate) fn block_frames(&self) -> usize {
        self.block_frames
    }

    /// Opens a block of `frames` complete frames.
    pub(crate) fn open(&mut self, frames: usize) {
        self.block_frames = frames;
        for samples in &mut self.samples {
            samples.resize(self.unread_frames + frames + self.tail_frames, 0.0);
        }
        for changes in &mut self.changes {
            changes.clear();
            changes.resize(frames + 1, 0.0);
        }
    }

    /// Adds `change` to the level of `channel` from `frame` of the open block on.
    #[inline(always)]
    pub(crate) fn add_level_change(&mut self, channel: usize, frame: usize, change: f64) {
        if let Some(sum) = self.changes[channel].get_mut(frame) {
            *sum += change;
        }
    }

    /// Adds `values` to `channel` from `frame` of the open block on.
    #[inline(always)]
    pub(crate) fn add_samples<const TAPS: usize>(
        &mut self,
        channel: usize,
        frame: usize,
        values: &[f32; TAPS],
    ) {
        let start = self.unread_frames + frame;
        let target = self.samples[channel]
            .get_mut(start..)
            .and_then(|samples| samples.first_chunk_mut::<TAPS>());
        if let Some(target) = target {
            for (sample, value) in target.iter_mut().zip(values) {
                *sample += value;
            }
        }
    }

    /// Completes the frames of the open block. They become unread frames.
    pub(crate) fn close(&mut self) {
        for (samples, changes) in self.samples.iter_mut().zip(&self.changes) {
            let mut level = 0.0;
            let block = &mut samples[self.unread_frames..][..self.block_frames];
            for (sample, change) in block.iter_mut().zip(changes) {
                level += change;
                *sample += level as f32;
            }
        }
        self.unread_frames += self.block_frames;
        self.block_frames = 0;
    }

    /// Reads as many interleaved frames as `output` can hold and returns their number.
    pub(crate) fn read(&mut self, volume: f32, output: &mut [f32]) -> usize {
        let (output, _) = output.as_chunks_mut::<CHANNELS>();
        let frames = output.len().min(self.unread_frames);
        let [left, right] = &self.samples;
        for ((frame, left), right) in output[..frames].iter_mut().zip(left).zip(right) {
            *frame = [left * volume, right * volume];
        }
        self.discard(frames);
        frames
    }

    /// Removes the first `frames` unread frames.
    pub(crate) fn discard(&mut self, frames: usize) {
        let frames = frames.min(self.unread_frames);
        for samples in &mut self.samples {
            samples.copy_within(frames.., 0);
            samples.truncate(samples.len() - frames);
        }
        self.unread_frames -= frames;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAIL_FRAMES: usize = 4;

    #[test]
    fn level_changes_are_integrated_within_the_block() {
        let mut timeline = Timeline::new(TAIL_FRAMES);
        timeline.open(3);
        timeline.add_level_change(0, 0, 1.0);
        timeline.add_level_change(0, 2, 0.5);
        timeline.add_level_change(0, 3, 8.0);
        timeline.close();
        timeline.open(1);
        timeline.close();
        let mut output = [9.0; 10];
        assert_eq!(timeline.read(2.0, &mut output), 4);
        assert_eq!(output, [2.0, 0.0, 2.0, 0.0, 3.0, 0.0, 0.0, 0.0, 9.0, 9.0]);
    }

    #[test]
    fn tail_reaches_the_next_block() {
        let mut timeline = Timeline::new(TAIL_FRAMES);
        timeline.open(1);
        timeline.add_samples(1, 1, &[1.0, 2.0, 3.0, 4.0]);
        timeline.close();
        timeline.discard(1);
        timeline.open(5);
        timeline.close();
        let mut output = [0.0; 10];
        assert_eq!(timeline.read(1.0, &mut output), 5);
        assert_eq!(output, [0.0, 1.0, 0.0, 2.0, 0.0, 3.0, 0.0, 4.0, 0.0, 0.0]);
    }

    #[test]
    fn contributions_outside_of_the_buffers_are_ignored() {
        let mut timeline = Timeline::new(TAIL_FRAMES);
        timeline.open(2);
        timeline.add_samples(0, 3, &[1.0; TAIL_FRAMES]);
        timeline.add_samples(0, 1_000, &[1.0; TAIL_FRAMES]);
        timeline.add_level_change(0, 3, 1.0);
        timeline.close();
        let mut output = [1.0; 4];
        assert_eq!(timeline.read(1.0, &mut output), 2);
        assert_eq!(output, [0.0; 4]);
    }

    #[test]
    fn buffer_length_follows_the_present_block() {
        let mut timeline = Timeline::new(TAIL_FRAMES);
        timeline.open(100_000);
        timeline.close();
        timeline.discard(100_000);
        timeline.open(10);
        assert_eq!(timeline.samples[0].len(), 10 + TAIL_FRAMES);
        assert_eq!(timeline.changes[0].len(), 11);
    }
}
