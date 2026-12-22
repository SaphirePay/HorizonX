//! Compiled density samplers for Java Edition 26.3.
//!
//! Evaluation primitives and an initial graph compiler; complete terrain
//! generation is pending. Bulk evaluation retains its own floating-point path.
use crate::{
    geometry::Axis,
    noise::{DensityError, DensityVolume, Noise},
};
use std::sync::Arc;

mod beardifier;
pub use beardifier::{
    Beardifier, JigsawJunction, KernelJunction, KernelPiece, RigidPiece, StructureBounds,
    TerrainAdjustment, TerrainKernel,
};
mod cache;
mod world_fields;
pub use world_fields::{
    BlendDensitySampler, ContextBoundSampler, DensityBlender, EmptyBlender, WorldField, WorldFields,
};
mod end_islands;
pub use end_islands::EndIslandSampler;
pub mod graph;
pub use cache::CachingDensitySampler;
mod arithmetic;
mod interpolation;
mod interval;
pub use interpolation::InterpolatedSampler;
pub use interval::{Interval, IntervalError};
mod rounding;
mod selection;
pub use rounding::{RoundMode, RoundSampler};
mod power;
pub use power::{PowerSampler, compile_constant_exponent};
mod slice;
pub use slice::{SliceAxes, SliceSampler};
mod spline;
pub use spline::{CubicSpline, MultipointSpline, SplineError, SplinePoint, SplineSampler};
mod surface;
pub use surface::{FindTopSurfaceSampler, compile_surface_search};
mod terrain_noise;
pub use arithmetic::{BinaryOp, BinarySampler, UnaryOp, UnarySampler};
pub use selection::{
    DensityValue, IntervalSelectSampler, InvalidIntervals, LerpSampler, RangeChoiceSampler,
};
pub use terrain_noise::{
    BlendedFbmSet, BlendedNoise, DistanceMetric, DistanceToPointSampler, ShiftNoiseKind,
    compile_shift_noise, create_blended_fbm,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleError {
    Volume(DensityError),
    ZeroGradientPeriod,
    ExactBufferSizeRequired,
    CacheIdOutOfRange,
    RecursiveCache,
    SurfaceRequiresSingleLayer,
    SurfaceSearchOverflow,
}
impl From<DensityError> for SampleError {
    fn from(value: DensityError) -> Self {
        Self::Volume(value)
    }
}
impl std::fmt::Display for SampleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Volume(error) => error.fmt(f),
            Self::SurfaceRequiresSingleLayer => {
                f.write_str("surface search requires a single Y layer")
            }
            Self::SurfaceSearchOverflow => {
                f.write_str("surface search crossed the integer height domain")
            }
            Self::CacheIdOutOfRange => f.write_str("density cache id exceeds 65535"),
            Self::RecursiveCache => f.write_str("density cache reentered its own evaluation"),
            Self::ExactBufferSizeRequired => {
                f.write_str("this density sampler requires exactly a volume-sized output")
            }
            Self::ZeroGradientPeriod => {
                f.write_str("repeating gradient has a zero coordinate period")
            }
        }
    }
}
impl std::error::Error for SampleError {}

/// Worker-owned temporary storage. Samplers can be shared across workers; their
/// scratch buffers cannot. World fields are immutable for an evaluation context.
#[derive(Debug, Default)]
pub struct SamplerContext {
    scratch: Vec<Vec<f32>>,
    caches: Option<Vec<cache::CacheCell>>,
    fields: WorldFields,
    sparse: bool,
    /// Planes of y-fixed slices already sampled (`with_planes`).
    planes: Option<std::collections::HashMap<slice::PlaneKey, Vec<f32>>>,
    /// While a chunk's fill keeps them (`keep_corners`): each interpolated
    /// sampler's corners over the chunk, by the sampler, for `layer_bounds` and
    /// for the fill of part of the chunk to read rather than sample again.
    corners: Option<Vec<(usize, DensityVolume, Vec<f32>)>>,
    /// The worker's interpolated corners on its chunks' edges, kept from chunk to
    /// chunk (`share_edges`), so a neighbour's fill reads them rather than sampling
    /// them again: a corner's value is its position's alone where no world field
    /// (old chunks, structures) is bound.
    edges: Option<EdgeStore>,
    /// Whether this chunk's interpolated corners may be read from and kept in `edges`.
    sharing: bool,
}
/// Corner columns by sampler, x, z and the column's first y and length.
#[derive(Debug, Default)]
struct EdgeStore {
    columns: std::collections::HashMap<(usize, i32, i32, i32, usize), (u64, Box<[f32]>)>,
    serial: u64,
    /// Chunks of the current window, and how many read a kept edge.
    window: u32,
    used: u32,
    /// The serial of the last chunk counted in `used`.
    counted: u64,
    /// Chunks left to go without keeping edges: with workers side by side a
    /// chunk's neighbours are mostly another worker's, and keeping edges nobody
    /// reads only costs memory traffic.
    paused: u32,
}
/// Chunks a worker judges its edges' use over, the least share of them that must
/// read one for it to keep on, and how long it stops keeping them otherwise.
const EDGE_WINDOW: u32 = 64;
const EDGE_MIN_USED: u32 = EDGE_WINDOW / 2;
const EDGE_PAUSE: u32 = 512;
/// Chunks whose edges a worker keeps: a row of a square of chunks, with room.
const EDGE_CHUNKS: u64 = 256;
impl SamplerContext {
    fn with_buffer<T>(
        &mut self,
        size: usize,
        sample: impl FnOnce(&mut Self, &mut [f32]) -> Result<T, SampleError>,
    ) -> Result<T, SampleError> {
        let mut buffer = self.scratch.pop().unwrap_or_default();
        buffer.resize(size, 0.0);
        let result = sample(self, &mut buffer);
        self.scratch.push(buffer);
        result
    }
    /// Start an independent evaluation, retaining only temporary scratch buffers.
    /// Cached scalar/volume results and world bindings must not cross chunks or
    /// graphs, whose cache IDs can refer to different functions.
    pub fn reset(&mut self) {
        self.caches = self.caches.as_ref().map(|_| Vec::new());
        self.fields = WorldFields::default();
        self.corners = None;
        self.sharing = false;
        if let Some(planes) = &mut self.planes {
            planes.clear();
        }
    }
    /// Release retained storage between worlds or after unusually large work.
    pub fn clear_scratch(&mut self) {
        self.scratch.clear();
        self.edges = None;
    }
    /// Keep interpolated samplers' corners from now (`DensitySampler::prepare`),
    /// or stop and forget them.
    pub fn keep_corners(&mut self, keep: bool) {
        self.corners = keep.then(Vec::new);
    }
    /// The kept corners of sampler `key` over `coarse`, copied into `out`, where
    /// some kept corners hold them (`DensityVolume::y_slab_in`).
    fn kept_corners(&self, key: usize, coarse: DensityVolume, out: &mut [f32]) -> bool {
        let Some(corners) = &self.corners else {
            return false;
        };
        let Some((kept, values)) = corners
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, kept, values)| (kept, values))
        else {
            return false;
        };
        // `coarse` is a box of the kept grid's corners: its offset along each axis.
        if coarse.steps() != kept.steps() {
            return false;
        }
        let mut offset = [0usize; 3];
        for axis in 0..3 {
            let d = i64::from(coarse.minimum()[axis]) - i64::from(kept.minimum()[axis]);
            let step = i64::from(kept.steps()[axis]);
            if d < 0 || d % step != 0 {
                return false;
            }
            offset[axis] = (d / step) as usize;
            if offset[axis] + coarse.sizes()[axis] > kept.sizes()[axis] {
                return false;
            }
        }
        let [sx, layers, sz] = coarse.sizes();
        let [kx, kept_layers, _] = kept.sizes();
        for z in 0..sz {
            for x in 0..sx {
                let from = ((offset[0] + x) + (offset[2] + z) * kx) * kept_layers + offset[1];
                let to = (x + z * sx) * layers;
                out[to..to + layers].copy_from_slice(&values[from..from + layers]);
            }
        }
        true
    }
    /// Keep sampler `key`'s corners over `coarse`, the first it has while corners
    /// are kept.
    fn keep_corner_grid(&mut self, key: usize, coarse: DensityVolume, values: &[f32]) {
        if let Some(corners) = &mut self.corners
            && !corners.iter().any(|(k, _, _)| *k == key)
        {
            corners.push((key, coarse, values.to_vec()));
        }
    }
    /// Share interpolated corners on chunk edges between this worker's chunks
    /// while `on` (a chunk with no world fields bound), or not for this chunk.
    pub fn share_edges(&mut self, on: bool) {
        self.sharing = false;
        if !on {
            return;
        }
        let edges = self.edges.get_or_insert_with(EdgeStore::default);
        if edges.paused > 0 {
            edges.paused -= 1;
            return;
        }
        if edges.window == EDGE_WINDOW {
            let (used, window) = (edges.used, edges.window);
            edges.window = 0;
            edges.used = 0;
            if used < EDGE_MIN_USED && window > 0 {
                edges.paused = EDGE_PAUSE;
                edges.columns = Default::default();
                return;
            }
        }
        edges.window += 1;
        self.sharing = true;
        edges.serial += 1;
        if edges.columns.len() as u64 > EDGE_CHUNKS * 64 {
            let keep = edges.serial.saturating_sub(EDGE_CHUNKS);
            edges.columns.retain(|_, (serial, _)| *serial >= keep);
        }
    }
    /// Fill `samples` over `coarse` for sampler `key`: its edge columns kept by
    /// neighbours are copied, the rest sampled by `sample` over the box of
    /// columns they leave. False, with nothing done, where no edge is kept.
    fn fill_from_edges(
        &mut self,
        key: usize,
        coarse: DensityVolume,
        samples: &mut [f32],
        sample: &dyn Fn(&mut Self, &mut [f32], DensityVolume) -> Result<(), SampleError>,
    ) -> Result<bool, SampleError> {
        let [sx, sy, sz] = coarse.sizes();
        if !self.sharing || sx < 3 || sz < 3 {
            return Ok(false);
        }
        let Some(edges) = &self.edges else {
            return Ok(false);
        };
        let [mx, my, mz] = coarse.minimum();
        let [step_x, _, step_z] = coarse.steps();
        let id = |x: usize, z: usize| {
            (
                key,
                mx.wrapping_add((x as i32).wrapping_mul(step_x)),
                mz.wrapping_add((z as i32).wrapping_mul(step_z)),
                my,
                sy,
            )
        };
        let has = |(x, z): (usize, usize)| edges.columns.contains_key(&id(x, z));
        let west = (0..sz).map(|z| (0, z)).all(has);
        let east = (0..sz).map(|z| (sx - 1, z)).all(has);
        let north = (0..sx).map(|x| (x, 0)).all(has);
        let south = (0..sx).map(|x| (x, sz - 1)).all(has);
        if !(west || east || north || south) {
            return Ok(false);
        }
        if let Some(edges) = &mut self.edges
            && edges.counted != edges.serial
        {
            edges.counted = edges.serial;
            edges.used += 1;
        }
        let Some(edges) = &self.edges else {
            return Ok(false);
        };
        let x0 = usize::from(west);
        let x1 = sx - usize::from(east);
        let z0 = usize::from(north);
        let z1 = sz - usize::from(south);
        for z in 0..sz {
            for x in 0..sx {
                if (x0..x1).contains(&x) && (z0..z1).contains(&z) {
                    continue;
                }
                let start = (x + z * sx) * sy;
                samples[start..start + sy].copy_from_slice(&edges.columns[&id(x, z)].1);
            }
        }
        let inner = DensityVolume::new(
            [(x1 - x0) as i32, sy as i32, (z1 - z0) as i32],
            [
                mx.wrapping_add((x0 as i32).wrapping_mul(step_x)),
                my,
                mz.wrapping_add((z0 as i32).wrapping_mul(step_z)),
            ],
            coarse.steps(),
        )?;
        self.with_buffer(inner.size(), |context, part| {
            sample(context, part, inner)?;
            let width = x1 - x0;
            for z in z0..z1 {
                for x in x0..x1 {
                    let from = ((x - x0) + (z - z0) * width) * sy;
                    let to = (x + z * sx) * sy;
                    samples[to..to + sy].copy_from_slice(&part[from..from + sy]);
                }
            }
            let _ = context;
            Ok(())
        })?;
        Ok(true)
    }
    /// Keep sampler `key`'s edge columns of `coarse` for the worker's next chunks.
    fn keep_edges(&mut self, key: usize, coarse: DensityVolume, samples: &[f32]) {
        let [sx, sy, sz] = coarse.sizes();
        if !self.sharing || sx < 3 || sz < 3 {
            return;
        }
        let Some(edges) = &mut self.edges else {
            return;
        };
        let [mx, my, mz] = coarse.minimum();
        let [step_x, _, step_z] = coarse.steps();
        let serial = edges.serial;
        for z in 0..sz {
            for x in 0..sx {
                if x != 0 && x != sx - 1 && z != 0 && z != sz - 1 {
                    continue;
                }
                let start = (x + z * sx) * sy;
                edges.columns.insert(
                    (
                        key,
                        mx.wrapping_add((x as i32).wrapping_mul(step_x)),
                        mz.wrapping_add((z as i32).wrapping_mul(step_z)),
                        my,
                        sy,
                    ),
                    (serial, samples[start..start + sy].into()),
                );
            }
        }
    }
    /// Whether every kept corner grid's cells tile boxes of `cell` blocks starting
    /// at `origin`: each grid's step divides `cell` and a grid corner lies at
    /// `origin`. A fill of such a box then starts at its cells' first corners, as
    /// the whole volume's does. True where no corners are kept.
    pub fn corner_grids_tile(&self, origin: [i32; 3], cell: [i32; 3]) -> bool {
        self.corners.iter().flatten().all(|(_, grid, _)| {
            (0..3).all(|axis| {
                let step = grid.steps()[axis];
                step > 0
                    && cell[axis] % step == 0
                    && (i64::from(origin[axis]) - i64::from(grid.minimum()[axis]))
                        .rem_euclid(i64::from(step))
                        == 0
            })
        })
    }
    /// The kept corners of sampler `key`.
    fn corner_grid(&self, key: usize) -> Option<(DensityVolume, &[f32])> {
        self.corners
            .as_ref()?
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, kept, values)| (*kept, values.as_slice()))
    }
}

pub trait DensitySampler: std::fmt::Debug + Send + Sync {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError>;

    /// The slice length is the logical buffer size. Some samplers fill its tail;
    /// others leave it untouched. A short buffer is rejected before any writes.
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_buffer(buffer, volume)?;
        visit(volume, |index, position| {
            buffer[index] = self.sample_value(context, position)?;
            Ok(())
        })
    }

    /// Work out and keep (`SamplerContext::keep_corners`) the corners every
    /// interpolated sampler under this one samples for `volume`, ahead of a fill
    /// of part of it. Samplers that interpolate nothing have nothing to do.
    fn prepare(&self, _context: &mut SamplerContext, _volume: DensityVolume) -> Result<(), SampleError> {
        Ok(())
    }
    /// Bounds on what a fill of `volume` gives at its blocks from height `y[0]` to
    /// `y[1]`, from the corners kept for it (`prepare`), or `None` where they
    /// don't bound it. A caller proves with a margin: the bounds are interval
    /// arithmetic in `f64` over `f32` values.
    fn layer_bounds(&self, _context: &SamplerContext, _volume: DensityVolume, _y: [i32; 2]) -> Option<(f64, f64)> {
        None
    }

    /// Whether every value is a function of the y coordinate alone, the same at
    /// every x and z, with nothing cached or read from the context: a choice on
    /// it may then be decided once per layer of a volume.
    fn depends_only_on_y(&self) -> bool {
        false
    }
}
/// Layers `first..=last` of `volume`, rounded down to start where the whole volume does or at
/// a y that is a multiple of 48, where an interpolated cell of every height vanilla allows (4,
/// 8, 12 and 16 blocks) starts. An interpolated fill sums its way up each cell from the cell's
/// bottom, so a slab that starts there gives each of its points what the whole volume gives;
/// every other sampler is a function of the point. Returns the first layer and the count.
pub(crate) fn y_slab(volume: DensityVolume, first: usize, last: usize) -> (usize, usize) {
    let mut start = first;
    while start > 0 && volume.block(Axis::Y, start).unwrap().rem_euclid(48) != 0 {
        start -= 1;
    }
    (start, last + 1 - start)
}
fn check_buffer(buffer: &[f32], volume: DensityVolume) -> Result<(), SampleError> {
    if buffer.len() < volume.size() {
        Err(DensityError::BufferTooShort.into())
    } else {
        Ok(())
    }
}
fn check_exact_buffer(buffer: &[f32], volume: DensityVolume) -> Result<(), SampleError> {
    check_buffer(buffer, volume)?;
    if buffer.len() != volume.size() {
        Err(SampleError::ExactBufferSizeRequired)
    } else {
        Ok(())
    }
}
fn visit(
    volume: DensityVolume,
    mut cell: impl FnMut(usize, [i32; 3]) -> Result<(), SampleError>,
) -> Result<(), SampleError> {
    let [sx, sy, sz] = volume.sizes();
    let mut index = 0;
    for z in 0..sz {
        let bz = volume.block(Axis::Z, z).unwrap();
        for x in 0..sx {
            let bx = volume.block(Axis::X, x).unwrap();
            for y in 0..sy {
                cell(index, [bx, volume.block(Axis::Y, y).unwrap(), bz])?;
                index += 1;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct ConstantSampler(pub f32);
impl DensitySampler for ConstantSampler {
    fn sample_value(&self, _: &mut SamplerContext, _: [i32; 3]) -> Result<f32, SampleError> {
        Ok(self.0)
    }
    fn sample_volume(
        &self,
        _: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_buffer(buffer, volume)?;
        buffer.fill(self.0);
        Ok(())
    }
    fn layer_bounds(&self, _: &SamplerContext, _: DensityVolume, _: [i32; 2]) -> Option<(f64, f64)> {
        let value = f64::from(self.0);
        (!value.is_nan()).then_some((value, value))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TilingMode {
    ClampToEdge,
    Repeat,
    MirroredRepeat,
}

#[derive(Clone, Copy, Debug)]
pub struct GradientSampler {
    axis: Axis,
    tiling: TilingMode,
    from: i32,
    to: i32,
    period: i32,
    value: f32,
    factor: f32,
}
impl GradientSampler {
    pub fn new(
        axis: Axis,
        tiling: TilingMode,
        from: i32,
        to: i32,
        from_value: f32,
        to_value: f32,
    ) -> Self {
        let period = to.wrapping_sub(from);
        Self {
            axis,
            tiling,
            from,
            to,
            period,
            value: from_value,
            factor: (to_value - from_value) / period as f32,
        }
    }
    pub fn compute(&self, coordinate: i32) -> Result<f32, SampleError> {
        let distance = match self.tiling {
            TilingMode::ClampToEdge => coordinate
                .clamp(self.from.min(self.to), self.from.max(self.to))
                .wrapping_sub(self.from),
            TilingMode::Repeat | TilingMode::MirroredRepeat => {
                if self.period == 0 {
                    return Err(SampleError::ZeroGradientPeriod);
                }
                let delta = coordinate.wrapping_sub(self.from);
                // Java floorDiv/floorMod wrap MIN / -1, and round toward -infinity.
                let mut cycle = delta.wrapping_div(self.period);
                let mut remainder = delta.wrapping_rem(self.period);
                if remainder != 0 && (delta ^ self.period) < 0 {
                    cycle = cycle.wrapping_sub(1);
                    remainder = remainder.wrapping_add(self.period);
                }
                if self.tiling == TilingMode::MirroredRepeat && cycle & 1 != 0 {
                    self.period.wrapping_sub(remainder)
                } else {
                    remainder
                }
            }
        };
        Ok(self.value + distance as f32 * self.factor)
    }
}
impl DensitySampler for GradientSampler {
    fn sample_value(&self, _: &mut SamplerContext, position: [i32; 3]) -> Result<f32, SampleError> {
        self.compute(position[self.axis as usize])
    }
    fn depends_only_on_y(&self) -> bool {
        self.axis == Axis::Y
    }
    /// A clamped ramp up y only rises or only falls, rounding included, so its
    /// ends bound it exactly.
    fn layer_bounds(&self, _: &SamplerContext, _: DensityVolume, y: [i32; 2]) -> Option<(f64, f64)> {
        if self.axis != Axis::Y || !matches!(self.tiling, TilingMode::ClampToEdge) {
            return None;
        }
        let [a, b] = [f64::from(self.compute(y[0]).ok()?), f64::from(self.compute(y[1]).ok()?)];
        (!a.is_nan() && !b.is_nan()).then(|| (a.min(b), a.max(b)))
    }
    fn sample_volume(
        &self,
        _: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_buffer(buffer, volume)?;
        let [sx, sy, sz] = volume.sizes();
        for coordinate in 0..volume.sizes()[self.axis as usize] {
            let value = self.compute(volume.block(self.axis, coordinate).unwrap())?;
            match self.axis {
                Axis::X => {
                    for z in 0..sz {
                        let start = (coordinate + z * sx) * sy;
                        buffer[start..start + sy].fill(value);
                    }
                }
                Axis::Y => {
                    for z in 0..sz {
                        for x in 0..sx {
                            buffer[(x + z * sx) * sy + coordinate] = value;
                        }
                    }
                }
                Axis::Z => {
                    let start = coordinate * sx * sy;
                    buffer[start..start + sx * sy].fill(value);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct NoiseSampler {
    pub noise: Arc<dyn Noise>,
    pub xz_scale: f64,
    pub y_scale: f64,
}
impl DensitySampler for NoiseSampler {
    fn sample_value(
        &self,
        _: &mut SamplerContext,
        [x, y, z]: [i32; 3],
    ) -> Result<f32, SampleError> {
        Ok(self.noise.get3(
            x as f64 * self.xz_scale,
            y as f64 * self.y_scale,
            z as f64 * self.xz_scale,
        ))
    }
    fn sample_volume(
        &self,
        _: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_buffer(buffer, volume)?;
        buffer.fill(0.0);
        Ok(self
            .noise
            .add_to_volume(buffer, volume, self.xz_scale, self.y_scale, 1.0)?)
    }
}

/// Compiled XZ or XYZ shifted noise. `None` selects vanilla's XZ specialization;
/// it must not add a synthetic zero Y shift (that would change signed zeros).
#[derive(Clone, Debug)]
pub struct ShiftedNoiseSampler {
    pub source: NoiseSampler,
    pub shift_x: Arc<dyn DensitySampler>,
    pub shift_y: Option<Arc<dyn DensitySampler>>,
    pub shift_z: Arc<dyn DensitySampler>,
}
impl DensitySampler for ShiftedNoiseSampler {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        let x = position[0] as f64 * self.source.xz_scale
            + self.shift_x.sample_value(context, position)? as f64;
        let mut y = position[1] as f64 * self.source.y_scale;
        if let Some(shift) = &self.shift_y {
            y += shift.sample_value(context, position)? as f64;
        }
        let z = position[2] as f64 * self.source.xz_scale
            + self.shift_z.sample_value(context, position)? as f64;
        Ok(self.source.noise.get3(x, y, z))
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_buffer(buffer, volume)?;
        self.shift_x.sample_volume(context, buffer, volume)?;
        if let Some(shift_y) = &self.shift_y {
            context.with_buffer(volume.size(), |context, y| {
                shift_y.sample_volume(context, y, volume)?;
                context.with_buffer(volume.size(), |context, z| {
                    self.shift_z.sample_volume(context, z, volume)?;
                    self.sample_shifted_volume(buffer, volume, Some(y), z)
                })
            })
        } else {
            context.with_buffer(volume.size(), |context, z| {
                self.shift_z.sample_volume(context, z, volume)?;
                self.sample_shifted_volume(buffer, volume, None, z)
            })
        }
    }
}
impl ShiftedNoiseSampler {
    fn sample_shifted_volume(
        &self,
        buffer: &mut [f32],
        volume: DensityVolume,
        shift_y: Option<&[f32]>,
        shift_z: &[f32],
    ) -> Result<(), SampleError> {
        visit(volume, |index, [x, y, z]| {
            let x = x as f64 * self.source.xz_scale + buffer[index] as f64;
            let mut y = y as f64 * self.source.y_scale;
            if let Some(shift) = shift_y {
                y += shift[index] as f64;
            }
            let z = z as f64 * self.source.xz_scale + shift_z[index] as f64;
            buffer[index] = self.source.noise.get3(x, y, z);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
