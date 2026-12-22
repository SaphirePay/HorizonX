use super::*;

#[derive(Clone, Debug)]
pub struct RangeChoiceSampler {
    pub input: Arc<dyn DensitySampler>,
    pub min_inclusive: f32,
    pub max_exclusive: f32,
    pub when_in_range: Arc<dyn DensitySampler>,
    pub when_out_of_range: Arc<dyn DensitySampler>,
}
impl RangeChoiceSampler {
    fn contains(&self, value: f32) -> bool {
        value >= self.min_inclusive && value < self.max_exclusive
    }
}
impl RangeChoiceSampler {
    /// `sample_volume` where the input depends on y alone: the choice is the same
    /// in every column, decided once per layer (the first column's input), and
    /// each side filled over its layers. Apart from the hot path's code.
    #[inline(never)]
    fn sample_volume_by_layer(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        // One column of the input holds every column's values.
        let column = DensityVolume::new(
            [1, volume.sizes()[1] as i32, 1],
            volume.minimum(),
            volume.steps(),
        )?;
        context.with_buffer(column.size(), |context, input| {
            self.input.sample_volume(context, input, column)?;
            let input = &*input;
            fill_layers(context, &*self.when_in_range, volume, buffer, |layer| {
                self.contains(input[layer])
            })?;
            fill_layers(context, &*self.when_out_of_range, volume, buffer, |layer| {
                !self.contains(input[layer])
            })
        })
    }
}
impl DensitySampler for RangeChoiceSampler {
    fn prepare(&self, context: &mut SamplerContext, volume: DensityVolume) -> Result<(), SampleError> {
        self.input.prepare(context, volume)?;
        // A side the whole volume never takes is never sampled (`fill_where`).
        let bottom = volume.minimum()[1];
        let top = bottom.saturating_add((volume.sizes()[1] as i32 - 1).saturating_mul(volume.steps()[1]));
        let (mut inside, mut outside) = (true, true);
        if volume.sizes()[1] > 1
            && let Some((low, high)) = self.input.layer_bounds(context, volume, [bottom, top])
        {
            let (min, max) = (f64::from(self.min_inclusive), f64::from(self.max_exclusive));
            inside = !(high < min || low >= max);
            outside = !(low >= min && high < max);
        }
        if inside {
            self.when_in_range.prepare(context, volume)?;
        }
        if outside {
            self.when_out_of_range.prepare(context, volume)?;
        }
        Ok(())
    }
    fn layer_bounds(&self, context: &SamplerContext, volume: DensityVolume, y: [i32; 2]) -> Option<(f64, f64)> {
        let (low, high) = self.input.layer_bounds(context, volume, y)?;
        let (min, max) = (f64::from(self.min_inclusive), f64::from(self.max_exclusive));
        if low >= min && high < max {
            return self.when_in_range.layer_bounds(context, volume, y);
        }
        if high < min || low >= max {
            return self.when_out_of_range.layer_bounds(context, volume, y);
        }
        let (a, b) = self.when_in_range.layer_bounds(context, volume, y)?;
        let (c, d) = self.when_out_of_range.layer_bounds(context, volume, y)?;
        Some((a.min(c), b.max(d)))
    }
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        if self.contains(self.input.sample_value(context, position)?) {
            self.when_in_range.sample_value(context, position)
        } else {
            self.when_out_of_range.sample_value(context, position)
        }
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        if volume.sizes()[1] > 1
            && volume.sizes()[0] * volume.sizes()[2] >= 64
            && self.input.depends_only_on_y()
        {
            return self.sample_volume_by_layer(context, buffer, volume);
        }
        if volume.sizes()[1] > 1 {
            // Each side is filled only over the layers holding the points that
            // take it (`fill_where`): the same values, with none worked out
            // to be thrown away.
            return context.with_buffer(volume.size(), |context, input| {
                self.input.sample_volume(context, input, volume)?;
                fill_where(context, &*self.when_in_range, volume, buffer, |i| {
                    self.contains(input[i])
                })?;
                fill_where(context, &*self.when_out_of_range, volume, buffer, |i| {
                    !self.contains(input[i])
                })
            });
        }
        // Vanilla evaluates the in-range branch before the selector in bulk.
        self.when_in_range.sample_volume(context, buffer, volume)?;
        context.with_buffer(volume.size(), |context, input| {
            self.input.sample_volume(context, input, volume)?;
            context.with_buffer(volume.size(), |context, outside| {
                self.when_out_of_range
                    .sample_volume(context, outside, volume)?;
                for i in 0..buffer.len() {
                    if !self.contains(input[i]) {
                        buffer[i] = outside[i];
                    }
                }
                Ok(())
            })
        })
    }
}

/// An explicitly compiled value. Distinguishing literal constants here avoids
/// scratch allocation in the constant-endpoint interpolation specializations.
#[derive(Clone, Debug)]
pub enum DensityValue {
    Constant(f32),
    Sampler(Arc<dyn DensitySampler>),
}
impl DensityValue {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        match self {
            Self::Constant(value) => Ok(*value),
            Self::Sampler(sampler) => sampler.sample_value(context, position),
        }
    }
    fn with_volume<T>(
        &self,
        context: &mut SamplerContext,
        volume: DensityVolume,
        use_values: impl FnOnce(&mut SamplerContext, Values<'_>) -> Result<T, SampleError>,
    ) -> Result<T, SampleError> {
        match self {
            Self::Constant(value) => use_values(context, Values::Constant(*value)),
            Self::Sampler(sampler) => context.with_buffer(volume.size(), |context, buffer| {
                sampler.sample_volume(context, buffer, volume)?;
                use_values(context, Values::Buffer(buffer))
            }),
        }
    }
}
#[derive(Clone, Copy)]
enum Values<'a> {
    Constant(f32),
    Buffer(&'a [f32]),
}
impl Values<'_> {
    fn get(self, index: usize) -> f32 {
        match self {
            Self::Constant(value) => value,
            Self::Buffer(buffer) => buffer[index],
        }
    }
}
#[derive(Clone, Debug)]
pub struct LerpSampler {
    pub alpha: Arc<dyn DensitySampler>,
    pub first: DensityValue,
    pub second: DensityValue,
}
fn interpolate(alpha: f32, first: f32, second: f32) -> f32 {
    if alpha == 0.0 {
        first
    } else if alpha == 1.0 {
        second
    } else {
        first + alpha * (second - first)
    }
}
impl DensitySampler for LerpSampler {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        let alpha = self.alpha.sample_value(context, position)?;
        if alpha == 0.0 {
            return self.first.sample_value(context, position);
        }
        if alpha == 1.0 {
            return self.second.sample_value(context, position);
        }
        let first = self.first.sample_value(context, position)?;
        let second = self.second.sample_value(context, position)?;
        Ok(interpolate(alpha, first, second))
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        self.alpha.sample_volume(context, buffer, volume)?;
        if volume.sizes()[1] > 1 {
            // `interpolate` reads only the first value where alpha is 0 and
            // only the second where it's 1: each side is filled only where
            // it's read (`fill_where`).
            let alpha: &[f32] = buffer;
            let mut values = [Vec::new(), Vec::new()];
            for (side, (value, unread)) in [(&self.first, 1.0f32), (&self.second, 0.0)]
                .into_iter()
                .enumerate()
            {
                values[side] = match value {
                    DensityValue::Constant(_) => Vec::new(),
                    DensityValue::Sampler(sampler) => {
                        let mut out = vec![0.0; volume.size()];
                        fill_where(context, &**sampler, volume, &mut out, |i| alpha[i] != unread)?;
                        out
                    }
                };
            }
            let get = |side: usize, value: &DensityValue, i: usize| match value {
                DensityValue::Constant(c) => *c,
                DensityValue::Sampler(_) => values[side][i],
            };
            for (index, alpha) in buffer.iter_mut().enumerate() {
                *alpha = interpolate(
                    *alpha,
                    get(0, &self.first, index),
                    get(1, &self.second, index),
                );
            }
            return Ok(());
        }
        self.first.with_volume(context, volume, |context, first| {
            self.second.with_volume(context, volume, |_, second| {
                for (index, alpha) in buffer.iter_mut().enumerate() {
                    *alpha = interpolate(*alpha, first.get(index), second.get(index));
                }
                Ok(())
            })
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidIntervals;
impl std::fmt::Display for InvalidIntervals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("compiled interval selection requires one more branch than thresholds, at most 256 branches")
    }
}
impl std::error::Error for InvalidIntervals {}

/// Compiled interval selection. Threshold order is preserved, including NaNs
/// and equal thresholds; sorting and codec validation belong to the compiler.
#[derive(Clone, Debug)]
pub struct IntervalSelectSampler {
    input: Arc<dyn DensitySampler>,
    thresholds: Vec<f32>,
    branches: Vec<Arc<dyn DensitySampler>>,
}
impl IntervalSelectSampler {
    pub fn new(
        input: Arc<dyn DensitySampler>,
        thresholds: Vec<f32>,
        branches: Vec<Arc<dyn DensitySampler>>,
    ) -> Result<Self, InvalidIntervals> {
        if branches.len() > 256 || thresholds.len().checked_add(1) != Some(branches.len()) {
            return Err(InvalidIntervals);
        }
        Ok(Self {
            input,
            thresholds,
            branches,
        })
    }
    fn select(&self, value: f32) -> usize {
        self.thresholds
            .iter()
            .position(|threshold| value < *threshold)
            .unwrap_or(self.branches.len() - 1)
    }
}
impl DensitySampler for IntervalSelectSampler {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        let value = self.input.sample_value(context, position)?;
        self.branches[self.select(value)].sample_value(context, position)
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        let total = volume
            .size()
            .checked_mul(self.branches.len())
            .filter(|count| *count <= isize::MAX as usize / size_of::<f32>())
            .ok_or(DensityError::VolumeTooLarge)?;
        self.input.sample_volume(context, buffer, volume)?;
        // Contiguous retained storage replaces a separate allocation per branch.
        // Each child still receives a slice with exactly the logical volume size.
        context.with_buffer(total, |context, values| {
            for (branch, output) in self
                .branches
                .iter()
                .zip(values.chunks_exact_mut(volume.size()))
            {
                branch.sample_volume(context, output, volume)?;
            }
            // Delay every output selection until all child volumes have returned.
            for (index, input) in buffer.iter_mut().enumerate() {
                *input = values[self.select(*input) * volume.size() + index];
            }
            Ok(())
        })
    }
}

/// `fill_where` for a choice made per layer, the same in every column: `want(layer)`.
fn fill_layers(
    context: &mut SamplerContext,
    sampler: &dyn DensitySampler,
    volume: DensityVolume,
    out: &mut [f32],
    want: impl Fn(usize) -> bool,
) -> Result<(), SampleError> {
    let [sx, sy, sz] = volume.sizes();
    let Some(first) = (0..sy).find(|&layer| want(layer)) else {
        return Ok(());
    };
    let last = (first..sy).rev().find(|&layer| want(layer)).unwrap();
    let (start, layers) = y_slab(volume, first, last);
    let slab = if start == 0 && layers == sy {
        volume
    } else {
        volume.y_layers(start, layers)?
    };
    let every = (first..=last).all(|layer| want(layer));
    context.with_buffer(slab.size(), |context, values| {
        sampler.sample_volume(context, values, slab)?;
        for column in 0..sx * sz {
            let to = &mut out[column * sy..(column + 1) * sy];
            let from = &values[column * layers..(column + 1) * layers];
            if every {
                to[first..=last].copy_from_slice(&from[first - start..=last - start]);
                continue;
            }
            for layer in first..=last {
                if want(layer) {
                    to[layer] = from[layer - start];
                }
            }
        }
        Ok(())
    })
}

/// Sets `out[i]` to `sampler`'s value at each point `i` of `volume` where `want(i)`, leaving the
/// others alone. The sampler is sampled over the slab of layers holding those points, rounded
/// out so an interpolated cell starts where it does (`y_slab`), so each value is what sampling
/// the whole volume gives; where that slab is the whole volume, over the whole volume.
fn fill_where(
    context: &mut SamplerContext,
    sampler: &dyn DensitySampler,
    volume: DensityVolume,
    out: &mut [f32],
    want: impl Fn(usize) -> bool,
) -> Result<(), SampleError> {
    let [sx, sy, sz] = volume.sizes();
    let columns = sx * sz;
    let (mut first, mut last) = (usize::MAX, 0);
    for column in 0..columns {
        let base = column * sy;
        if let Some(low) = (0..sy).find(|&layer| want(base + layer)) {
            first = first.min(low);
            let high = (low..sy).rev().find(|&layer| want(base + layer)).unwrap();
            last = last.max(high);
        }
    }
    if first == usize::MAX {
        return Ok(());
    }
    let (start, layers) = y_slab(volume, first, last);
    let slab = if start == 0 && layers == sy {
        volume
    } else {
        volume.y_layers(start, layers)?
    };
    context.with_buffer(slab.size(), |context, values| {
        sampler.sample_volume(context, values, slab)?;
        for column in 0..columns {
            for layer in first..=last {
                let index = column * sy + layer;
                if want(index) {
                    out[index] = values[column * layers + layer - start];
                }
            }
        }
        Ok(())
    })
}
