//! Preliminary surface density sampling scoped to one material context.
use super::{MaterialRuleError, MaterialSurfaceQueries};
use crate::{registry::BlockStateId, worldgen::DecodeError};
use horizon_core::{
    density::{DensitySampler, SamplerContext},
    noise::{DensityVolume, Noise},
    position::BlockPos,
};
use std::{collections::BTreeSet, sync::Arc};

/// A lazy unit-spaced XZ plane and scalar fallback for preliminary heights.
/// Construct a fresh provider for each material context, with that world's
/// compiled preliminary-surface density root and bound sampler context.
pub struct MaterialDensitySources<S: MaterialSurfaceQueries> {
    surface: S,
    expected: DensityVolume,
    densities: Vec<BoundDensity>,
    /// Eagerly sampled volumes, shared by bindings of the same density root.
    buffers: Vec<Vec<f32>>,
    veins: Vec<Vein>,
    retained_samples: usize,
    plane: DensityVolume,
    sampler: Arc<dyn DensitySampler>,
    context: SamplerContext,
    buffer: Option<Vec<f32>>,
    /// The preliminary surface over a plane sampled before (`plane_values`), which
    /// `retarget` reads a column of rather than sampling it again.
    known_plane: Option<(DensityVolume, Vec<f32>)>,
}
struct BoundDensity {
    sampler: Arc<dyn DensitySampler>,
    buffer: Option<usize>,
    /// Its entry in `veins` instead of a buffer over the whole volume.
    vein: Option<usize>,
}
/// An ore vein's density over the chunk, by tiles of 4x4 columns: most chunks
/// have no vein, which the interpolated noises' corners prove a tile at a time.
struct Vein {
    sampler: Arc<dyn DensitySampler>,
    tiles: [Tile; 16],
}
enum Tile {
    /// Not sampled yet.
    Unknown,
    /// At most 0 at every block.
    Never,
    Values(Vec<f32>),
}
/// Columns a side of a tile, and the blocks its lowest layer must start a
/// multiple of (an interpolated cell's height).
const TILE: usize = 4;
const TILE_LAYER: i32 = 8;
impl<S: MaterialSurfaceQueries> MaterialDensitySources<S> {
    pub fn sampler_context_mut(&mut self) -> &mut SamplerContext {
        &mut self.context
    }
    /// Re-target the per-cell bindings to one block. A carver reuses one worker
    /// across every restored dirt block, so the 1×1×1 volumes the bindings and
    /// the preliminary plane sample must follow the cell; the compiled rule is
    /// kept.
    pub fn retarget(&mut self, position: [i32; 3]) -> Result<(), DecodeError> {
        let volume = DensityVolume::new([1; 3], position, [1; 3])
            .map_err(|_| DecodeError::Field("material density volume"))?;
        let plane = DensityVolume::new([1; 3], [position[0], 0, position[2]], [1; 3])
            .map_err(|_| DecodeError::Field("material preliminary plane"))?;
        self.expected = volume;
        self.plane = plane;
        // The plane is sampled lazily at the new x/z, unless it was before: a
        // plane's column is the same however wide the plane it's sampled in.
        self.buffer = None;
        if let Some((known, values)) = &self.known_plane
            && let Some(index) = known.index_of_block([position[0], 0, position[2]])
        {
            self.buffer = Some(vec![values[index]]);
        }
        let mut sampled = vec![false; self.buffers.len()];
        let mut pending = Vec::new();
        for bound in &self.densities {
            let Some(buffer) = bound.buffer else { continue };
            if sampled.get(buffer).copied().unwrap_or(true) {
                continue;
            }
            sampled[buffer] = true;
            pending.push((bound.sampler.clone(), buffer));
        }
        for (sampler, buffer) in pending {
            let out = &mut self.buffers[buffer];
            out.resize(volume.size(), 0.0);
            sampler.sample_volume(&mut self.context, out, volume)?;
        }
        Ok(())
    }
    /// The preliminary surface sampled over its plane, if it was.
    pub fn plane_values(&self) -> Option<(DensityVolume, Vec<f32>)> {
        self.buffer.as_ref().map(|values| (self.plane, values.clone()))
    }
    /// A plane sampled before (`plane_values`), for `retarget` to read from.
    pub fn set_known_plane(&mut self, known: Option<(DensityVolume, Vec<f32>)>) {
        self.known_plane = known;
    }
    /// The tile holding the column at `x`, `z`, and the column's place in it.
    #[inline]
    fn tile_of(&self, x: i32, z: i32) -> Option<(usize, usize)> {
        let [mx, _, mz] = self.expected.minimum();
        let lx = x.wrapping_sub(mx) as u32 as usize;
        let lz = z.wrapping_sub(mz) as u32 as usize;
        (lx < 16 && lz < 16)
            .then(|| (lx / TILE + lz / TILE * 4, lx % TILE + lz % TILE * TILE))
    }
    /// Sample `count` layers of a tile from layer `start` (a cell's first); the
    /// others are at most 0.
    fn sample_tile(
        &mut self,
        vein: usize,
        tile: usize,
        start: usize,
        count: usize,
    ) -> Result<(), horizon_core::density::SampleError> {
        let whole = tile_volume(self.expected, tile)?;
        let part = whole.y_layers(start, count)?;
        let mut sampled = vec![0.0; part.size()];
        let sampler = self.veins[vein].sampler.clone();
        sampler.sample_volume(&mut self.context, &mut sampled, part)?;
        let height = whole.sizes()[1];
        let values = if count == height {
            sampled
        } else {
            let mut values = vec![-1.0; whole.size()];
            for (to, from) in values.chunks_exact_mut(height).zip(sampled.chunks_exact(count)) {
                to[start..start + count].copy_from_slice(from);
            }
            values
        };
        self.veins[vein].tiles[tile] = Tile::Values(values);
        Ok(())
    }
    pub fn into_parts(self) -> (S, SamplerContext) {
        (self.surface, self.context)
    }
    pub fn new(
        surface: S,
        expected: DensityVolume,
        sampler: Arc<dyn DensitySampler>,
        context: SamplerContext,
    ) -> Result<Self, DecodeError> {
        let [sx, _, sz] = expected.sizes();
        // Bound retained allocation. Normal chunk planes contain 256 samples.
        if sx * sz > 1 << 20 {
            return Err(DecodeError::Field("material preliminary plane size"));
        }
        let [x, _, z] = expected.minimum();
        let plane = DensityVolume::new([sx as i32, 1, sz as i32], [x, 0, z], [1; 3])
            .map_err(|_| DecodeError::Field("material preliminary plane"))?;
        Ok(Self {
            surface,
            expected,
            densities: Vec::new(),
            buffers: Vec::new(),
            veins: Vec::new(),
            retained_samples: 0,
            plane,
            sampler,
            context,
            buffer: None,
            known_plane: None,
        })
    }
}
impl<S: MaterialSurfaceQueries> MaterialSurfaceQueries for MaterialDensitySources<S> {
    fn bind_density(
        &mut self,
        sampler: Arc<dyn DensitySampler>,
        eager: bool,
    ) -> Result<usize, DecodeError> {
        if self.densities.len() >= 32768
            || (eager
                && (self.expected.size() > 1 << 20
                    || self.retained_samples + self.expected.size() > 1 << 24))
        {
            return Err(DecodeError::Field("material density storage bound"));
        }
        let shared = self
            .densities
            .iter()
            .find(|bound| bound.buffer.is_some() && Arc::ptr_eq(&bound.sampler, &sampler))
            .and_then(|bound| bound.buffer);
        let buffer = match (eager, shared) {
            (false, _) => None,
            // Sampling a root over the same volume and context is deterministic,
            // so a second binding (iron and copper veins' richness) reuses it.
            (true, Some(buffer)) => Some(buffer),
            (true, None) => {
                let mut buffer = vec![0.0; self.expected.size()];
                sampler.sample_volume(&mut self.context, &mut buffer, self.expected)?;
                self.retained_samples += buffer.len();
                self.buffers.push(buffer);
                Some(self.buffers.len() - 1)
            }
        };
        let index = self.densities.len();
        self.densities.push(BoundDensity { sampler, buffer, vein: None });
        Ok(index)
    }
    fn bind_vein(&mut self, sampler: Arc<dyn DensitySampler>, gate: bool) -> Result<usize, DecodeError> {
        let volume = self.expected;
        if volume.steps() != [1; 3]
            || volume.sizes()[0] != 16
            || volume.sizes()[2] != 16
            || volume.sizes()[1] < 2
            || self.densities.len() >= 32768
        {
            return self.bind_density(sampler, true);
        }
        let shared = self.veins.iter().position(|vein| Arc::ptr_eq(&vein.sampler, &sampler));
        if shared.is_none() && gate {
            sampler.prepare(&mut self.context, volume)?;
        }
        // A tile's fill gives the whole volume's values where it starts at the
        // interpolated cells' first corners.
        if !self
            .context
            .corner_grids_tile(volume.minimum(), [TILE as i32, TILE_LAYER, TILE as i32])
        {
            return self.bind_density(sampler, true);
        }
        let vein = match shared {
            Some(vein) => vein,
            None => {
                self.veins.push(Vein { sampler: sampler.clone(), tiles: [const { Tile::Unknown }; 16] });
                self.veins.len() - 1
            }
        };
        if gate {
            let bottom = volume.minimum()[1];
            let top = bottom + volume.sizes()[1] as i32 - 1;
            for tile in 0..16 {
                if !matches!(self.veins[vein].tiles[tile], Tile::Unknown) {
                    continue;
                }
                let part = tile_volume(volume, tile)?;
                let never = |context: &SamplerContext, low: i32, high: i32| {
                    sampler
                        .layer_bounds(context, part, [low, high.min(top)])
                        .is_some_and(|(_, high)| high <= 0.0)
                };
                if never(&self.context, bottom, top) {
                    self.veins[vein].tiles[tile] = Tile::Never;
                    continue;
                }
                // Only the layers of cells from the first to the last that can
                // hold the vein are sampled.
                let layers = (top - bottom) / TILE_LAYER + 1;
                let open = |context: &SamplerContext, layer: i32| {
                    let low = bottom + layer * TILE_LAYER;
                    !never(context, low, low + TILE_LAYER - 1)
                };
                let Some(first) = (0..layers).find(|&layer| open(&self.context, layer)) else {
                    self.veins[vein].tiles[tile] = Tile::Never;
                    continue;
                };
                let last = (first..layers).rev().find(|&layer| open(&self.context, layer)).unwrap_or(first);
                let height = volume.sizes()[1];
                let start = (first * TILE_LAYER) as usize;
                let count = ((last + 1) * TILE_LAYER).min(height as i32) as usize - start;
                self.sample_tile(vein, tile, start, count)?;
            }
        }
        let index = self.densities.len();
        self.densities.push(BoundDensity { sampler, buffer: None, vein: Some(vein) });
        Ok(index)
    }
    fn never_positive(&self, index: usize, x: i32, z: i32, low: i32, high: i32) -> bool {
        let Some(vein) = self.densities.get(index).and_then(|bound| bound.vein) else {
            return false;
        };
        let bottom = self.expected.minimum()[1];
        low >= bottom
            && i64::from(high) < i64::from(bottom) + self.expected.sizes()[1] as i64
            && self
                .tile_of(x, z)
                .is_some_and(|(tile, _)| matches!(self.veins[vein].tiles[tile], Tile::Never))
    }
    fn density(&mut self, index: usize, position: BlockPos) -> Result<f32, MaterialRuleError> {
        let source = self
            .densities
            .get(index)
            .ok_or(MaterialRuleError::MissingDensityProvider)?;
        let position = [position.x, position.y, position.z];
        if let Some(vein) = source.vein
            && let Some((tile, column)) = self.tile_of(position[0], position[2])
        {
            let height = self.expected.sizes()[1];
            let y = position[1].wrapping_sub(self.expected.minimum()[1]) as u32 as usize;
            if y < height {
                if matches!(self.veins[vein].tiles[tile], Tile::Unknown) {
                    self.sample_tile(vein, tile, 0, height)?;
                }
                return Ok(match &self.veins[vein].tiles[tile] {
                    Tile::Values(values) => values[column * height + y],
                    // Read only for being above 0.
                    _ => -1.0,
                });
            }
        }
        let source = &self.densities[index];
        if let Some(buffer) = source.buffer {
            if let Some(index) = block_index(self.expected, position) {
                return Ok(self.buffers[buffer][index]);
            }
        }
        Ok(source.sampler.sample_value(&mut self.context, position)?)
    }
    fn density_column(&self, index: usize, x: i32, z: i32) -> Option<(&[f32], i32)> {
        let bound = self.densities.get(index)?;
        if let Some(vein) = bound.vein {
            let (tile, column) = self.tile_of(x, z)?;
            let height = self.expected.sizes()[1];
            return match &self.veins[vein].tiles[tile] {
                Tile::Values(values) => Some((
                    &values[column * height..(column + 1) * height],
                    self.expected.minimum()[1],
                )),
                _ => None,
            };
        }
        let buffer = bound.buffer?;
        let volume = self.expected;
        if volume.steps() != [1; 3] {
            return None;
        }
        let [mx, my, mz] = volume.minimum();
        let [sx, sy, sz] = volume.sizes();
        let lx = x.wrapping_sub(mx) as u32 as usize;
        let lz = z.wrapping_sub(mz) as u32 as usize;
        if lx >= sx || lz >= sz {
            return None;
        }
        // `block_index`'s layout: y fastest, then x, then z.
        let start = (lx + lz * sx) * sy;
        Some((&self.buffers[buffer][start..start + sy], my))
    }
    fn preliminary_surface(&mut self, position: BlockPos) -> Result<f32, MaterialRuleError> {
        let position = [position.x, 0, position.z];
        if let Some(index) = self.plane.index_of_block(position) {
            if self.buffer.is_none() {
                // Retain the allocation and partial writes if sampling fails.
                let buffer = self.buffer.insert(vec![0.0; self.plane.size()]);
                self.sampler
                    .sample_volume(&mut self.context, buffer, self.plane)?;
            }
            Ok(self.buffer.as_ref().unwrap()[index])
        } else {
            Ok(self.sampler.sample_value(&mut self.context, position)?)
        }
    }
    fn possible_biomes(&self) -> Option<BTreeSet<String>> {
        self.surface.possible_biomes()
    }
    fn biome(&mut self, position: BlockPos) -> Result<Option<Arc<str>>, MaterialRuleError> {
        self.surface.biome(position)
    }
    fn biome_id(&mut self, position: BlockPos) -> Result<Option<u32>, MaterialRuleError> {
        self.surface.biome_id(position)
    }
    fn biome_index(&self, name: &str) -> Option<Option<u32>> {
        self.surface.biome_index(name)
    }
    fn melts_frozen_ocean(
        &mut self,
        biome: &str,
        position: BlockPos,
        sea_level: i32,
    ) -> Result<bool, MaterialRuleError> {
        self.surface.melts_frozen_ocean(biome, position, sea_level)
    }
    fn cold_enough_to_snow(
        &mut self,
        biome: &str,
        position: BlockPos,
        sea_level: i32,
    ) -> Result<bool, MaterialRuleError> {
        self.surface.cold_enough_to_snow(biome, position, sea_level)
    }
    fn bind_noise(&mut self, name: &str) -> Result<Arc<dyn Noise>, DecodeError> {
        self.surface.bind_noise(name)
    }
    fn surface_depth(&mut self, x: i32, z: i32) -> i32 {
        self.surface.surface_depth(x, z)
    }
    fn surface_secondary(&mut self, x: i32, z: i32) -> f64 {
        self.surface.surface_secondary(x, z)
    }
    fn band(&mut self, position: BlockPos) -> Result<BlockStateId, MaterialRuleError> {
        self.surface.band(position)
    }
}

/// Tile `tile` of a 16x16 `volume`, all its layers.
fn tile_volume(
    volume: DensityVolume,
    tile: usize,
) -> Result<DensityVolume, horizon_core::density::SampleError> {
    let [x, y, z] = volume.minimum();
    let (tx, tz) = ((tile % 4 * TILE) as i32, (tile / 4 * TILE) as i32);
    Ok(DensityVolume::new(
        [TILE as i32, volume.sizes()[1] as i32, TILE as i32],
        [x.wrapping_add(tx), y, z.wrapping_add(tz)],
        [1; 3],
    )?)
}

/// `DensityVolume::index_of_block` without its per-axis divisions for the
/// unit-step volumes the material stage samples (one or two lookups per block).
#[inline]
fn block_index(volume: DensityVolume, position: [i32; 3]) -> Option<usize> {
    if volume.steps() != [1; 3] {
        return volume.index_of_block(position);
    }
    let [mx, my, mz] = volume.minimum();
    let [sx, sy, sz] = volume.sizes();
    let x = position[0].wrapping_sub(mx) as u32 as usize;
    let y = position[1].wrapping_sub(my) as u32 as usize;
    let z = position[2].wrapping_sub(mz) as u32 as usize;
    (x < sx && y < sy && z < sz).then(|| y + (x + z * sx) * sy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use horizon_core::density::SampleError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Surface;
    impl MaterialSurfaceQueries for Surface {
        fn surface_depth(&mut self, _: i32, _: i32) -> i32 {
            0
        }
        fn surface_secondary(&mut self, _: i32, _: i32) -> f64 {
            0.0
        }
    }
    /// Position-dependent values; counts bulk samples.
    #[derive(Debug, Default)]
    struct Counted(AtomicUsize);
    impl DensitySampler for Counted {
        fn sample_value(&self, _: &mut SamplerContext, p: [i32; 3]) -> Result<f32, SampleError> {
            Ok((p[0] * 10_000 + p[1] * 100 + p[2]) as f32)
        }
        fn sample_volume(
            &self,
            context: &mut SamplerContext,
            buffer: &mut [f32],
            volume: DensityVolume,
        ) -> Result<(), SampleError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            for z in 0..volume.sizes()[2] {
                for x in 0..volume.sizes()[0] {
                    for y in 0..volume.sizes()[1] {
                        let [mx, my, mz] = volume.minimum();
                        let p = [mx + x as i32, my + y as i32, mz + z as i32];
                        buffer[volume.index([x, y, z]).unwrap()] = self.sample_value(context, p)?;
                    }
                }
            }
            Ok(())
        }
    }
    fn sources() -> MaterialDensitySources<Surface> {
        let volume = DensityVolume::new([16, 24, 16], [32, -64, -16], [1; 3]).unwrap();
        MaterialDensitySources::new(
            Surface,
            volume,
            Arc::new(Counted::default()),
            SamplerContext::default(),
        )
        .unwrap()
    }

    #[test]
    fn eager_bindings_of_one_root_share_a_single_sample() {
        let mut sources = sources();
        let shared = Arc::new(Counted::default());
        let other = Arc::new(Counted::default());
        let a = sources.bind_density(shared.clone(), true).unwrap();
        let lazy = sources.bind_density(shared.clone(), false).unwrap();
        let b = sources.bind_density(shared.clone(), true).unwrap();
        let c = sources.bind_density(other.clone(), true).unwrap();
        assert_eq!(shared.0.load(Ordering::Relaxed), 1);
        assert_eq!(other.0.load(Ordering::Relaxed), 1);
        assert_eq!([a, lazy, b, c], [0, 1, 2, 3]);
        for p in [[32, -64, -16], [47, -41, -1], [40, -50, -9], [48, 0, 0]] {
            let position = BlockPos::new(p[0], p[1], p[2]);
            let expected = (p[0] * 10_000 + p[1] * 100 + p[2]) as f32;
            for index in [a, lazy, b, c] {
                assert_eq!(sources.density(index, position).unwrap(), expected);
            }
        }
        assert_eq!(shared.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn vein_shortcuts_only_apply_to_fully_covered_inactive_columns() {
        use crate::registry::BlockStateId;
        use crate::worldgen::{
            anchor::WorldGenerationContext,
            material_condition::{MaterialConditions, MaterialRule},
        };
        use horizon_core::{
            density::ConstantSampler,
            random::{RandomSource, XoroshiroRandom},
        };

        // A positive or NaN density must take the full rule, including
        // when the other vein has a negative density everywhere.
        let vein = |density| MaterialRule::OreVein {
            ore: BlockStateId(5),
            raw_ore: BlockStateId(5),
            filler: BlockStateId(5),
            raw_ore_chance: 0.0,
            density: Arc::new(ConstantSampler(density)),
            richness: Arc::new(ConstantSampler(1.0)),
            filler_gap: Arc::new(ConstantSampler(-1.0)),
        };
        for (density, expected) in [(-1.0, 2), (0.0, 2), (1.0, 5), (f32::NAN, 5)] {
            let mut worker = MaterialConditions::<XoroshiroRandom, _>::new(
                WorldGenerationContext::new(-64, 384, 63),
                XoroshiroRandom::new(7).fork_positional(),
                sources(),
            );
            let index = worker
                .add_rule(MaterialRule::Sequence(vec![
                    vein(-1.0),
                    vein(density),
                    MaterialRule::Block(BlockStateId(2)),
                ]))
                .unwrap();
            let variants = worker.surface_variants(index).unwrap();
            for (x, lo, hi) in [(32, -64, -41), (48, -64, -41), (36, -64, 10)] {
                let selected = worker.column_variants(&variants, x, -16, lo, hi);
                worker.update_xz(x, -16, 0, 0);
                worker.update_y(1, 1, i32::MIN, hi);
                let actual = worker
                    .try_apply(selected.rule(hi, false), BlockPos::new(x, hi, -16))
                    .unwrap();
                assert_eq!(actual, Some(BlockStateId(expected)));
            }
        }
    }

    #[test]
    fn block_index_matches_index_of_block() {
        let unit = DensityVolume::new([16, 24, 16], [i32::MAX - 7, -64, -16], [1; 3]).unwrap();
        let strided = DensityVolume::new([5, 3, 5], [-8, -64, 0], [4, 8, 4]).unwrap();
        for volume in [unit, strided] {
            let [mx, my, mz] = volume.minimum();
            for dx in [-1, 0, 1, 4, 7, 8, 15, 16, 17, 20] {
                for dy in [-9, -1, 0, 8, 16, 23, 24] {
                    for dz in [-1, 0, 3, 15, 16, 20] {
                        let p = [
                            mx.wrapping_add(dx),
                            my.wrapping_add(dy),
                            mz.wrapping_add(dz),
                        ];
                        assert_eq!(block_index(volume, p), volume.index_of_block(p), "{p:?}");
                    }
                }
            }
            for p in [
                [i32::MIN, 0, 0],
                [i32::MAX, i32::MAX, i32::MAX],
                [0, i32::MIN, 0],
            ] {
                assert_eq!(block_index(volume, p), volume.index_of_block(p), "{p:?}");
            }
        }
    }
}
