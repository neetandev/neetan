//! Bounded subframe search with exact integer costs.

use alloc::vec::Vec;

use super::{EncoderError, Level, bits::Writer, buffer, reserve};

/// Maximum exact finalists for Balanced.
const BALANCED_CANDIDATES: usize = 2;
/// Maximum additional exact finalists for Slow.
const SLOW_CANDIDATES: usize = 4;

/// Select a constant predictor order for compiler loop optimization.
macro_rules! dispatch_prediction {
    ($samples:expr, $sums:expr, $coefficients:expr, $order:expr, $kernel:ident $(, $shift:expr)?) => {
        match $order {
            1 => $kernel::<1>($samples, $sums, $coefficients $(, $shift)?),
            2 => $kernel::<2>($samples, $sums, $coefficients $(, $shift)?),
            3 => $kernel::<3>($samples, $sums, $coefficients $(, $shift)?),
            4 => $kernel::<4>($samples, $sums, $coefficients $(, $shift)?),
            5 => $kernel::<5>($samples, $sums, $coefficients $(, $shift)?),
            6 => $kernel::<6>($samples, $sums, $coefficients $(, $shift)?),
            7 => $kernel::<7>($samples, $sums, $coefficients $(, $shift)?),
            8 => $kernel::<8>($samples, $sums, $coefficients $(, $shift)?),
            9 => $kernel::<9>($samples, $sums, $coefficients $(, $shift)?),
            10 => $kernel::<10>($samples, $sums, $coefficients $(, $shift)?),
            11 => $kernel::<11>($samples, $sums, $coefficients $(, $shift)?),
            12 => $kernel::<12>($samples, $sums, $coefficients $(, $shift)?),
            13 => $kernel::<13>($samples, $sums, $coefficients $(, $shift)?),
            14 => $kernel::<14>($samples, $sums, $coefficients $(, $shift)?),
            15 => $kernel::<15>($samples, $sums, $coefficients $(, $shift)?),
            16 => $kernel::<16>($samples, $sums, $coefficients $(, $shift)?),
            17 => $kernel::<17>($samples, $sums, $coefficients $(, $shift)?),
            18 => $kernel::<18>($samples, $sums, $coefficients $(, $shift)?),
            19 => $kernel::<19>($samples, $sums, $coefficients $(, $shift)?),
            20 => $kernel::<20>($samples, $sums, $coefficients $(, $shift)?),
            21 => $kernel::<21>($samples, $sums, $coefficients $(, $shift)?),
            22 => $kernel::<22>($samples, $sums, $coefficients $(, $shift)?),
            23 => $kernel::<23>($samples, $sums, $coefficients $(, $shift)?),
            24 => $kernel::<24>($samples, $sums, $coefficients $(, $shift)?),
            25 => $kernel::<25>($samples, $sums, $coefficients $(, $shift)?),
            26 => $kernel::<26>($samples, $sums, $coefficients $(, $shift)?),
            27 => $kernel::<27>($samples, $sums, $coefficients $(, $shift)?),
            28 => $kernel::<28>($samples, $sums, $coefficients $(, $shift)?),
            29 => $kernel::<29>($samples, $sums, $coefficients $(, $shift)?),
            30 => $kernel::<30>($samples, $sums, $coefficients $(, $shift)?),
            31 => $kernel::<31>($samples, $sums, $coefficients $(, $shift)?),
            32 => $kernel::<32>($samples, $sums, $coefficients $(, $shift)?),
            _ => unreachable!(),
        }
    };
}

/// An integer predictor, with coefficients in newest-sample order.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
struct Predictor {
    order: u8,
    shift: u8,
    precision: u8,
    coefficients: [i16; 32],
}

/// Residual coding for one partition.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Partition {
    parameter: u8,
    escape: bool,
}

/// A complete winning subframe with retained residual samples.
pub(super) struct Candidate {
    pub cost: u64,
    kind: u8,
    depth: u8,
    wasted: u8,
    predictor: Predictor,
    method: u8,
    partition_order: u8,
    partitions: Vec<Partition>,
    residuals: Vec<i64>,
}

impl Candidate {
    /// Allocate partition and residual storage once.
    pub fn new(length: usize) -> Result<Self, EncoderError> {
        Ok(Self {
            cost: 0,
            kind: 1,
            depth: 0,
            wasted: 0,
            predictor: Predictor::default(),
            method: 0,
            partition_order: 0,
            partitions: buffer(256)?,
            residuals: buffer(length)?,
        })
    }

    /// Reuse an identical signal at the same declared depth.
    pub fn copy_from(&mut self, source: &Self, length: usize) {
        self.cost = source.cost;
        self.kind = source.kind;
        self.depth = source.depth;
        self.wasted = source.wasted;
        self.predictor = source.predictor;
        self.method = source.method;
        self.partition_order = source.partition_order;
        let partitions = 1 << self.partition_order;
        self.partitions[..partitions].copy_from_slice(&source.partitions[..partitions]);
        if self.kind >= 2 {
            self.residuals[..length].copy_from_slice(&source.residuals[..length]);
        }
    }

    /// Count heap storage for workspace reports.
    #[cfg(test)]
    pub fn storage_bytes(&self) -> usize {
        self.partitions.capacity() * size_of::<Partition>() + self.residuals.capacity() * 8
    }

    /// Rank decoding work before stable representation ties.
    pub fn complexity(&self) -> u32 {
        u32::from(self.kind) * 64 + u32::from(self.predictor.order)
    }

    /// Compare exact costs, decoding work, and a stable parameter order.
    fn improves(
        &self,
        cost: u64,
        kind: u8,
        wasted: u8,
        predictor: Predictor,
        partition_order: u8,
        method: u8,
    ) -> bool {
        (
            cost,
            kind,
            predictor.order,
            wasted,
            predictor.shift,
            predictor.precision,
            predictor.coefficients,
            partition_order,
            method,
        ) < (
            self.cost,
            self.kind,
            self.predictor.order,
            self.wasted,
            self.predictor.shift,
            self.predictor.precision,
            self.predictor.coefficients,
            self.partition_order,
            self.method,
        )
    }

    /// Serialize scalar residuals for independent writer tests.
    #[cfg(test)]
    fn write(&self, samples: &[i64], writer: &mut Writer<'_>) {
        let mut residuals = alloc::vec![0; samples.len()];
        if self.kind >= 2 {
            for (index, residual) in residuals
                .iter_mut()
                .enumerate()
                .skip(usize::from(self.predictor.order))
            {
                *residual = residual_at(samples, index, self.kind, self.predictor, self.wasted);
            }
        }
        self.write_residuals(samples, &residuals, writer);
    }

    /// Serialize this descriptor with prepared residual samples.
    fn write_residuals(&self, samples: &[i64], residuals: &[i64], writer: &mut Writer<'_>) {
        let subframe_type = match self.kind {
            0 => 0,
            1 => 1,
            2 => 8 + self.predictor.order,
            _ => 31 + self.predictor.order,
        };
        writer.write(
            u64::from((subframe_type << 1) | u8::from(self.wasted != 0)),
            8,
        );
        if self.wasted != 0 {
            writer.unary(u64::from(self.wasted - 1));
        }

        let count = match self.kind {
            0 => 1,
            1 => samples.len(),
            _ => usize::from(self.predictor.order),
        };
        for &sample in &samples[..count] {
            writer.write((sample >> self.wasted) as u64, self.depth);
        }

        if self.kind < 2 {
            return;
        }

        if self.kind == 3 {
            writer.write(u64::from(self.predictor.precision - 1), 4);
            writer.write(u64::from(self.predictor.shift), 5);
            for &coefficient in &self.predictor.coefficients[..count] {
                writer.write(coefficient as u64, self.predictor.precision);
            }
        }

        writer.write(u64::from(self.method), 2);
        writer.write(u64::from(self.partition_order), 4);

        let partition_size = samples.len() >> self.partition_order;
        let mut start = count;

        for (index, partition) in self.partitions[..1 << self.partition_order]
            .iter()
            .enumerate()
        {
            let end = (index + 1) * partition_size;
            let field_width = 4 + self.method;
            if partition.escape {
                writer.write((1 << field_width) - 1, field_width);
                writer.write(u64::from(partition.parameter), 5);
            } else {
                writer.write(u64::from(partition.parameter), field_width);
            }

            if partition.escape {
                for &residual in &residuals[start..end] {
                    writer.write(residual as u64, partition.parameter);
                }
            } else {
                writer.rice(&residuals[start..end], partition.parameter);
            }

            start = end;
        }
    }
}

/// Cached quotient sums and parameter bounds for one partition.
#[derive(Clone, Copy, Default)]
struct Statistics {
    quotients: [u64; 31],
    count: u64,
    sum: u64,
    valid: u32,
    start: usize,
    end: usize,
    width: u8,
    minimum: usize,
    maximum: usize,
}

impl Statistics {
    /// Calculate the Rice cost without its parameter field.
    fn cost(&self, parameter: usize) -> u64 {
        self.quotients[parameter] + self.count * (parameter as u64 + 1)
    }

    /// Find the first minimum of the discrete convex Rice cost.
    fn rice(&self, maximum: usize) -> (u64, u8) {
        let lower = self.minimum.min(maximum);
        let upper = self.maximum.min(maximum);
        let mut best = (self.cost(lower), lower as u8);
        for parameter in lower + 1..=upper {
            let cost = self.cost(parameter);
            if cost < best.0 {
                best = (cost, parameter as u8);
            }
        }
        best
    }

    /// Select exact Rice or strictly smaller escaped coding.
    fn select(&self, method: u8) -> (u64, Partition) {
        let (mut cost, parameter) = self.rice(if method == 0 { 14 } else { 30 });
        let mut partition = Partition {
            parameter,
            escape: false,
        };

        let escaped = 5 + self.count * u64::from(self.width);
        if self.width < 32 && escaped < cost {
            cost = escaped;
            partition = Partition {
                parameter: self.width,
                escape: true,
            };
        }

        (cost + 4 + u64::from(method), partition)
    }
}

/// Reusable analysis, predictor, and partition storage.
pub(super) struct Search {
    signal: Vec<i64>,
    narrow_signal: Vec<i32>,
    small_signal: Vec<i16>,
    narrow_sums: Vec<i32>,
    magnitude: u64,
    analysis: Vec<f64>,
    window: Vec<f64>,
    window_length: usize,
    residuals: Vec<i64>,
    folded: Vec<u32>,
    statistics: Vec<Statistics>,
    partitions: Vec<Partition>,
    seen: Vec<Predictor>,
    ranked: Vec<(u64, Predictor, usize)>,
    finalist_residuals: Vec<Vec<i64>>,
}

impl Search {
    /// Allocate all search tables through fallible reservations.
    pub fn new(length: usize) -> Result<Self, EncoderError> {
        let mut seen = Vec::new();
        reserve(&mut seen, 19)?;

        let mut ranked = Vec::new();
        reserve(&mut ranked, BALANCED_CANDIDATES.max(SLOW_CANDIDATES))?;
        let mut finalist_residuals = Vec::new();
        reserve(
            &mut finalist_residuals,
            BALANCED_CANDIDATES.max(SLOW_CANDIDATES),
        )?;
        for _ in 0..BALANCED_CANDIDATES.max(SLOW_CANDIDATES) {
            finalist_residuals.push(buffer(length)?);
        }
        Ok(Self {
            ranked,
            finalist_residuals,
            signal: buffer(length)?,
            narrow_signal: buffer(length)?,
            small_signal: buffer(length)?,
            narrow_sums: buffer(length)?,
            magnitude: 1 << 33,
            analysis: buffer(length)?,
            window: buffer(length)?,
            window_length: 0,
            residuals: buffer(length)?,
            folded: buffer(length)?,
            statistics: buffer(512)?,
            partitions: buffer(256)?,
            seen,
        })
    }

    /// Return workspace capacities for allocation tests.
    #[cfg(test)]
    pub fn capacities(&self) -> [usize; 13] {
        [
            self.signal.capacity(),
            self.narrow_signal.capacity(),
            self.small_signal.capacity(),
            self.narrow_sums.capacity(),
            self.analysis.capacity(),
            self.window.capacity(),
            self.residuals.capacity(),
            self.folded.capacity(),
            self.statistics.capacity(),
            self.partitions.capacity(),
            self.seen.capacity(),
            self.ranked.capacity(),
            self.finalist_residuals.iter().map(Vec::capacity).sum(),
        ]
    }

    /// Count heap storage for workspace reports.
    #[cfg(test)]
    pub fn storage_bytes(&self) -> usize {
        let widths = [
            8,
            4,
            2,
            4,
            8,
            8,
            8,
            4,
            size_of::<Statistics>(),
            size_of::<Partition>(),
            size_of::<Predictor>(),
            size_of::<(u64, Predictor, usize)>(),
            8,
        ];
        self.finalist_residuals.capacity() * size_of::<Vec<i64>>()
            + self
                .capacities()
                .iter()
                .zip(widths)
                .map(|(&capacity, width)| capacity * width)
                .sum::<usize>()
    }

    /// Cache the full Tukey taper used by every subdivision.
    pub fn windows(&mut self, length: usize) {
        if self.window_length == length {
            return;
        }
        self.window_length = length;
        self.window[..length].fill(1.0);
        let taper = (length / 12).saturating_sub(1);
        if taper != 0 {
            for index in 0..=taper {
                let value = 0.5 - 0.5 * cosine(core::f64::consts::PI * index as f64 / taper as f64);
                self.window[index] = value;
                self.window[length - 1 - index] = value;
            }
        }
    }

    /// Prepare a signal directly for independent search tests.
    #[cfg(test)]
    pub fn signal(&mut self, samples: &[i64], depth: u8, level: Level, best: &mut Candidate) {
        self.signal_prepared(samples, depth, level, &SignalAnalysis::new(samples), best);
    }

    /// Reuse signal statistics before selecting and evaluating predictors.
    pub fn signal_prepared(
        &mut self,
        samples: &[i64],
        depth: u8,
        level: Level,
        analysis: &SignalAnalysis,
        best: &mut Candidate,
    ) {
        let constant = analysis.constant;
        let wasted = if constant {
            0
        } else {
            analysis.common.trailing_zeros().min(u32::from(depth - 1)) as u8
        };
        let depth = depth - wasted;
        best.cost = 8
            + u64::from(wasted)
            + u64::from(depth) * if constant { 1 } else { samples.len() as u64 };
        best.kind = if constant { 0 } else { 1 };
        best.depth = depth;
        best.wasted = wasted;
        best.predictor = Predictor::default();
        best.partition_order = 0;
        best.method = 0;
        self.seen.clear();
        if constant {
            return;
        }
        self.magnitude = analysis.magnitude >> wasted;
        for (index, &sample) in samples.iter().enumerate() {
            let value = sample >> wasted;
            self.signal[index] = value;
            self.narrow_signal[index] = value as i32;
            self.small_signal[index] = value as i16;
        }
        let length = samples.len();
        let fixed_sums = analysis.fixed_sums.map(|sum| sum >> wasted);
        let fixed_order = (0..=4.min(length - 1))
            .min_by_key(|&order| {
                estimated_partition(fixed_sums[order], (length - order) as u64)
                    + order as u64 * u64::from(depth)
            })
            .unwrap();
        self.seen.push(Predictor {
            order: fixed_order as u8,
            ..Predictor::default()
        });
        let limit = if level == Level::Slow { 32 } else { 12 };
        let mut correlations = [[0.0; 33]; 9];
        let mut windows = 1;
        for index in 0..length {
            self.analysis[index] = self.signal[index] as f64 * self.window[index];
        }
        correlate(
            &self.analysis[..length],
            &mut correlations[0][..=limit.min(length - 1)],
        );
        for parts in 2..=3 {
            let count = length / parts;
            if count <= 32 {
                continue;
            }
            for part in 0..parts {
                let start = part * length / parts;
                let half = count / 2;
                for index in 0..count {
                    let weight = if index < half {
                        self.window[index]
                    } else if index < 2 * half {
                        self.window[length - half + index - half]
                    } else {
                        0.0
                    };
                    self.analysis[index] = self.signal[start + index] as f64 * weight;
                }
                correlate(
                    &self.analysis[..count],
                    &mut correlations[windows][..=limit],
                );
                windows += 1;
                if parts == 3 {
                    let root = correlations[0];
                    let partial = correlations[windows - 1];
                    for ((value, root), partial) in
                        correlations[windows].iter_mut().zip(root).zip(partial)
                    {
                        *value = root - partial;
                    }
                    windows += 1;
                }
            }
        }
        let mut additional = [None; 9];
        for (index, correlation) in correlations[..windows].iter().enumerate() {
            let (balanced, slow) = lpc(correlation, length, depth, level);
            if let Some(predictor) = balanced
                && !self.seen.contains(&predictor)
            {
                self.seen.push(predictor);
            }
            additional[index] = slow;
        }
        let balanced_end = self.seen.len();
        self.finalists(
            length,
            depth,
            wasted,
            0,
            balanced_end,
            BALANCED_CANDIDATES,
            best,
        );
        if level == Level::Slow {
            for predictor in additional[..windows].iter().flatten() {
                if !self.seen.contains(predictor) {
                    self.seen.push(*predictor);
                }
            }
            self.finalists(
                length,
                depth,
                wasted,
                balanced_end,
                self.seen.len(),
                SLOW_CANDIDATES,
                best,
            );
        }
    }

    /// Rank full residual statistics without assigning estimated costs to final candidates.
    #[allow(clippy::too_many_arguments)]
    fn finalists(
        &mut self,
        length: usize,
        depth: u8,
        wasted: u8,
        start: usize,
        end: usize,
        budget: usize,
        best: &mut Candidate,
    ) {
        self.ranked.clear();
        let mut sampled = [(u64::MAX, Predictor::default()); 19];
        let mut sampled_count = 0;
        for index in start..end {
            let predictor = self.seen[index];
            sampled[sampled_count] = (
                sampled_estimate(&self.signal[..length], depth, wasted, predictor),
                predictor,
            );
            sampled_count += 1;
        }
        sampled[..sampled_count].sort_unstable();
        let minimum = sampled[0].0;
        let threshold = minimum.saturating_add(minimum / 256);
        let minimum_full = if budget == BALANCED_CANDIDATES { 4 } else { 6 };

        for (index, &(score, predictor)) in sampled[..sampled_count].iter().enumerate() {
            if index >= minimum_full && score > threshold {
                break;
            }
            let kind = if predictor.precision == 0 { 2 } else { 3 };
            let order = usize::from(predictor.order);
            let overhead = 8
                + u64::from(wasted)
                + order as u64 * u64::from(depth)
                + if kind == 3 {
                    9 + order as u64 * u64::from(predictor.precision)
                } else {
                    0
                };
            let minimum_estimate = overhead + 10 + (length - order).div_ceil(2) as u64;
            if self.ranked.len() == budget
                && (minimum_estimate, predictor)
                    >= (self.ranked[budget - 1].0, self.ranked[budget - 1].1)
            {
                continue;
            }
            self.predict(length, kind, predictor);
            let mut partition_order = (length.trailing_zeros() as usize).min(6);
            while length >> partition_order <= order {
                partition_order -= 1;
            }
            let leaves = 1 << partition_order;
            let size = length >> partition_order;
            let mut sums = [0u64; 128];
            let mut valid = true;
            for partition in 0..leaves {
                let mut range = 0;
                let mut sum = 0;
                for &residual in
                    &self.residuals[(partition * size).max(order)..(partition + 1) * size]
                {
                    let magnitude = residual.unsigned_abs();
                    range |= magnitude;
                    sum += u64::from(magnitude as u32);
                }
                if range > i32::MAX as u64 {
                    valid = false;
                    break;
                }
                sums[leaves + partition] = sum;
            }
            if !valid {
                continue;
            }
            for partition in (1..leaves).rev() {
                sums[partition] = sums[2 * partition] + sums[2 * partition + 1];
            }
            let mut estimate = u64::MAX;
            for partition_order in 0..=partition_order {
                let count = 1 << partition_order;
                let size = length >> partition_order;
                let mut cost = 6;
                for partition in 0..count {
                    cost += estimated_partition(
                        sums[count + partition],
                        (size - if partition == 0 { order } else { 0 }) as u64,
                    );
                    if cost >= estimate {
                        break;
                    }
                }
                estimate = estimate.min(cost);
            }
            estimate += overhead;
            let slot = if self.ranked.len() < budget {
                self.ranked.len()
            } else if (estimate, predictor) < (self.ranked[budget - 1].0, self.ranked[budget - 1].1)
            {
                self.ranked.pop().unwrap().2
            } else {
                continue;
            };
            core::mem::swap(&mut self.finalist_residuals[slot], &mut self.residuals);
            self.ranked.push((estimate, predictor, slot));
            self.ranked.sort_unstable();
        }
        for index in 0..self.ranked.len() {
            let (_, predictor, slot) = self.ranked[index];
            core::mem::swap(&mut self.finalist_residuals[slot], &mut self.residuals);
            self.evaluate_residuals(
                length,
                if predictor.precision == 0 { 2 } else { 3 },
                depth,
                wasted,
                predictor,
                best,
            );
        }
    }

    /// Check integer residuals and all legal partition layouts.
    #[cfg(test)]
    fn evaluate(
        &mut self,
        length: usize,
        kind: u8,
        depth: u8,
        wasted: u8,
        predictor: Predictor,
        best: &mut Candidate,
    ) {
        self.predict(length, kind, predictor);
        self.evaluate_residuals(length, kind, depth, wasted, predictor, best);
    }

    /// Compare exact partition costs for residuals that are already available.
    fn evaluate_residuals(
        &mut self,
        length: usize,
        kind: u8,
        depth: u8,
        wasted: u8,
        predictor: Predictor,
        best: &mut Candidate,
    ) {
        let order = usize::from(predictor.order);
        let overhead = 8
            + u64::from(wasted)
            + order as u64 * u64::from(depth)
            + if kind == 3 {
                9 + order as u64 * u64::from(predictor.precision)
            } else {
                0
            };

        if overhead + 6 >= best.cost {
            return;
        }

        let mut partition_order = (length.trailing_zeros() as usize).min(8);
        while (length >> partition_order) <= order {
            partition_order -= 1;
        }

        let count = 1 << partition_order;
        let partition_size = length >> partition_order;
        let mut lower_bound = overhead + 6;
        for index in 0..count {
            let start = (index * partition_size).max(order);
            let end = (index + 1) * partition_size;
            let mut sum = 0;
            let mut width = 0;
            let mut range = 0;
            for (&residual, folded) in self.residuals[start..end]
                .iter()
                .zip(&mut self.folded[start..end])
            {
                range |= residual.unsigned_abs();
                *folded = fold(residual) as u32;
                sum += u64::from(*folded);
                width |= *folded;
            }
            if range > i32::MAX as u64 {
                return;
            }
            self.initialize_statistics(
                count + index,
                start,
                end,
                sum,
                (32 - width.leading_zeros()) as u8,
            );
            self.prepare_statistics(count + index, count);
            let statistics = &self.statistics[count + index];
            let rice = statistics.rice(30).0;
            let raw = if statistics.width < 32 {
                statistics.count * u64::from(statistics.width)
            } else {
                u64::MAX
            };
            lower_bound += rice.min(raw);
            if lower_bound > best.cost {
                return;
            }
        }

        for index in (1..count).rev() {
            let first = &self.statistics[2 * index];
            let second = &self.statistics[2 * index + 1];
            let (start, end, sum, width) = (
                first.start,
                second.end,
                first.sum + second.sum,
                first.width.max(second.width),
            );
            self.initialize_statistics(index, start, end, sum, width);
        }
        let leaves = count;
        loop {
            let count = 1 << partition_order;

            // Every partition needs at least four parameter bits.
            if lower_bound + 4 * count as u64 > best.cost {
                if partition_order == 0 {
                    break;
                }
                partition_order -= 1;
                continue;
            }

            if count != leaves {
                for index in count..2 * count {
                    self.prepare_statistics(index, leaves);
                }
            }
            let wide = self.statistics[count..2 * count]
                .iter()
                .any(|statistics| statistics.maximum > 14);
            for method in 0..=u8::from(wide) {
                let mut cost = overhead + 6;

                for index in 0..count {
                    let (partition_cost, partition) = self.statistics[count + index].select(method);
                    cost += partition_cost;
                    self.partitions[index] = partition;
                    if cost > best.cost {
                        break;
                    }
                }

                if best.improves(cost, kind, wasted, predictor, partition_order as u8, method) {
                    best.cost = cost;
                    best.kind = kind;
                    best.depth = depth;
                    best.wasted = wasted;
                    best.predictor = predictor;
                    best.partition_order = partition_order as u8;
                    best.method = method;
                    best.partitions[..count].copy_from_slice(&self.partitions[..count]);
                }
            }

            if partition_order == 0 {
                break;
            }

            partition_order -= 1;
        }
        if best.kind == kind && best.wasted == wasted && best.predictor == predictor {
            core::mem::swap(&mut best.residuals, &mut self.residuals);
        }
    }

    /// Generate residuals with bounded integer prediction kernels.
    fn predict(&mut self, length: usize, kind: u8, predictor: Predictor) {
        let samples = &self.signal[..length];
        let order = usize::from(predictor.order);
        let residuals = &mut self.residuals[order..length];
        let coefficient_sum: u64 = predictor.coefficients[..order]
            .iter()
            .map(|coefficient| u64::from(coefficient.unsigned_abs()))
            .sum();
        if kind == 3 && coefficient_sum == 0 {
            residuals.copy_from_slice(&samples[order..]);
        } else if kind == 3 && self.magnitude * coefficient_sum <= i32::MAX as u64 {
            if order > 12 {
                let sums = &mut self.narrow_sums[order..length];
                if self.magnitude <= i16::MAX as u64 {
                    dispatch_prediction!(
                        &self.small_signal[..length],
                        sums,
                        &predictor.coefficients,
                        order,
                        predict_small
                    );
                } else {
                    dispatch_prediction!(
                        &self.narrow_signal[..length],
                        sums,
                        &predictor.coefficients,
                        order,
                        predict_narrow
                    );
                }
                for ((residual, &sum), &sample) in
                    residuals.iter_mut().zip(sums.iter()).zip(&samples[order..])
                {
                    *residual = sample - i64::from(sum >> predictor.shift);
                }
            } else if self.magnitude <= i16::MAX as u64 {
                dispatch_prediction!(
                    &self.small_signal[..length],
                    residuals,
                    &predictor.coefficients,
                    order,
                    residuals_small,
                    predictor.shift
                );
            } else {
                dispatch_prediction!(
                    &self.narrow_signal[..length],
                    residuals,
                    &predictor.coefficients,
                    order,
                    residuals_narrow,
                    predictor.shift
                );
            }
        } else if kind == 3 {
            dispatch_prediction!(
                samples,
                residuals,
                &predictor.coefficients,
                order,
                predict_wide
            );
            for (residual, &sample) in residuals.iter_mut().zip(&samples[order..]) {
                *residual = sample - (*residual >> predictor.shift);
            }
        } else {
            match order {
                0 => residuals.copy_from_slice(samples),
                1 => residuals_fixed::<1>(samples, residuals),
                2 => residuals_fixed::<2>(samples, residuals),
                3 => residuals_fixed::<3>(samples, residuals),
                4 => residuals_fixed::<4>(samples, residuals),
                _ => unreachable!(),
            }
        }
    }

    /// Serialize the retained residuals of the selected signal.
    pub fn write(&mut self, candidate: &Candidate, samples: &[i64], writer: &mut Writer<'_>) {
        candidate.write_residuals(samples, &candidate.residuals, writer);
    }

    /// Reset one partition without clearing unused quotient sums.
    fn initialize_statistics(
        &mut self,
        index: usize,
        start: usize,
        end: usize,
        sum: u64,
        width: u8,
    ) {
        let statistics = &mut self.statistics[index];
        statistics.start = start;
        statistics.end = end;
        statistics.count = (end - start) as u64;
        statistics.sum = sum;
        statistics.width = width;
        statistics.valid = 1;
        statistics.quotients[0] = sum;
        (statistics.minimum, statistics.maximum) = rice_bounds(sum, statistics.count);
    }

    /// Calculate only the parameters that this partition can select.
    ///
    /// Rice bounds span at most three parameters. Each quotient sum is at most three times the sample count.
    /// Up to 85 samples need 8 bits per sum. Larger partitions need 18 bits for up to 65535 samples.
    fn prepare_statistics(&mut self, index: usize, leaves: usize) {
        let minimum = self.statistics[index].minimum;
        let maximum = self.statistics[index].maximum;
        if index >= leaves && maximum > minimum {
            let statistics = &mut self.statistics[index];
            let (packed, width) = if statistics.count <= 85 {
                let packed: u32 = self.folded[statistics.start..statistics.end]
                    .iter()
                    .map(|&value| {
                        let quotient = value >> minimum;
                        quotient | ((quotient >> 1) << 8) | ((quotient >> 2) << 16)
                    })
                    .sum();
                (u64::from(packed), 8)
            } else {
                let packed: u64 = self.folded[statistics.start..statistics.end]
                    .iter()
                    .map(|&value| {
                        let quotient = u64::from(value >> minimum);
                        quotient | ((quotient >> 1) << 18) | ((quotient >> 2) << 36)
                    })
                    .sum();
                (packed, 18)
            };
            let mask = (1 << width) - 1;
            for parameter in minimum..=maximum {
                statistics.quotients[parameter] =
                    (packed >> (width * (parameter - minimum))) & mask;
                statistics.valid |= 1 << parameter;
            }
        } else {
            for parameter in minimum..=maximum {
                self.quotient(index, leaves, parameter);
            }
        }
        if minimum > 14 {
            self.quotient(index, leaves, 14);
        }
    }

    /// Reuse complete child sums or scan the converted residuals once.
    #[inline]
    fn quotient(&mut self, index: usize, leaves: usize, parameter: usize) {
        let mask = 1 << parameter;
        if self.statistics[index].valid & mask != 0 {
            return;
        }
        let sum = if index < leaves
            && self.statistics[2 * index].valid & self.statistics[2 * index + 1].valid & mask != 0
        {
            self.statistics[2 * index].quotients[parameter]
                + self.statistics[2 * index + 1].quotients[parameter]
        } else {
            let statistics = &self.statistics[index];
            self.folded[statistics.start..statistics.end]
                .iter()
                .map(|&value| u64::from(value >> parameter))
                .sum()
        };
        self.statistics[index].quotients[parameter] = sum;
        self.statistics[index].valid |= mask;
    }
}

/// Rank candidates from evenly spaced residual samples before full prediction.
fn sampled_estimate(samples: &[i64], depth: u8, wasted: u8, predictor: Predictor) -> u64 {
    let order = usize::from(predictor.order);
    let kind = if predictor.precision == 0 { 2 } else { 3 };
    let mut partition_order = (samples.len().trailing_zeros() as usize).min(6);
    while samples.len() >> partition_order <= order {
        partition_order -= 1;
    }
    let leaves = 1 << partition_order;
    let size = samples.len() >> partition_order;
    let mut sums = [0u64; 128];
    for partition in 0..leaves {
        let start = (partition * size).max(order);
        let count = (partition + 1) * size - start;
        let sampled = count.min(2);
        let mut sum = 0;
        for index in 0..sampled {
            let position = start + (2 * index + 1) * count / (2 * sampled);
            let residual = residual_at(samples, position, kind, predictor, 0);
            if residual.unsigned_abs() > i32::MAX as u64 {
                return u64::MAX;
            }
            sum += residual.unsigned_abs();
        }
        sums[leaves + partition] = sum * count as u64 / sampled as u64;
    }
    for partition in (1..leaves).rev() {
        sums[partition] = sums[2 * partition] + sums[2 * partition + 1];
    }
    let mut estimate = u64::MAX;
    for partition_order in 0..=partition_order {
        let count = 1 << partition_order;
        let size = samples.len() >> partition_order;
        let mut cost = 6;
        for partition in 0..count {
            cost += estimated_partition(
                sums[count + partition],
                (size - if partition == 0 { order } else { 0 }) as u64,
            );
        }
        estimate = estimate.min(cost);
    }
    estimate
        + 8
        + u64::from(wasted)
        + order as u64 * u64::from(depth)
        + if kind == 3 {
            9 + order as u64 * u64::from(predictor.precision)
        } else {
            0
        }
}

/// Shared fixed statistics and sample properties for one signal.
#[derive(Clone, Copy, Default)]
pub(super) struct SignalAnalysis {
    fixed_sums: [u64; 5],
    common: u64,
    magnitude: u64,
    constant: bool,
}

impl SignalAnalysis {
    /// Accumulate sample properties and fixed orders within the 37-bit difference bound.
    pub fn new(samples: &[i64]) -> Self {
        if samples.iter().all(|&sample| sample == samples[0]) {
            return Self {
                constant: true,
                common: samples[0] as u64,
                magnitude: samples[0].unsigned_abs(),
                fixed_sums: [samples[0].unsigned_abs() * samples.len() as u64, 0, 0, 0, 0],
            };
        }
        let mut analysis = Self::default();
        let mut previous = [0i64; 4];
        for (index, &sample) in samples.iter().enumerate() {
            analysis.common |= sample as u64;
            analysis.magnitude = analysis.magnitude.max(sample.unsigned_abs());
            let mut value = sample;
            for (order, sum) in analysis
                .fixed_sums
                .iter_mut()
                .take(5.min(index + 1))
                .enumerate()
            {
                *sum += value.unsigned_abs();
                if order < 4 {
                    let difference = value - previous[order];
                    previous[order] = value;
                    value = difference;
                }
            }
        }
        analysis
    }

    /// Estimate stereo costs from the shared fixed prediction statistics.
    pub fn estimate(&self, length: usize, depth: u8) -> u64 {
        if self.constant {
            return 8 + u64::from(depth);
        }
        (0..=4.min(length - 1))
            .map(|order| {
                14 + order as u64 * u64::from(depth)
                    + estimated_partition(self.fixed_sums[order], (length - order) as u64)
            })
            .min()
            .unwrap()
    }
}

/// Share the LPC recurrence and error estimates between both levels.
fn lpc(
    correlations: &[f64; 33],
    length: usize,
    depth: u8,
    level: Level,
) -> (Option<Predictor>, Option<Predictor>) {
    let limit = (if level == Level::Slow { 32 } else { 12 }).min(length - 1);
    let mut error = correlations[0];
    let mut coefficients = [0.0; 32];
    let mut selected = [[0.0; 32]; 2];
    let mut selected_orders = [0; 2];
    let mut scores = [f64::INFINITY; 2];
    for order in 1..=limit {
        if !error.is_finite() || error <= 0.0 {
            break;
        }
        let mut numerator = correlations[order];
        for index in 0..order - 1 {
            numerator -= coefficients[index] * correlations[order - 1 - index];
        }
        let reflection = numerator / error;
        if !reflection.is_finite() || reflection.abs() >= 1.0 {
            break;
        }
        let previous = coefficients;
        for index in 0..order - 1 {
            coefficients[index] = previous[index] - reflection * previous[order - 2 - index];
        }
        coefficients[order - 1] = reflection;
        error *= 1.0 - reflection * reflection;
        let bits = if error > 0.0 {
            (0.5 * logarithm(error / (2 * length) as f64)).max(0.0)
        } else {
            0.0
        };
        for selection in 0..=usize::from(level == Level::Slow) {
            if selection == 0 && order > 12 {
                continue;
            }
            let precision = coefficient_precision(length, depth, order, selection != 0);
            let score =
                bits * (length - order) as f64 + (order * usize::from(depth + precision)) as f64;
            if score < scores[selection] {
                scores[selection] = score;
                selected[selection] = coefficients;
                selected_orders[selection] = order;
            }
        }
    }
    let mut predictors = [None; 2];
    for selection in 0..2 {
        let order = selected_orders[selection];
        if order != 0 {
            predictors[selection] = quantize(
                &selected[selection][..order],
                coefficient_precision(length, depth, order, selection != 0),
            );
        }
    }
    (predictors[0], predictors[1])
}

/// Estimate a Rice partition from its absolute residual sum.
fn estimated_partition(sum: u64, count: u64) -> u64 {
    let numerator = sum.saturating_sub(1);
    let mean = if count.is_power_of_two() {
        numerator >> count.trailing_zeros()
    } else {
        numerator / count
    };
    let parameter = (64 - mean.leading_zeros()).min(30);
    let quotients = if parameter == 0 {
        sum * 2
    } else {
        sum >> (parameter - 1)
    };
    (count * (u64::from(parameter) + 1) + quotients).saturating_sub(count / 2)
        + if parameter <= 14 { 4 } else { 5 }
}

/// Select coefficient precision with the FLAC block and arithmetic limits.
fn coefficient_precision(length: usize, depth: u8, order: usize, slow: bool) -> u8 {
    let precision = if slow {
        15
    } else if depth < 16 {
        (2 + depth / 2).max(5)
    } else if depth == 16 {
        match length {
            0..=192 => 7,
            193..=384 => 8,
            385..=576 => 9,
            577..=1152 => 10,
            1153..=2304 => 11,
            2305..=4608 => 12,
            _ => 13,
        }
    } else {
        match length {
            0..=384 => 13,
            385..=1152 => 14,
            _ => 15,
        }
    };
    if depth <= 17 {
        precision.min(32 - depth - order.ilog2() as u8)
    } else {
        precision
    }
}

/// Approximate cosine on zero through pi with a reduced Taylor series.
fn cosine(value: f64) -> f64 {
    let (value, sign) = if value > core::f64::consts::FRAC_PI_2 {
        (core::f64::consts::PI - value, -1.0)
    } else {
        (value, 1.0)
    };
    let mut term = 1.0;
    let mut sum = term;
    for index in 1..=8 {
        term *= -value * value / ((2 * index - 1) * (2 * index)) as f64;
        sum += term;
    }
    sign * sum
}

/// Approximate the binary logarithm of a positive finite normal value.
fn logarithm(value: f64) -> f64 {
    if value <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if value < f64::MIN_POSITIVE {
        return logarithm(value * (1u64 << 52) as f64) - 52.0;
    }
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7FF) as i32 - 1023;
    let mantissa = f64::from_bits((bits & ((1u64 << 52) - 1)) | (1023u64 << 52));
    let ratio = (mantissa - 1.0) / (mantissa + 1.0);
    let mut term = ratio;
    let mut sum = 0.0;
    for index in 0..9 {
        sum += term / (2 * index + 1) as f64;
        term *= ratio * ratio;
    }
    f64::from(exponent) + 2.0 * sum * core::f64::consts::LOG2_E
}

/// Calculate four correlations together without changing each sum's order.
fn correlate(samples: &[f64], correlations: &mut [f64]) {
    let (groups, remaining) = correlations.as_chunks_mut::<4>();
    for (group_index, group) in groups.iter_mut().enumerate() {
        let first = group_index * 4;
        let start = first + 3;
        let mut sums = [-0.0; 4];
        for (offset, sum) in sums.iter_mut().enumerate() {
            for index in first + offset..start {
                *sum += samples[index] * samples[index - first - offset];
            }
        }
        for index in start..samples.len() {
            let sample = samples[index];
            for offset in 0..4 {
                sums[offset] += sample * samples[index - first - offset];
            }
        }
        *group = sums;
    }
    for (offset, correlation) in remaining.iter_mut().enumerate() {
        let lag = groups.len() * 4 + offset;
        *correlation = samples[lag..]
            .iter()
            .zip(samples)
            .map(|(&first, &second)| first * second)
            .sum();
    }
}

/// Replace samples after the first with successive differences.
///
/// Four differences of a 33-bit signal remain within 37 signed bits.
#[cfg(test)]
fn difference(samples: &mut [i64]) {
    let mut previous = samples[0];
    for sample in &mut samples[1..] {
        let current = *sample;
        *sample = current - previous;
        previous = current;
    }
}

/// Form fixed residuals within the 37-bit bound for a 33-bit signal.
fn residuals_fixed<const ORDER: usize>(samples: &[i64], residuals: &mut [i64]) {
    for (history, residual) in samples.windows(ORDER + 1).zip(residuals) {
        let prediction = match ORDER {
            1 => history[0],
            2 => 2 * history[1] - history[0],
            3 => 3 * (history[2] - history[1]) + history[0],
            4 => 4 * (history[3] + history[1]) - 6 * history[2] - history[0],
            _ => unreachable!(),
        };
        *residual = history[ORDER] - prediction;
    }
}

/// Form narrow residuals without a separate subtraction pass.
#[inline(never)]
fn residuals_small<const ORDER: usize>(
    samples: &[i16],
    residuals: &mut [i64],
    coefficients: &[i16; 32],
    shift: u8,
) {
    for (history, residual) in samples.windows(ORDER + 1).zip(residuals) {
        let mut prediction = 0i32;
        for offset in 0..ORDER {
            prediction += i32::from(history[ORDER - 1 - offset]) * i32::from(coefficients[offset]);
        }
        *residual = i64::from(history[ORDER]) - i64::from(prediction >> shift);
    }
}

/// Form residuals after the sample and coefficient bound proves 32-bit sums.
#[inline(never)]
fn residuals_narrow<const ORDER: usize>(
    samples: &[i32],
    residuals: &mut [i64],
    coefficients: &[i16; 32],
    shift: u8,
) {
    for (history, residual) in samples.windows(ORDER + 1).zip(residuals) {
        let mut prediction = 0i32;
        for offset in 0..ORDER {
            prediction += history[ORDER - 1 - offset] * i32::from(coefficients[offset]);
        }
        *residual = i64::from(history[ORDER]) - i64::from(prediction >> shift);
    }
}

/// Multiply 16-bit samples and coefficients within the proven 32-bit sum bound.
#[inline(never)]
fn predict_small<const ORDER: usize>(samples: &[i16], sums: &mut [i32], coefficients: &[i16; 32]) {
    for (history, sum) in samples.windows(ORDER).zip(sums) {
        let mut prediction = 0;
        for offset in 0..ORDER {
            prediction += i32::from(history[ORDER - 1 - offset]) * i32::from(coefficients[offset]);
        }
        *sum = prediction;
    }
}

/// Compute narrow prediction sums after the coefficient bound passes.
#[inline(never)]
fn predict_narrow<const ORDER: usize>(samples: &[i32], sums: &mut [i32], coefficients: &[i16; 32]) {
    for (history, sum) in samples.windows(ORDER).zip(sums) {
        let mut prediction = 0;
        for offset in 0..ORDER {
            prediction += history[ORDER - 1 - offset] * i32::from(coefficients[offset]);
        }
        *sum = prediction;
    }
}

/// Compute wide prediction sums within the 33-bit signal bound.
#[inline(never)]
fn predict_wide<const ORDER: usize>(samples: &[i64], sums: &mut [i64], coefficients: &[i16; 32]) {
    for (history, sum) in samples.windows(ORDER).zip(sums) {
        let mut prediction = 0;
        for offset in 0..ORDER {
            prediction += history[ORDER - 1 - offset] * i64::from(coefficients[offset]);
        }
        *sum = prediction;
    }
}

/// Bound the Rice minimum from the sum of folded residuals.
///
/// The cost decreases when the mean exceeds `3 * 2^k`.
/// It cannot decrease when the mean is at most `2^k`.
fn rice_bounds(sum: u64, count: u64) -> (usize, usize) {
    let bound = |divisor: u64| {
        let shift = divisor.leading_zeros().saturating_sub(sum.leading_zeros());
        (shift + u32::from(sum > divisor << shift)).min(30) as usize
    };
    (bound(3 * count), bound(count))
}

/// Fold a legal signed residual into an unsigned Rice value.
fn fold(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// Return the minimum signed width, including one bit for zero.
fn signed_width(value: i64) -> u8 {
    let magnitude = if value < 0 { !value } else { value } as u64;
    (65 - magnitude.leading_zeros()) as u8
}

/// Form exact residuals. The largest LPC sum is below 2^51 in magnitude.
///
/// A signal uses at most 33 bits. Each of 32 coefficients uses at most 15 bits.
fn residual_at(samples: &[i64], index: usize, kind: u8, predictor: Predictor, wasted: u8) -> i64 {
    let order = usize::from(predictor.order);
    let prediction = if kind == 2 {
        match order {
            0 => 0,
            1 => samples[index - 1] >> wasted,
            2 => 2 * (samples[index - 1] >> wasted) - (samples[index - 2] >> wasted),
            3 => {
                3 * ((samples[index - 1] >> wasted) - (samples[index - 2] >> wasted))
                    + (samples[index - 3] >> wasted)
            }
            4 => {
                4 * ((samples[index - 1] >> wasted) + (samples[index - 3] >> wasted))
                    - 6 * (samples[index - 2] >> wasted)
                    - (samples[index - 4] >> wasted)
            }
            _ => unreachable!(),
        }
    } else {
        samples[index - order..index]
            .iter()
            .rev()
            .zip(&predictor.coefficients[..order])
            .map(|(&sample, &coefficient)| (sample >> wasted) * i64::from(coefficient))
            .sum::<i64>()
            >> predictor.shift
    };

    (samples[index] >> wasted) - prediction
}

/// Round bounded finite values. A value near the halfway point stays on its side.
fn rounded(value: f64) -> i64 {
    let integer = value as i64;
    let fraction = value - integer as f64;
    if fraction >= 0.5 {
        integer + 1
    } else if fraction <= -0.5 {
        integer - 1
    } else {
        integer
    }
}

/// Quantize with error feedback and halfway rounding away from zero.
fn quantize(coefficients: &[f64], precision: u8) -> Option<Predictor> {
    let bound = 1i64 << (precision - 1);

    for shift in (0..=15).rev() {
        let mut predictor = Predictor {
            order: coefficients.len() as u8,
            shift,
            precision,
            coefficients: [0; 32],
        };
        let mut feedback = 0.0;
        let mut valid = true;

        for (&coefficient, destination) in coefficients.iter().zip(&mut predictor.coefficients) {
            let value = coefficient * (1u32 << shift) as f64 + feedback;
            if !value.is_finite() || value.abs() > 65536.0 {
                valid = false;
                break;
            }

            let integer = rounded(value);
            if !(-bound..bound).contains(&integer) {
                valid = false;
                break;
            }

            *destination = integer as i16;
            feedback = value - integer as f64;
        }

        if !valid {
            continue;
        }

        let common = predictor.coefficients[..coefficients.len()]
            .iter()
            .fold(0u16, |bits, &coefficient| bits | coefficient as u16)
            .trailing_zeros()
            .min(u32::from(shift));

        predictor.shift -= common as u8;
        predictor.precision = 1;
        for coefficient in &mut predictor.coefficients[..coefficients.len()] {
            *coefficient >>= common;
            predictor.precision = predictor
                .precision
                .max(signed_width(i64::from(*coefficient)));
        }

        return Some(predictor);
    }

    None
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    extern crate std;

    use super::*;

    /// Compare fixed statistics with independent scalar differences at wide boundaries.
    #[test]
    fn fixed_statistics_match_wide_scalar_residuals() {
        for length in [1, 2, 3, 5, 17, 4096] {
            let samples: Vec<_> = (0..length)
                .map(|index| {
                    if index % 2 == 0 {
                        -(1i64 << 32)
                    } else {
                        (1i64 << 32) - 1
                    }
                })
                .collect();
            let sums = SignalAnalysis::new(&samples).fixed_sums;
            for (order, &sum) in sums.iter().take(length.min(5)).enumerate() {
                let predictor = Predictor {
                    order: order as u8,
                    ..Predictor::default()
                };
                let expected: u64 = (order..length)
                    .map(|index| residual_at(&samples, index, 2, predictor, 0).unsigned_abs())
                    .sum();
                assert_eq!(sum, expected);
            }
        }
    }

    /// Reuse fixed statistics after exact division by common low zero bits.
    #[test]
    fn shared_analysis_scales_exactly_for_wasted_bits() {
        let base: Vec<_> = (0..257).map(|index| index * 7919 % 15 - 7).collect();
        let expected = SignalAnalysis::new(&base);
        for shift in 0..=29 {
            let samples: Vec<_> = base.iter().map(|sample| sample << shift).collect();
            let actual = SignalAnalysis::new(&samples);
            assert_eq!(
                actual.fixed_sums.map(|sum| sum >> shift),
                expected.fixed_sums
            );
            assert_eq!(actual.magnitude >> shift, expected.magnitude);
            assert_eq!(actual.common.trailing_zeros(), shift);
        }
        for value in [0, -1, 1, -(1i64 << 32), (1i64 << 32) - 1] {
            let analysis = SignalAnalysis::new(&[value; 17]);
            assert!(analysis.constant);
            assert_eq!(analysis.fixed_sums, [17 * value.unsigned_abs(), 0, 0, 0, 0]);
        }
    }

    /// Check fused subtraction against a wider integer oracle for every order and shift.
    #[test]
    fn fused_residuals_match_wide_oracles() {
        for order in 1..=32 {
            let samples: Vec<i16> = (0..order + 97)
                .map(|index| if index % 2 == 0 { i16::MIN } else { i16::MAX })
                .collect();
            let narrow: Vec<_> = samples
                .iter()
                .map(|&sample| i32::from(sample) * 511)
                .collect();
            let coefficients = [1i16; 32];
            for shift in [0, 1, 7, 15] {
                let mut small_output = vec![0; 97];
                let mut narrow_output = vec![0; 97];
                dispatch_prediction!(
                    &samples,
                    &mut small_output,
                    &coefficients,
                    order,
                    residuals_small,
                    shift
                );
                dispatch_prediction!(
                    &narrow,
                    &mut narrow_output,
                    &coefficients,
                    order,
                    residuals_narrow,
                    shift
                );
                for index in 0..97 {
                    let small_sum: i128 = samples[index..index + order]
                        .iter()
                        .map(|&sample| i128::from(sample))
                        .sum();
                    let narrow_sum: i128 = narrow[index..index + order]
                        .iter()
                        .map(|&sample| i128::from(sample))
                        .sum();
                    assert_eq!(
                        i128::from(small_output[index]),
                        i128::from(samples[index + order]) - (small_sum >> shift)
                    );
                    assert_eq!(
                        i128::from(narrow_output[index]),
                        i128::from(narrow[index + order]) - (narrow_sum >> shift)
                    );
                }
            }
        }
        let mut search = Search::new(65).unwrap();
        search.signal.fill(1i64 << 32);
        search.magnitude = 1 << 32;
        search.predict(
            65,
            3,
            Predictor {
                order: 1,
                precision: 1,
                ..Predictor::default()
            },
        );
        assert!(
            search.residuals[1..]
                .iter()
                .all(|&value| value == 1i64 << 32)
        );
    }

    /// Check the proven estimate floor and exact division at partition boundaries.
    #[test]
    fn estimated_partition_floor_and_division_are_exact() {
        for count in [1u64, 2, 3, 16, 31, 64, 65, 4096, 65535] {
            for magnitude in [0, 1, 2, 3, 15, 16, 17, 65535, i32::MAX as u64] {
                let sum = count * magnitude;
                let parameter = (64 - (sum.saturating_sub(1) / count).leading_zeros()).min(30);
                let quotients = if parameter == 0 {
                    sum * 2
                } else {
                    sum >> (parameter - 1)
                };
                let expected = (count * (u64::from(parameter) + 1) + quotients)
                    .saturating_sub(count / 2)
                    + if parameter <= 14 { 4 } else { 5 };
                assert_eq!(estimated_partition(sum, count), expected);
                assert!(expected >= count.div_ceil(2) + 4);
            }
        }
    }

    /// Compare portable analysis approximations with independent library functions.
    #[test]
    fn analysis_math_matches_standard_functions() {
        for index in 0..=10000 {
            let angle = core::f64::consts::PI * index as f64 / 10000.0;
            assert!((cosine(angle) - angle.cos()).abs() < 1e-11);
            let value = 1.0 + index as f64 / 10000.0;
            assert!((logarithm(value) - value.log2()).abs() < 2e-10);
        }
        for value in [
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            1e-200,
            1e200,
            f64::MAX,
        ] {
            assert!((logarithm(value) - value.log2()).abs() < 2e-10);
        }
        assert_eq!(logarithm(0.0), f64::NEG_INFINITY);
    }

    /// Check every taper weight and both short and odd subdivision lengths.
    #[test]
    fn tukey_windows_match_independent_cosine_weights() {
        let mut search = Search::new(4096).unwrap();
        for length in [1, 2, 11, 12, 24, 33, 65, 97, 129, 4095, 4096] {
            search.windows(length);
            let taper = (length / 12).saturating_sub(1);
            for index in 0..length {
                let distance = index.min(length - 1 - index);
                let expected = if taper != 0 && distance <= taper {
                    0.5 - 0.5 * (core::f64::consts::PI * distance as f64 / taper as f64).cos()
                } else {
                    1.0
                };
                assert!((search.window[index] - expected).abs() < 1e-11);
                assert_eq!(search.window[index], search.window[length - 1 - index]);
            }
            let cached = search.window.clone();
            search.windows(length);
            assert_eq!(cached, search.window);
        }
    }

    /// Preserve the Balanced result, retained residuals, and capacities across signal searches.
    #[test]
    fn finalist_storage_survives_other_signals_and_short_blocks() {
        let mut search = Search::new(257).unwrap();
        let capacities = search.capacities();
        let mut balanced = Candidate::new(257).unwrap();
        let mut slow = Candidate::new(257).unwrap();
        for length in [1, 2, 3, 17, 33, 65, 97, 129, 257] {
            for depth in [4, 16, 24, 32, 33] {
                let samples: Vec<_> = (0..length)
                    .map(|index| ((index as i64 * 7919 % 15) - 7) << (depth - 4))
                    .collect();
                search.windows(length);
                search.signal(&samples, depth, Level::Balanced, &mut balanced);
                assert!(search.seen.len() <= 10);
                search.signal(&samples, depth, Level::Slow, &mut slow);
                assert!(slow.cost <= balanced.cost);
                assert!(search.seen.len() <= 19);
                for candidate in [&balanced, &slow] {
                    if candidate.kind >= 2 {
                        for index in usize::from(candidate.predictor.order)..length {
                            assert_eq!(
                                candidate.residuals[index],
                                residual_at(
                                    &samples,
                                    index,
                                    candidate.kind,
                                    candidate.predictor,
                                    candidate.wasted
                                )
                            );
                        }
                    }
                    let mut expected = Vec::new();
                    let mut writer = Writer::new(&mut expected);
                    candidate.write(&samples, &mut writer);
                    writer.align();
                    let mut actual = Vec::new();
                    let mut writer = Writer::new(&mut actual);
                    search.write(candidate, &samples, &mut writer);
                    writer.align();
                    assert_eq!(actual, expected);
                    assert_eq!(actual.len() as u64, candidate.cost.div_ceil(8));
                }
                assert_eq!(search.capacities(), capacities);
            }
        }
    }

    /// Build quotient sums directly for the exhaustive residual oracle.
    fn statistics(residuals: &[i64]) -> Statistics {
        let mut result = Statistics {
            count: residuals.len() as u64,
            maximum: 30,
            ..Statistics::default()
        };
        for &residual in residuals {
            for (parameter, sum) in result.quotients.iter_mut().enumerate() {
                *sum += fold(residual) >> parameter;
            }
            if residual != 0 {
                result.width = result.width.max(signed_width(residual));
            }
        }
        result
    }

    /// Check packed quotient sums at the largest legal partition size.
    #[test]
    fn packed_quotients_preserve_all_parameter_boundaries() {
        let mut search = Search::new(65535).unwrap();
        for length in [1, 16, 65, 85, 86, 257, 65535] {
            for parameter in 0..=30 {
                for sparse in [false, true] {
                    for (index, value) in search.folded[..length].iter_mut().enumerate() {
                        *value = if sparse && index != 0 {
                            0
                        } else {
                            u32::MAX - 1 - (index as u32 % 13)
                        } >> parameter;
                    }
                    let sum = search.folded[..length]
                        .iter()
                        .map(|&value| u64::from(value))
                        .sum();
                    search.initialize_statistics(1, 0, length, sum, 32);
                    search.prepare_statistics(1, 1);
                    let statistics = &search.statistics[1];
                    assert!(statistics.maximum - statistics.minimum <= 2);
                    for (parameter, &sum) in statistics
                        .quotients
                        .iter()
                        .enumerate()
                        .take(statistics.maximum + 1)
                        .skip(statistics.minimum)
                    {
                        let expected: u64 = search.folded[..length]
                            .iter()
                            .map(|&value| u64::from(value >> parameter))
                            .sum();
                        assert_eq!(sum, expected);
                        assert!(expected < 1 << 18);
                    }
                }
            }
        }
    }

    /// Check shared fixed differences against independent predictor formulas.
    #[test]
    fn shared_fixed_differences_match_scalar_predictions() {
        for length in [1, 2, 4, 5, 17, 4096] {
            let samples: Vec<_> = (0..length)
                .map(|index| [-(1i64 << 32), (1i64 << 32) - 1, 0, -1, 1][index % 5])
                .collect();
            let mut residuals = samples.clone();
            for order in 0..=4.min(length - 1) {
                if order != 0 {
                    difference(&mut residuals[order - 1..]);
                }
                let predictor = Predictor {
                    order: order as u8,
                    ..Predictor::default()
                };
                for (index, &residual) in residuals.iter().enumerate().skip(order) {
                    assert_eq!(residual, residual_at(&samples, index, 2, predictor, 0));
                }
            }
        }
    }

    /// Check convex Rice selection against every legal parameter.
    #[test]
    fn rice_minimum_matches_exhaustive_search() {
        let mut state = 0x9876_5432u32;
        for depth in 0..=31 {
            for length in [1, 3, 16, 65, 256] {
                let residuals: Vec<_> = (0..length)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        let value = i64::from(state & 0x7FFF_FFFF) >> (31 - depth);
                        if state & 1 == 0 { value } else { -value }
                    })
                    .collect();
                let statistics = statistics(&residuals);

                for maximum in [14, 30] {
                    let expected = (0..=maximum)
                        .map(|parameter| {
                            let cost: u64 = residuals
                                .iter()
                                .map(|&value| (fold(value) >> parameter) + 1 + parameter as u64)
                                .sum();
                            (cost, parameter as u8)
                        })
                        .min()
                        .unwrap();
                    assert_eq!(statistics.rice(maximum), expected);
                    let sum = residuals.iter().map(|&value| fold(value)).sum();
                    let (minimum, upper) = rice_bounds(sum, residuals.len() as u64);
                    assert!(upper - minimum <= 2);
                    assert!(statistics.quotients[minimum] <= 3 * residuals.len() as u64);
                    let bounded = Statistics {
                        minimum,
                        maximum: upper,
                        ..statistics
                    };
                    assert_eq!(bounded.rice(maximum), expected);
                }
            }
        }
    }

    /// Check Rice bounds for sparse signals and exact power boundaries.
    #[test]
    fn rice_bounds_preserve_sparse_and_boundary_minima() {
        for length in [1, 3, 16, 65, 256] {
            for parameter in 0..=30 {
                for difference in [-1, 0, 1] {
                    let value = ((1i64 << parameter) + difference).min(2_147_483_647);
                    for sparse in [false, true] {
                        let mut residuals = vec![value; length];
                        if sparse {
                            residuals[1..].fill(0);
                        }
                        let mut bounded = statistics(&residuals);
                        let sum = residuals.iter().map(|&value| fold(value)).sum();
                        (bounded.minimum, bounded.maximum) = rice_bounds(sum, length as u64);
                        for maximum in [14, 30] {
                            let expected = (0..=maximum)
                                .map(|parameter| (bounded.cost(parameter), parameter as u8))
                                .min()
                                .unwrap();
                            assert_eq!(bounded.rice(maximum), expected);
                        }
                    }
                }
            }
        }
    }

    /// Compare grouped correlations with sequential floating-point sums.
    #[test]
    fn grouped_correlations_preserve_float_bits() {
        for length in [1, 4, 17, 33, 97, 4096] {
            for pattern in 0..4 {
                let samples: Vec<_> = (0..length)
                    .map(|index| match pattern {
                        0 => 0.0,
                        1 => -0.0,
                        2 => (index as f64 * 0.731).sin(),
                        _ => (index as f64 * 0.013).cos() * (index % 7) as f64,
                    })
                    .collect();
                let mut actual = [0.0; 33];
                let count = length.min(33);
                correlate(&samples, &mut actual[..count]);
                for (lag, value) in actual[..count].iter().enumerate() {
                    let expected: f64 = samples[lag..]
                        .iter()
                        .zip(&samples)
                        .map(|(&first, &second)| first * second)
                        .sum();
                    assert_eq!(value.to_bits(), expected.to_bits());
                }
            }
        }
    }

    /// Check every fused predictor order against wide scalar arithmetic.
    #[test]
    fn prediction_kernels_match_wide_arithmetic() {
        for order in 1..=32 {
            for length in [0, 1, 7, 8, 9, 31, 97, 4096] {
                let samples: Vec<i32> = (0..length + order)
                    .map(|index| if index % 2 == 0 { -32768 } else { 32767 })
                    .collect();
                let mut coefficients = [0i16; 32];
                for (index, coefficient) in coefficients[..order].iter_mut().enumerate() {
                    *coefficient = if index % 3 == 0 { -511 } else { 511 };
                }
                let small_samples: Vec<_> = samples.iter().map(|&sample| sample as i16).collect();
                let mut small = vec![0i32; length];
                dispatch_prediction!(
                    &small_samples,
                    &mut small,
                    &coefficients,
                    order,
                    predict_small
                );
                let mut narrow = vec![0i32; length];
                dispatch_prediction!(&samples, &mut narrow, &coefficients, order, predict_narrow);
                let wide_samples: Vec<_> = samples
                    .iter()
                    .map(|&value| i64::from(value) << 17)
                    .collect();
                let mut wide = vec![0i64; length];
                dispatch_prediction!(&wide_samples, &mut wide, &coefficients, order, predict_wide);
                for index in 0..length {
                    let expected: i128 = (0..order)
                        .map(|offset| {
                            i128::from(samples[index + order - 1 - offset])
                                * i128::from(coefficients[offset])
                        })
                        .sum();
                    assert_eq!(i128::from(small[index]), expected);
                    assert_eq!(i128::from(narrow[index]), expected);
                    assert_eq!(i128::from(wide[index]), expected << 17);
                }
            }
        }
    }

    /// Check zero-width escapes, the 31-bit limit, and Rice tie ordering.
    #[test]
    fn selects_legal_escapes_and_both_rice_methods() {
        let zeroes = statistics(&[0; 64]);
        assert_eq!(
            zeroes.select(0),
            (
                9,
                Partition {
                    parameter: 0,
                    escape: true
                }
            )
        );

        let narrow = statistics(&[-(1 << 30); 64]);
        assert_eq!(
            narrow.select(0).1,
            Partition {
                parameter: 31,
                escape: true
            }
        );
        let wide = statistics(&[-2_147_483_647; 64]);
        assert!(!wide.select(0).1.escape);
        assert!(!wide.select(1).1.escape);
        assert!(wide.select(1).0 < wide.select(0).0);

        assert_eq!(
            statistics(&[0]).select(0).1,
            Partition {
                parameter: 0,
                escape: false
            }
        );
        assert_eq!(statistics(&[1]).rice(14).1, 0);
    }

    /// Compare optimized partition merging with independent complete layouts.
    #[test]
    fn partition_layouts_match_exhaustive_costs() {
        for shift in [0, 10] {
            let depth = 16 + shift as u8;
            for length in [17, 32, 64, 96, 256, 1024] {
                let mut search = Search::new(length).unwrap();
                for (index, sample) in search.signal.iter_mut().enumerate() {
                    *sample = if index < length / 2 {
                        index as i64 % 5
                    } else {
                        (index as i64 * 1571 % 30001) - 15000
                    };
                }

                for sample in &mut search.signal {
                    *sample <<= shift;
                }

                for order in 0..=4 {
                    let predictor = Predictor {
                        order,
                        ..Predictor::default()
                    };
                    let residuals: Vec<_> = (usize::from(order)..length)
                        .map(|index| residual_at(&search.signal, index, 2, predictor, 0))
                        .collect();
                    let overhead = 8 + u64::from(order) * u64::from(depth) + 6;
                    let mut expected = (u64::MAX, 0, 0);

                    for partition_order in 0..=8 {
                        let count = 1 << partition_order;
                        let partition_size = length / count;
                        if !length.is_multiple_of(count) || partition_size <= usize::from(order) {
                            continue;
                        }
                        for method in 0..=1 {
                            let mut cost = overhead;
                            for index in 0..count {
                                let start =
                                    (index * partition_size).saturating_sub(usize::from(order));
                                let end = (index + 1) * partition_size - usize::from(order);
                                cost += statistics(&residuals[start..end]).select(method).0;
                            }
                            expected = expected.min((cost, partition_order as u8, method));
                        }
                    }

                    let mut best = Candidate::new(search.signal.len()).unwrap();
                    best.cost = u64::MAX;
                    search.evaluate(length, 2, depth, 0, predictor, &mut best);
                    assert_eq!((best.cost, best.partition_order, best.method), expected);
                    best.cost = expected.0 - 1;
                    search.evaluate(length, 2, depth, 0, predictor, &mut best);
                    assert_eq!(best.cost, expected.0 - 1);
                }
            }
        }
    }

    /// Check missing parent parameters and reuse across different residual signals.
    #[test]
    fn partition_cache_preserves_independent_parameter_bounds() {
        let mut search = Search::new(128).unwrap();
        for reverse in [false, true, false] {
            for (index, value) in search.folded.iter_mut().enumerate() {
                *value = if (index < 64) ^ reverse {
                    index as u32 % 3
                } else {
                    u32::MAX - 1 - index as u32
                };
            }
            for index in 0..2 {
                let start = index * 64;
                let end = start + 64;
                let sum = search.folded[start..end]
                    .iter()
                    .map(|&value| u64::from(value))
                    .sum();
                let bits = search.folded[start..end]
                    .iter()
                    .fold(0, |bits, &value| bits | value);
                search.initialize_statistics(
                    2 + index,
                    start,
                    end,
                    sum,
                    (32 - bits.leading_zeros()) as u8,
                );
                search.prepare_statistics(2 + index, 2);
            }
            let sum = search.statistics[2].sum + search.statistics[3].sum;
            search.initialize_statistics(1, 0, 128, sum, 32);
            search.prepare_statistics(1, 2);
            let residuals: Vec<_> = search
                .folded
                .iter()
                .map(|&value| i64::from(value >> 1) ^ -i64::from(value & 1))
                .collect();
            for method in [0, 1] {
                assert_eq!(
                    search.statistics[1].select(method),
                    statistics(&residuals).select(method)
                );
            }
        }
    }

    /// Compare batched serialization with scalar prediction at every supported depth.
    #[test]
    fn batched_output_matches_scalar_output() {
        for depth in 4..=33 {
            for length in [1, 17, 65, 256] {
                let samples: Vec<_> = (0..length)
                    .map(|index| ((index as i64 * 7919 % 15) - 7) << (depth - 4))
                    .collect();
                let mut search = Search::new(length).unwrap();
                let mut best = Candidate::new(search.signal.len()).unwrap();
                search.windows(length);
                search.signal(&samples, depth, Level::Slow, &mut best);
                let mut expected = Vec::new();
                let mut writer = Writer::new(&mut expected);
                best.write(&samples, &mut writer);
                writer.align();
                let mut actual = Vec::new();
                let mut writer = Writer::new(&mut actual);
                search.write(&best, &samples, &mut writer);
                writer.align();
                assert_eq!(actual, expected);
                assert_eq!(actual.len() as u64, best.cost.div_ceil(8));
            }
        }
    }

    /// Check the capped four-bit parameter when all Rice bounds exceed 14.
    #[test]
    fn wide_partitions_keep_the_capped_rice_parameter() {
        let mut search = Search::new(64).unwrap();
        for sample in [-2_147_483_647, 1 << 29] {
            search.signal.fill(sample);
            let mut best = Candidate::new(search.signal.len()).unwrap();
            best.cost = u64::MAX;
            search.evaluate(64, 2, 32, 0, Predictor::default(), &mut best);
            let exact = statistics(&search.signal);
            let expected = (0..=1)
                .map(|method| (14 + exact.select(method).0, method))
                .min()
                .unwrap();
            assert_eq!((best.cost, best.method), expected);
            assert_eq!(best.partition_order, 0);
        }
    }

    /// Check wide prediction arithmetic against an i128 oracle at every LPC order.
    #[test]
    fn all_lpc_orders_use_exact_signed_prediction() {
        let samples: Vec<_> = (0..80)
            .map(|index| {
                if index % 3 == 0 {
                    -(1i64 << 32) + index
                } else {
                    (1i64 << 32) - 1 - index
                }
            })
            .collect();

        for order in 1..=32 {
            for shift in 0..=15 {
                let mut predictor = Predictor {
                    order,
                    shift,
                    precision: 15,
                    ..Predictor::default()
                };
                for (index, coefficient) in predictor.coefficients.iter_mut().enumerate() {
                    *coefficient = if index % 2 == 0 { -16384 } else { 16383 };
                }
                for index in usize::from(order)..samples.len() {
                    let sum: i128 = (0..usize::from(order))
                        .map(|offset| {
                            i128::from(samples[index - 1 - offset])
                                * i128::from(predictor.coefficients[offset])
                        })
                        .sum();
                    let expected = i128::from(samples[index]) - (sum >> shift);
                    assert_eq!(
                        i128::from(residual_at(&samples, index, 3, predictor, 0)),
                        expected
                    );
                }
            }
        }
    }

    /// Reject forbidden residuals without removing the verbatim fallback.
    #[test]
    fn rejects_forbidden_residual_and_empty_first_partition() {
        let mut search = Search::new(4096).unwrap();
        search.signal.fill(-2_147_483_648);
        let mut best = Candidate::new(search.signal.len()).unwrap();
        best.cost = 1_000_000;
        search.evaluate(4096, 2, 32, 0, Predictor::default(), &mut best);
        assert_eq!(best.cost, 1_000_000);

        search.signal.fill(0);
        let predictor = Predictor {
            order: 32,
            precision: 1,
            ..Predictor::default()
        };
        search.evaluate(4096, 3, 32, 0, predictor, &mut best);
        assert!((4096 >> best.partition_order) > 32);
        assert!(best.partition_order <= 6);
    }

    /// Check halfway values and their nearest representable neighbors.
    #[test]
    fn rounding_preserves_values_on_each_side_of_halfway() {
        let below = f64::from_bits(0.5f64.to_bits() - 1);
        let above = f64::from_bits(0.5f64.to_bits() + 1);
        assert_eq!(rounded(below), 0);
        assert_eq!(rounded(0.5), 1);
        assert_eq!(rounded(above), 1);
        assert_eq!(rounded(-below), 0);
        assert_eq!(rounded(-0.5), -1);
        assert_eq!(rounded(-above), -1);
        assert_eq!(rounded(16383.499), 16383);
        assert_eq!(rounded(-16383.5), -16384);
    }

    /// Check optimized residual generation against the scalar predictor for every order.
    #[test]
    fn vectorizable_residuals_match_scalar_predictions() {
        let mut search = Search::new(97).unwrap();
        for (index, sample) in search.signal.iter_mut().enumerate() {
            *sample = (index as i64 * 1789 % 32749) - 16000;
        }

        for order in 1..=32 {
            for shift in [0, 1, 7, 15] {
                let mut predictor = Predictor {
                    order,
                    shift,
                    precision: 15,
                    ..Predictor::default()
                };
                for (index, coefficient) in predictor.coefficients[..usize::from(order)]
                    .iter_mut()
                    .enumerate()
                {
                    *coefficient = if index % 2 == 0 { -1024 } else { 1023 };
                }

                let mut best = Candidate::new(search.signal.len()).unwrap();
                best.cost = u64::MAX;
                search.evaluate(97, 3, 16, 0, predictor, &mut best);
                let wide_cost = best.cost;
                for (narrow, &sample) in search.narrow_signal.iter_mut().zip(&search.signal) {
                    *narrow = sample as i32;
                }
                for (small, &sample) in search.small_signal.iter_mut().zip(&search.signal) {
                    *small = sample as i16;
                }
                for magnitude in [32768, 32767] {
                    search.magnitude = magnitude;
                    best.cost = u64::MAX;
                    search.evaluate(97, 3, 16, 0, predictor, &mut best);
                    assert_eq!(best.cost, wide_cost);
                }
                search.magnitude = 1 << 33;
                for (index, &residual) in best.residuals.iter().enumerate().skip(usize::from(order))
                {
                    assert_eq!(
                        residual,
                        residual_at(&search.signal, index, 3, predictor, 0)
                    );
                }
                assert_ne!(best.cost, u64::MAX);

                let mut bytes = Vec::with_capacity(best.cost.div_ceil(8) as usize);
                let mut writer = Writer::new(&mut bytes);
                best.write(&search.signal, &mut writer);
                writer.align();
                assert_eq!(bytes.len() as u64, best.cost.div_ceil(8));
            }
        }
    }

    /// Check normalized coefficients and invalid analysis values.
    #[test]
    fn quantization_normalizes_and_rejects_nonfinite_coefficients() {
        for precision in [8, 12, 15] {
            let predictor = quantize(&[1.0], precision).unwrap();
            assert_eq!(predictor.coefficients[0], 1);
            assert_eq!(predictor.shift, 0);
            assert_eq!(predictor.precision, 2);

            let predictor = quantize(&[-0.5, 0.25], precision).unwrap();
            assert_eq!(&predictor.coefficients[..2], &[-2, 1]);
            assert_eq!(predictor.shift, 2);
            assert_eq!(predictor.precision, 2);
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            assert!(quantize(&[value], 15).is_none());
        }
    }

    /// Check identical normalized analysis for exact powers of two.
    #[test]
    fn wasted_bit_choices_share_quantized_predictors() {
        for shift in 1..=29 {
            let base: Vec<i64> = (0..129).map(|index| index * 7919 % 15 - 7).collect();
            let samples: Vec<_> = base.iter().map(|sample| sample << shift).collect();
            let mut search = Search::new(samples.len()).unwrap();
            let mut best = Candidate::new(search.signal.len()).unwrap();
            search.windows(samples.len());
            search.signal(&samples, 4 + shift, Level::Slow, &mut best);
            let actual = search.seen.clone();
            search.signal(&base, 4, Level::Slow, &mut best);
            assert_eq!(actual, search.seen);
        }
    }

    /// Preserve shared LPC predictors and finite fallback on degenerate signals.
    #[test]
    fn shared_predictors_are_identical_between_levels() {
        let samples: Vec<_> = (0..129)
            .map(|index| (index * 997 % 65521) as i64 - 32760)
            .collect();
        let mut search = Search::new(samples.len()).unwrap();
        let mut best = Candidate::new(search.signal.len()).unwrap();
        search.windows(samples.len());
        search.signal(&samples, 16, Level::Balanced, &mut best);
        let balanced = search.seen.clone();
        let balanced_cost = best.cost;
        search.signal(&samples, 16, Level::Slow, &mut best);
        assert!(best.cost <= balanced_cost);
        assert!(
            balanced
                .iter()
                .all(|predictor| search.seen.contains(predictor))
        );

        for length in [1, 2, 3, 32, 33, 64, 65] {
            let samples = vec![0; length];
            search.windows(length);
            search.signal(&samples, 33, Level::Slow, &mut best);
            assert_eq!(best.kind, 0);
            assert_eq!(best.wasted, 0);
        }
    }
}
