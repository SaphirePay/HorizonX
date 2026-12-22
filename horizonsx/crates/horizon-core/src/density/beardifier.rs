//! Structure terrain adaptation from ordered rigid pieces and jigsaw junctions.
//! Discovery/filtering of live structure starts is a separate world subsystem.
use super::{DensitySampler, SampleError, SamplerContext, check_buffer};
use crate::noise::DensityVolume;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StructureBounds {
    minimum: [i32; 3],
    maximum: [i32; 3],
}
impl StructureBounds {
    /// Already normalized inclusive bounds. Invalid inputs are rejected rather
    /// than invoking vanilla's development-mode logging/repair path.
    pub fn new(minimum: [i32; 3], maximum: [i32; 3]) -> Option<Self> {
        (0..3)
            .all(|axis| minimum[axis] <= maximum[axis])
            .then_some(Self { minimum, maximum })
    }
    pub fn minimum(self) -> [i32; 3] {
        self.minimum
    }
    pub fn maximum(self) -> [i32; 3] {
        self.maximum
    }
    pub fn contains(self, position: [i32; 3]) -> bool {
        (0..3).all(|i| position[i] >= self.minimum[i] && position[i] <= self.maximum[i])
    }
    fn intersects(self, minimum: [i32; 3], maximum: [i32; 3]) -> bool {
        (0..3).all(|i| self.maximum[i] >= minimum[i] && self.minimum[i] <= maximum[i])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerrainAdjustment {
    None,
    Bury,
    BeardThin,
    BeardBox,
    Encapsulate,
}
#[derive(Clone, Copy, Debug)]
pub struct RigidPiece {
    pub bounds: StructureBounds,
    pub adjustment: TerrainAdjustment,
    pub ground_level_delta: i32,
}
#[derive(Clone, Copy, Debug)]
pub struct JigsawJunction {
    pub source_x: i32,
    pub source_ground_y: i32,
    pub source_z: i32,
}

/// A structure library's terrain kernel: YUNG's API's and MoogsStructureLib's
/// enhanced terrain adaptation (EnhancedTerrainAdaptation.computeDensityFactor).
/// Like vanilla's beard, but with its own size and falloff, and an action
/// above the piece's floor and one below it: bury adds terrain, carve takes
/// it away.
#[derive(Debug)]
pub struct TerrainKernel {
    size: i32,
    /// Density sign above the floor and below it: 1 buries, -1 carves, 0 none.
    top: i32,
    bottom: i32,
    weights: Vec<f32>,
}
impl TerrainKernel {
    /// A kernel `size` blocks across whose weights fall off as
    /// e^(-d²/`distance`). Size 0 is the libraries' NONE: no density.
    pub fn new(size: i32, distance: i32, top: i32, bottom: i32) -> Self {
        let size = size.max(0);
        let radius = size / 2;
        let mut weights = vec![0.; (size as usize).pow(3)];
        for x in 0..size {
            for y in 0..size {
                for z in 0..size {
                    let (kx, ky, kz) = (
                        f64::from(x - radius),
                        f64::from(y - radius) + 0.5,
                        f64::from(z - radius),
                    );
                    let squared = kx * kx + ky * ky + kz * kz;
                    weights[((z * size + x) * size + y) as usize] =
                        crate::jmath::pow(std::f64::consts::E, -squared / f64::from(distance))
                            as f32;
                }
            }
        }
        Self {
            size,
            top,
            bottom,
            weights,
        }
    }
    pub fn radius(&self) -> i32 {
        self.size / 2
    }
    /// The libraries' NONE: no kernel at all.
    pub fn is_none(&self) -> bool {
        self.size == 0
    }
    /// The density at (`dx`, `dy`, `dz`) from the nearest point of a piece
    /// (or a junction), `floor` blocks above the piece's floor.
    fn factor(&self, dx: i32, dy: i32, dz: i32, floor: i32) -> f64 {
        let radius = self.radius();
        let k = [dx, dy, dz].map(|v| v.wrapping_add(radius));
        if k.iter().any(|v| !(0..self.size).contains(v)) {
            return 0.;
        }
        let weight = self.weights[((k[2] * self.size + k[0]) * self.size + k[1]) as usize];
        let floor = f64::from(floor) + 0.5;
        let squared = f64::from(dx) * f64::from(dx) + floor * floor + f64::from(dz) * f64::from(dz);
        // Mth.invSqrt(double): 1 / sqrt, not vanilla beard's fast estimate.
        let multiplier = (floor * (1. / (squared / 2.).sqrt()) / 2.).abs();
        let sign = if floor > 0. { self.top } else { self.bottom };
        multiplier * f64::from(weight) * f64::from(sign)
    }
}
/// A rigid piece's box under a terrain kernel (already moved, padded or cut
/// to a band as the piece's adaptation says).
#[derive(Clone, Debug)]
pub struct KernelPiece {
    pub bounds: StructureBounds,
    pub kernel: Arc<TerrainKernel>,
}
/// A jigsaw junction under a terrain kernel; `source` holds the ground
/// height with the adaptation's offset.
#[derive(Clone, Debug)]
pub struct KernelJunction {
    pub source: [i32; 3],
    pub kernel: Arc<TerrainKernel>,
}

#[derive(Clone, Debug, Default)]
pub struct Beardifier {
    pieces: Vec<RigidPiece>,
    junctions: Vec<JigsawJunction>,
    kernel_pieces: Vec<KernelPiece>,
    kernel_junctions: Vec<KernelJunction>,
    affected: Option<StructureBounds>,
}
impl Beardifier {
    /// Matches the runtime constructor. A missing affected box makes the entire
    /// sampler empty, even when the supplied component lists are nonempty.
    pub fn new(
        pieces: Vec<RigidPiece>,
        junctions: Vec<JigsawJunction>,
        affected: Option<StructureBounds>,
    ) -> Self {
        Self {
            pieces,
            junctions,
            affected,
            ..Self::default()
        }
    }
    /// Adds terrain kernels' pieces and junctions, summed after vanilla's
    /// density in double precision as the libraries' Beardifier mixins do.
    /// `affected` must cover them.
    pub fn with_kernels(
        mut self,
        pieces: Vec<KernelPiece>,
        junctions: Vec<KernelJunction>,
    ) -> Self {
        self.kernel_pieces = pieces;
        self.kernel_junctions = junctions;
        self
    }
    /// The pieces and junctions whose terms can be other than 0 in the column at
    /// `x`, `z`, in order: a bury reaches under 6 blocks across, a beard and an
    /// encapsulation under 12 (`bury` is 0 from a squared distance of 36, `beard`
    /// outside its kernel's 24 blocks).
    fn reaching(&self, x: i32, z: i32, pieces: &mut Vec<usize>, junctions: &mut Vec<usize>) {
        pieces.clear();
        junctions.clear();
        for (index, piece) in self.pieces.iter().enumerate() {
            let low = piece.bounds.minimum;
            let high = piece.bounds.maximum;
            let dx = i64::from(0.max(low[0].wrapping_sub(x).max(x.wrapping_sub(high[0]))));
            let dz = i64::from(0.max(low[2].wrapping_sub(z).max(z.wrapping_sub(high[2]))));
            let reaches = match piece.adjustment {
                TerrainAdjustment::None => false,
                TerrainAdjustment::Bury => dx * dx + dz * dz < 36,
                TerrainAdjustment::Encapsulate => dx * dx + dz * dz < 144,
                TerrainAdjustment::BeardThin | TerrainAdjustment::BeardBox => dx < 12 && dz < 12,
            };
            if reaches {
                pieces.push(index);
            }
        }
        for (index, junction) in self.junctions.iter().enumerate() {
            let dx = x.wrapping_sub(junction.source_x);
            let dz = z.wrapping_sub(junction.source_z);
            if (-12..12).contains(&dx) && (-12..12).contains(&dz) {
                junctions.push(index);
            }
        }
    }
    /// `sample_unchecked` of each height of a column (`first`, then every `step`),
    /// over the pieces and junctions `reaching` found for it, with no mods'
    /// kernels: `column` starts at 0 and gets each term in the same order, only at
    /// the heights where it can be other than 0.
    fn add_reaching(
        &self,
        [x, z]: [i32; 2],
        [first, step]: [i32; 2],
        pieces: &[usize],
        junctions: &[usize],
        column: &mut [f32],
    ) {
        let kernel = kernel();
        // The column's samples from `low` to `high`, with their heights.
        fn between(
            column: &mut [f32],
            [first, step]: [i32; 2],
            [low, high]: [i64; 2],
        ) -> impl Iterator<Item = (i32, &mut f32)> {
            let (first, step) = (i64::from(first), i64::from(step.max(1)));
            let len = column.len() as i64;
            let start = (low - first + step - 1).div_euclid(step).clamp(0, len);
            let end = ((high - first).div_euclid(step) + 1).clamp(start, len);
            column[start as usize..end as usize]
                .iter_mut()
                .enumerate()
                .map(move |(i, value)| ((first + (start + i as i64) * step) as i32, value))
        }
        for &index in pieces {
            let piece = &self.pieces[index];
            let low = piece.bounds.minimum;
            let high = piece.bounds.maximum;
            let dx = 0.max(low[0].wrapping_sub(x).max(x.wrapping_sub(high[0])));
            let dz = 0.max(low[2].wrapping_sub(z).max(z.wrapping_sub(high[2])));
            let ground = low[1].wrapping_add(piece.ground_level_delta);
            let (bottom, top) = match piece.adjustment {
                TerrainAdjustment::None => continue,
                TerrainAdjustment::Bury | TerrainAdjustment::BeardThin => (ground, ground),
                TerrainAdjustment::BeardBox => (ground, high[1].max(ground)),
                TerrainAdjustment::Encapsulate => (low[1], high[1].max(low[1])),
            };
            let reach = [i64::from(bottom) - 12, i64::from(top) + 12];
            for (y, value) in between(column, [first, step], reach) {
                let dy = y.wrapping_sub(ground);
                *value += match piece.adjustment {
                    TerrainAdjustment::None => 0.,
                    TerrainAdjustment::Bury => bury(dx as f32, dy as f32 / 2., dz as f32),
                    TerrainAdjustment::BeardThin => beard(kernel, dx, dy, dz, dy) * 0.8,
                    TerrainAdjustment::BeardBox => {
                        let distance = 0.max(ground.wrapping_sub(y).max(y.wrapping_sub(high[1])));
                        beard(kernel, dx, distance, dz, dy) * 0.8
                    }
                    TerrainAdjustment::Encapsulate => {
                        let distance = 0.max(low[1].wrapping_sub(y).max(y.wrapping_sub(high[1])));
                        bury(dx as f32 / 2., distance as f32 / 2., dz as f32 / 2.) * 0.8
                    }
                };
            }
        }
        for &index in junctions {
            let junction = &self.junctions[index];
            let dx = x.wrapping_sub(junction.source_x);
            let dz = z.wrapping_sub(junction.source_z);
            let ground = i64::from(junction.source_ground_y);
            for (y, value) in between(column, [first, step], [ground - 12, ground + 12]) {
                let dy = y.wrapping_sub(junction.source_ground_y);
                *value += beard(kernel, dx, dy, dz, dy) * 0.4;
            }
        }
    }
    fn sample_unchecked(&self, [x, y, z]: [i32; 3]) -> f32 {
        let mut value = 0.;
        // The kernel is a process-wide constant; resolving it once keeps the
        // per-piece and per-junction beard evaluations off the OnceLock.
        let kernel = kernel();
        for piece in &self.pieces {
            let low = piece.bounds.minimum;
            let high = piece.bounds.maximum;
            let dx = 0.max(low[0].wrapping_sub(x).max(x.wrapping_sub(high[0])));
            let dz = 0.max(low[2].wrapping_sub(z).max(z.wrapping_sub(high[2])));
            let ground = low[1].wrapping_add(piece.ground_level_delta);
            let dy = y.wrapping_sub(ground);
            let distance_y = match piece.adjustment {
                TerrainAdjustment::None => 0,
                TerrainAdjustment::Bury | TerrainAdjustment::BeardThin => dy,
                TerrainAdjustment::BeardBox => {
                    0.max(ground.wrapping_sub(y).max(y.wrapping_sub(high[1])))
                }
                TerrainAdjustment::Encapsulate => {
                    0.max(low[1].wrapping_sub(y).max(y.wrapping_sub(high[1])))
                }
            };
            value += match piece.adjustment {
                TerrainAdjustment::None => 0.,
                TerrainAdjustment::Bury => bury(dx as f32, distance_y as f32 / 2., dz as f32),
                TerrainAdjustment::BeardThin | TerrainAdjustment::BeardBox => {
                    beard(kernel, dx, distance_y, dz, dy) * 0.8
                }
                TerrainAdjustment::Encapsulate => {
                    bury(dx as f32 / 2., distance_y as f32 / 2., dz as f32 / 2.) * 0.8
                }
            };
        }
        for junction in &self.junctions {
            let dx = x.wrapping_sub(junction.source_x);
            let dy = y.wrapping_sub(junction.source_ground_y);
            let dz = z.wrapping_sub(junction.source_z);
            value += beard(kernel, dx, dy, dz, dy) * 0.4;
        }
        if self.kernel_pieces.is_empty() && self.kernel_junctions.is_empty() {
            return value;
        }
        let mut density = f64::from(value);
        for piece in &self.kernel_pieces {
            let (low, high) = (piece.bounds.minimum, piece.bounds.maximum);
            let d: [i32; 3] = std::array::from_fn(|i| {
                0.max(
                    low[i]
                        .wrapping_sub([x, y, z][i])
                        .max([x, y, z][i].wrapping_sub(high[i])),
                )
            });
            density += piece
                .kernel
                .factor(d[0], d[1], d[2], y.wrapping_sub(low[1]))
                * 0.8;
        }
        for junction in &self.kernel_junctions {
            let d: [i32; 3] =
                std::array::from_fn(|i| [x, y, z][i].wrapping_sub(junction.source[i]));
            density += junction.kernel.factor(d[0], d[1], d[2], d[1]) * 0.4;
        }
        density as f32
    }
}
impl DensitySampler for Beardifier {
    /// 0 exactly where the heights fall outside the box the structures affect, as
    /// sampling gives there; inside it, each term's greatest reach: a bury is
    /// 0..1, a beard's factor at most 1/sqrt(2) by the kernel at most 1, weighted
    /// 0.8 (a piece) or 0.4 (a junction), an encapsulation 0..0.8. Terrain kernels
    /// of mods bound nothing. Unit-step volumes only: a strided bulk fill floors its first lattice
    /// point, which can lie outside the box and still be other than 0.
    fn layer_bounds(&self, _: &SamplerContext, volume: DensityVolume, y: [i32; 2]) -> Option<(f64, f64)> {
        if volume.steps() != [1; 3] {
            return None;
        }
        let (minimum, maximum) = (volume.minimum(), volume.maximum());
        let low = [minimum[0], y[0], minimum[2]];
        let high = [maximum[0], y[1], maximum[2]];
        let Some(bounds) = self.affected else {
            return Some((0.0, 0.0));
        };
        if !bounds.intersects(low, high) {
            return Some((0.0, 0.0));
        }
        if !self.kernel_pieces.is_empty() || !self.kernel_junctions.is_empty() {
            return None;
        }
        // A little past 1/sqrt(2) for the fast inverse square root's error.
        const BEARD: f64 = 0.75;
        let (mut down, mut up) = (0.0f64, 0.0f64);
        for piece in &self.pieces {
            match piece.adjustment {
                TerrainAdjustment::None => {}
                TerrainAdjustment::Bury => up += 1.0,
                TerrainAdjustment::BeardThin | TerrainAdjustment::BeardBox => {
                    down += BEARD * 0.8;
                    up += BEARD * 0.8;
                }
                TerrainAdjustment::Encapsulate => up += 0.8,
            }
        }
        let junctions = self.junctions.len() as f64 * BEARD * 0.4;
        Some((-down - junctions, up + junctions))
    }
    fn sample_value(&self, _: &mut SamplerContext, position: [i32; 3]) -> Result<f32, SampleError> {
        Ok(
            if self
                .affected
                .is_some_and(|bounds| bounds.contains(position))
            {
                self.sample_unchecked(position)
            } else {
                0.
            },
        )
    }
    fn sample_volume(
        &self,
        _: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_buffer(buffer, volume)?;
        buffer.fill(0.);
        let Some(bounds) = self.affected else {
            return Ok(());
        };
        let minimum = volume.minimum();
        if !bounds.intersects(minimum, volume.maximum()) {
            return Ok(());
        }
        let steps = volume.steps();
        let sizes = volume.sizes();
        // Deliberately floor, not ceil: the first bulk lattice sample can lie
        // below the affected bounds and is evaluated without the scalar guard.
        let low: [i32; 3] = std::array::from_fn(|i| {
            bounds.minimum[i]
                .wrapping_sub(minimum[i])
                .max(0)
                .div_euclid(steps[i])
        });
        let high: [i32; 3] = std::array::from_fn(|i| {
            ((sizes[i] - 1) as i32).min(
                bounds.maximum[i]
                    .wrapping_sub(minimum[i])
                    .div_euclid(steps[i]),
            )
        });
        // Without mods' kernels, each column sums only the pieces and junctions
        // that reach it: the others give exactly 0 at every height there, which
        // adds nothing to the sum, so each value is `sample_unchecked`'s.
        let by_column = self.kernel_pieces.is_empty() && self.kernel_junctions.is_empty();
        let (mut pieces, mut junctions) = (Vec::new(), Vec::new());
        for z in low[2]..=high[2] {
            for x in low[0]..=high[0] {
                let column_x = minimum[0].wrapping_add(x.wrapping_mul(steps[0]));
                let column_z = minimum[2].wrapping_add(z.wrapping_mul(steps[2]));
                if by_column {
                    self.reaching(column_x, column_z, &mut pieces, &mut junctions);
                    if low[1] > high[1] || (pieces.is_empty() && junctions.is_empty()) {
                        continue;
                    }
                    let start = volume
                        .index([x as usize, low[1] as usize, z as usize])
                        .expect("bounded structure density indices");
                    let column = &mut buffer[start..=start + (high[1] - low[1]) as usize];
                    let first = minimum[1].wrapping_add(low[1].wrapping_mul(steps[1]));
                    self.add_reaching(
                        [column_x, column_z],
                        [first, steps[1]],
                        &pieces,
                        &junctions,
                        column,
                    );
                    continue;
                }
                for y in low[1]..=high[1] {
                    let index = volume
                        .index([x as usize, y as usize, z as usize])
                        .expect("bounded structure density indices");
                    let point = [
                        column_x,
                        minimum[1].wrapping_add(y.wrapping_mul(steps[1])),
                        column_z,
                    ];
                    buffer[index] = self.sample_unchecked(point);
                }
            }
        }
        Ok(())
    }
}
fn bury(x: f32, y: f32, z: f32) -> f32 {
    let squared = (x * x + y * y) + z * z;
    if squared >= 36. {
        0.
    } else {
        1. - squared.sqrt() / 6.
    }
}
fn beard(kernel: &[f32; 13824], x: i32, y: i32, z: i32, ground_delta: i32) -> f32 {
    let indices = [x, y, z].map(|v| v.wrapping_add(12));
    if indices.iter().any(|v| !(0..24).contains(v)) {
        return 0.;
    }
    let vertical = ground_delta as f32 + 0.5;
    let squared = (x as f32 * x as f32 + vertical * vertical) + z as f32 * z as f32;
    let factor = (-vertical * fast_inverse_sqrt(f64::from(squared / 2.)) as f32) / 2.;
    factor * kernel[((indices[2] * 24 + indices[0]) * 24 + indices[1]) as usize]
}
fn fast_inverse_sqrt(value: f64) -> f64 {
    let half = 0.5 * value;
    let bits = 6_910_469_410_427_058_090i64.wrapping_sub((value.to_bits() as i64) >> 1);
    let estimate = f64::from_bits(bits as u64);
    estimate * (1.5 - half * estimate * estimate)
}
fn kernel() -> &'static [f32; 13824] {
    static KERNEL: OnceLock<[f32; 13824]> = OnceLock::new();
    KERNEL.get_or_init(|| {
        std::array::from_fn(|i| {
            let z = (i / 576) as f64 - 12.;
            let x = ((i / 24) % 24) as f64 - 12.;
            let y = (i % 24) as f64 - 12. + 0.5;
            let squared = (x * x + y * y) + z * z;
            crate::jmath::pow(std::f64::consts::E, -squared / 16.) as f32
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(beardifier: &Beardifier, position: [i32; 3]) -> f32 {
        beardifier
            .sample_value(&mut SamplerContext::default(), position)
            .unwrap()
    }

    /// YUNG's carved top (kernel 24, distance 24, carve above, nothing
    /// below) around a 5-block cube, values worked out from
    /// EnhancedTerrainAdaptation.computeDensityFactor.
    #[test]
    fn kernel_pieces_carve_above_the_floor_only() {
        let kernel = Arc::new(TerrainKernel::new(24, 24, -1, 0));
        let bounds = StructureBounds::new([0; 3], [4; 3]).unwrap();
        let affected = StructureBounds::new([-20; 3], [20; 3]);
        let b = Beardifier::new(Vec::new(), Vec::new(), affected)
            .with_kernels(vec![KernelPiece { bounds, kernel }], Vec::new());
        // Inside, on the floor: |0.5 / sqrt(0.125) / 2| * e^(-0.25/24) * -0.8.
        assert!((sample(&b, [2, 0, 2]) + 0.559_823_4).abs() < 1e-6);
        // Three blocks east: |0.5 / sqrt(4.625) / 2| * e^(-9.25/24) * -0.8.
        assert!((sample(&b, [7, 0, 2]) + 0.063_254_3).abs() < 1e-6);
        // Below the floor the bottom action (none) applies; past the radius
        // nothing does.
        assert_eq!(sample(&b, [2, -3, 2]), 0.);
        assert_eq!(sample(&b, [17, 2, 2]), 0.);
    }

    /// A volume's columns, summed a piece at a time over the heights it reaches,
    /// hold each point's own sum bit for bit.
    #[test]
    fn volumes_match_their_points() {
        use crate::random::{LegacyRandom, RandomSource};
        let adjustments = [
            TerrainAdjustment::None,
            TerrainAdjustment::Bury,
            TerrainAdjustment::BeardThin,
            TerrainAdjustment::BeardBox,
            TerrainAdjustment::Encapsulate,
        ];
        let mut shaped = 0;
        for seed in 0..60 {
            let mut random = LegacyRandom::new(seed);
            let mut next = |low: i32, high: i32| low + random.next_int_bound(high - low).unwrap();
            let pieces = (0..next(1, 9))
                .map(|_| {
                    let low = [next(-20, 30), next(-10, 50), next(-20, 30)];
                    let high = low.map(|v| v + next(0, 14));
                    RigidPiece {
                        bounds: StructureBounds::new(low, high).unwrap(),
                        adjustment: adjustments[next(0, 5) as usize],
                        ground_level_delta: next(-3, 18),
                    }
                })
                .collect();
            let junctions = (0..next(0, 7))
                .map(|_| JigsawJunction {
                    source_x: next(-14, 30),
                    source_ground_y: next(-10, 60),
                    source_z: next(-14, 30),
                })
                .collect();
            let affected = StructureBounds::new([-8, -5, -9], [13, 55, 30]);
            let b = Beardifier::new(pieces, junctions, affected);
            for (sizes, minimum, steps) in [
                ([16, 80, 16], [0, -16, 0], [1; 3]),
                ([5, 11, 5], [-3, -13, 2], [4, 8, 4]),
                ([3, 1, 2], [1, 20, 1], [1; 3]),
            ] {
                let volume = DensityVolume::new(sizes, minimum, steps).unwrap();
                let mut values = vec![1.0; volume.size()];
                b.sample_volume(&mut SamplerContext::default(), &mut values, volume)
                    .unwrap();
                for z in 0..sizes[2] as usize {
                    for x in 0..sizes[0] as usize {
                        for y in 0..sizes[1] as usize {
                            let at = [x, y, z];
                            let point: [i32; 3] =
                                std::array::from_fn(|i| minimum[i] + at[i] as i32 * steps[i]);
                            let value = values[volume.index(at).unwrap()];
                            if affected.unwrap().contains(point) {
                                let expected = b.sample_unchecked(point);
                                assert_eq!(value.to_bits(), expected.to_bits(), "{seed} {point:?}");
                                shaped += u32::from(value != 0.0);
                            } else if steps == [1; 3] {
                                assert_eq!(value.to_bits(), 0, "{seed} {point:?}");
                            }
                        }
                    }
                }
            }
        }
        assert!(shaped > 10_000, "{shaped}");
    }

    #[test]
    fn kernel_junctions_bury_at_four_tenths() {
        let kernel = Arc::new(TerrainKernel::new(24, 24, 1, 1));
        let b = Beardifier::new(
            Vec::new(),
            Vec::new(),
            StructureBounds::new([-20; 3], [80; 3]),
        )
        .with_kernels(
            Vec::new(),
            vec![KernelJunction {
                source: [0, 64, 0],
                kernel,
            }],
        );
        assert!((sample(&b, [0, 64, 0]) - 0.279_911_7).abs() < 1e-6);
        assert!(sample(&b, [0, 60, 0]) > 0.);
        assert!(TerrainKernel::new(0, 0, 1, 1).is_none());
    }
}
