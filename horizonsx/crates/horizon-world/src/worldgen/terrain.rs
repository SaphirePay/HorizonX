//! Noise-stage chunk filling. Material rules, structures and chunk lifecycle are
//! separate stages; this module does not produce a complete generated chunk.
use super::aquifer::{
    AquiferBlockStates, AquiferError, DisabledAquifer, FluidPicker, NoiseBasedAquifer,
};
use crate::{
    worldgen::gen_section::GenSection,
    heightmap::{Heightmap, HeightmapChunk, HeightmapError, HeightmapState, HeightmapType},
    registry::{BlockRegistry, BlockStateId},
};
use horizon_core::{
    density::{DensitySampler, SampleError, SamplerContext},
    noise::DensityVolume,
    position::ChunkPos,
    random::PositionalRandom,
    ticks::ProtoChunkTicks,
};
use std::{cell::RefCell, io};

thread_local! {
    static SCRATCH_DENSITY: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
}

/// Behavior and resolved tags for every state in the chunk's immutable registry.
pub trait TerrainBlockStates {
    type State: HeightmapState;
    fn heightmap_state(&self, id: BlockStateId) -> Self::State;
}

pub trait TerrainAquifer {
    fn compute_substance(
        &mut self,
        context: &mut SamplerContext,
        position: [i32; 3],
        density: f64,
    ) -> Result<Option<BlockStateId>, AquiferError>;
    fn should_schedule_fluid_update(&self) -> bool;
    /// The y above which every non-positive density is the aquifer's air. The
    /// fill skips those blocks without asking the aquifer; `None` keeps the
    /// per-block call for aquifers whose global fluid can vary with x/z.
    fn air_above_y(&self) -> Option<i32> {
        None
    }
    /// The fill decided this block without the aquifer (positive density or air
    /// above its skip height). Both old paths cleared the pending fluid update.
    fn note_skipped(&mut self) {}
    /// The surface levels it found, for the next chunk's aquifer; `None` for one
    /// that keeps none.
    fn take_surface_levels(&mut self) -> Option<std::collections::HashMap<i64, i32>> {
        None
    }
}
impl<P: FluidPicker> TerrainAquifer for DisabledAquifer<P> {
    fn compute_substance(
        &mut self,
        _: &mut SamplerContext,
        position: [i32; 3],
        density: f64,
    ) -> Result<Option<BlockStateId>, AquiferError> {
        Ok(DisabledAquifer::compute_substance(self, position, density))
    }
    fn should_schedule_fluid_update(&self) -> bool {
        false
    }
}
impl<P: FluidPicker, F: PositionalRandom, B: AquiferBlockStates> TerrainAquifer
    for NoiseBasedAquifer<P, F, B>
{
    fn compute_substance(
        &mut self,
        context: &mut SamplerContext,
        position: [i32; 3],
        density: f64,
    ) -> Result<Option<BlockStateId>, AquiferError> {
        NoiseBasedAquifer::compute_substance(self, context, position, density)
    }
    fn should_schedule_fluid_update(&self) -> bool {
        NoiseBasedAquifer::should_schedule_fluid_update(self)
    }
    fn air_above_y(&self) -> Option<i32> {
        NoiseBasedAquifer::air_above_y(self)
    }
    fn note_skipped(&mut self) {
        NoiseBasedAquifer::note_skipped(self);
    }
    fn take_surface_levels(&mut self) -> Option<std::collections::HashMap<i64, i32>> {
        Some(self.take_surfaces())
    }
}

#[derive(Debug)]
pub enum TerrainError {
    Storage(io::Error),
    Heightmap(HeightmapError),
    Sample(SampleError),
    Aquifer(AquiferError),
    MissingAir,
    InvalidState,
    InvalidVolume,
    OutsideBuildHeight,
}
impl std::fmt::Display for TerrainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for TerrainError {}
impl From<io::Error> for TerrainError {
    fn from(value: io::Error) -> Self {
        Self::Storage(value)
    }
}
impl From<HeightmapError> for TerrainError {
    fn from(value: HeightmapError) -> Self {
        Self::Heightmap(value)
    }
}
impl From<SampleError> for TerrainError {
    fn from(value: SampleError) -> Self {
        Self::Sample(value)
    }
}
impl From<AquiferError> for TerrainError {
    fn from(value: AquiferError) -> Self {
        Self::Aquifer(value)
    }
}

/// Resident registry-backed sections, optional heightmaps and ordered per-section
/// fluid postprocessing offsets for the noise and surface generation stages.
pub struct TerrainChunk<'r, B: TerrainBlockStates> {
    stage: PreLightChunkStage,
    below_zero_retrogen: Option<crate::retrogen::BelowZeroRetrogen>,
    position: ChunkPos,
    blocks: TerrainBlocks<'r, B>,
    heightmaps: [Option<Heightmap>; 6],
    postprocessing: Vec<Vec<u16>>,
    block_ticks: ProtoChunkTicks,
    fluid_ticks: ProtoChunkTicks,
}
/// The persisted generation statuses before lighting initialization. This models
/// status-dependent storage and upgrade cleanup, not scheduling, lighting or
/// save-dirty notifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreLightChunkStage {
    #[default]
    Empty,
    StructureStarts,
    StructureReferences,
    Biomes,
    Terrain,
    Features,
}
impl PreLightChunkStage {
    pub const ALL: [Self; 6] = [
        Self::Empty,
        Self::StructureStarts,
        Self::StructureReferences,
        Self::Biomes,
        Self::Terrain,
        Self::Features,
    ];
    pub fn status(self) -> crate::chunk_status::ChunkStatus {
        crate::chunk_status::ChunkStatus::ALL[self as usize]
    }
    pub fn name(self) -> &'static str {
        self.status().name().strip_prefix("minecraft:").unwrap()
    }
    pub fn heightmaps(self) -> &'static [HeightmapType] {
        self.status().heightmaps()
    }
}
struct TerrainBlocks<'r, B: TerrainBlockStates> {
    min_y: i32,
    height: i32,
    sections: Vec<GenSection<'r>>,
    non_air: Vec<u16>,
    registry: &'r BlockRegistry,
    properties: B,
    air: BlockStateId,
    void_air: BlockStateId,
}
impl<B: TerrainBlockStates> HeightmapChunk for TerrainBlocks<'_, B> {
    type State = B::State;
    fn min_y(&self) -> i32 {
        self.min_y
    }
    fn height(&self) -> i32 {
        self.height
    }
    fn highest_section_y(&self) -> i32 {
        self.non_air
            .iter()
            .rposition(|&count| count != 0)
            .map_or(self.min_y, |i| self.min_y + i as i32 * 16)
    }
    fn block_state(&self, x: i32, y: i32, z: i32) -> B::State {
        self.properties.heightmap_state(self.block(x, y, z))
    }
}
impl<B: TerrainBlockStates> TerrainBlocks<'_, B> {
    #[inline]
    fn section_index(&self, y: i32) -> Option<usize> {
        let dy = i64::from(y) - i64::from(self.min_y);
        (dy >= 0 && dy < i64::from(self.height)).then_some((dy >> 4) as usize)
    }
    #[inline]
    fn block(&self, x: i32, y: i32, z: i32) -> BlockStateId {
        let Some(section) = self.section_index(y) else {
            return self.void_air;
        };
        if self.non_air[section] == 0 {
            return self.air;
        }
        self.sections[section].state(local_index(x, y, z))
    }
    /// Every state of section `index` in `local_index` order, as `block`
    /// reads them one by one.
    fn section_states(&self, index: usize, out: &mut [u32; 4096]) {
        if self.non_air[index] == 0 {
            out.fill(self.air.0);
        } else {
            self.sections[index].fill_states(out);
        }
    }
}
#[inline]
fn local_index(x: i32, y: i32, z: i32) -> usize {
    (((y & 15) << 8) | ((z & 15) << 4) | (x & 15)) as usize
}

impl<'r, B: TerrainBlockStates> TerrainChunk<'r, B> {
    /// Shrink the block storage while this proto waits for its neighbours.
    /// Heightmaps, structure data and pending updates remain live.
    pub fn compact_sections(&mut self) {
        for section in &mut self.blocks.sections {
            section.compact();
        }
    }

    /// The heap bytes its sections, heightmaps and postprocessing marks hold (memory reports;
    /// the scheduled ticks are left out).
    pub fn heap_bytes(&self) -> usize {
        self.blocks.sections.iter().map(GenSection::heap_bytes).sum::<usize>()
            + self.blocks.sections.capacity() * std::mem::size_of::<GenSection>()
            + self.blocks.non_air.capacity() * 2
            + self
                .heightmaps
                .iter()
                .flatten()
                .map(Heightmap::heap_bytes)
                .sum::<usize>()
            + self.postprocessing.iter().map(|p| p.capacity() * 2 + 24).sum::<usize>()
    }
    pub fn new(
        position: ChunkPos,
        min_y: i32,
        height: i32,
        registry: &'r BlockRegistry,
        properties: B,
    ) -> Result<Self, TerrainError> {
        // Share the heightmap's supported range and fail before allocating sections.
        Heightmap::new(HeightmapType::WorldSurfaceWg, min_y, height)?;
        let air = registry
            .default_state("minecraft:air")
            .ok_or(TerrainError::MissingAir)?;
        let void_air = registry
            .default_state("minecraft:void_air")
            .ok_or(TerrainError::MissingAir)?;
        let section_count = (height / 16) as usize;
        let sections = (0..section_count)
            .map(|_| GenSection::uniform(air, registry))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            stage: PreLightChunkStage::Empty,
            below_zero_retrogen: None,
            position,
            blocks: TerrainBlocks {
                min_y,
                height,
                sections,
                non_air: vec![0; section_count],
                registry,
                properties,
                air,
                void_air,
            },
            heightmaps: std::array::from_fn(|_| None),
            postprocessing: vec![Vec::new(); section_count],
            block_ticks: ProtoChunkTicks::default(),
            fluid_ticks: ProtoChunkTicks::default(),
        })
    }
    pub(crate) fn registry(&self) -> &BlockRegistry {
        self.blocks.registry
    }
    /// The indexes of the sections holding a block other than air
    /// (`LevelChunkSection.hasOnlyAir`, negated).
    pub fn filled_sections(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.blocks.non_air.len()).filter(|&i| self.blocks.non_air[i] != 0)
    }
    pub fn highest_filled_section_index(&self) -> Option<usize> {
        self.blocks.non_air.iter().rposition(|&count| count != 0)
    }
    pub fn block_properties(&self, state: BlockStateId) -> B::State {
        self.blocks.properties.heightmap_state(state)
    }
    pub fn same_block(&self, left: BlockStateId, right: BlockStateId) -> bool {
        self.blocks
            .registry
            .state(left)
            .zip(self.blocks.registry.state(right))
            .is_some_and(|(left, right)| left.name == right.name)
    }
    pub fn generation_stage(&self) -> PreLightChunkStage {
        self.stage
    }
    /// Retained old terrain may already have completed stages that the new
    /// below-zero generation has not reached. Biome reads use this status.
    pub fn highest_generated_status(&self) -> crate::chunk_status::ChunkStatus {
        self.below_zero_retrogen
            .as_ref()
            .map_or(self.stage.status(), |data| {
                self.stage.status().max(data.target_status())
            })
    }
    /// Changing status alone does not prime or clear any heightmaps. Native
    /// persisted-status assignment also permits earlier statuses. Reaching an
    /// installed upgrade target clears its metadata; save-dirty tracking is separate.
    pub fn set_generation_stage(&mut self, stage: PreLightChunkStage) {
        self.stage = stage;
        if self
            .below_zero_retrogen
            .as_ref()
            .is_some_and(|data| stage.status() >= data.target_status())
        {
            self.below_zero_retrogen = None;
        }
    }
    pub fn below_zero_retrogen(&self) -> Option<&crate::retrogen::BelowZeroRetrogen> {
        self.below_zero_retrogen.as_ref()
    }
    /// Installation alone does not compare the target with the current status.
    /// A subsequent persisted-stage assignment performs completion cleanup.
    pub fn set_below_zero_retrogen(&mut self, data: Option<crate::retrogen::BelowZeroRetrogen>) {
        self.below_zero_retrogen = data;
    }
    pub fn is_upgrading(&self) -> bool {
        self.below_zero_retrogen.is_some()
    }
    /// Generation minimum Y and height. Storage bounds remain unchanged.
    pub fn height_for_generation(&self) -> (i32, i32) {
        if self.is_upgrading() {
            (-64, 64)
        } else {
            (self.min_y(), self.height())
        }
    }
    /// ProtoChunk writes before lighting. The current stage selects heightmaps;
    /// missing maps are primed after existing maps are updated.
    pub fn set_block_worldgen(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        state: BlockStateId,
    ) -> Result<BlockStateId, TerrainError> {
        let Some(section) = self.blocks.section_index(y) else {
            return Ok(self.blocks.void_air);
        };
        if self.blocks.non_air[section] == 0 && state == self.blocks.air {
            return Ok(state);
        }
        let previous = self.set_block_raw(x, y, z, state)?;
        let mut missing = Vec::new();
        for &kind in self.stage.heightmaps() {
            if self.heightmap(kind).is_some() {
                self.update_heightmap(kind, x & 15, y, z & 15, state)?;
            } else {
                missing.push(kind);
            }
        }
        if !missing.is_empty() {
            self.prime_heightmaps(&missing)?;
        }
        Ok(previous)
    }
    pub fn position(&self) -> ChunkPos {
        self.position
    }
    pub fn min_y(&self) -> i32 {
        self.blocks.min_y
    }
    pub fn height(&self) -> i32 {
        self.blocks.height
    }
    pub fn highest_section_y(&self) -> i32 {
        self.blocks.highest_section_y()
    }
    /// ProtoChunk reads collapse an all-air section to its default AIR state.
    #[inline]
    pub fn block(&self, x: i32, y: i32, z: i32) -> BlockStateId {
        self.blocks.block(x, y, z)
    }
    /// `block` of each block from (`x`, `y`, `z`) on along z, inside this chunk.
    pub fn row_states(&self, x: i32, y: i32, z: i32, out: &mut [Option<BlockStateId>]) {
        let blocks = &self.blocks;
        match blocks.section_index(y) {
            None => out.fill(Some(blocks.void_air)),
            Some(section) if blocks.non_air[section] == 0 => out.fill(Some(blocks.air)),
            Some(section) => {
                let storage = &blocks.sections[section];
                for (z, state) in (z..).zip(out) {
                    *state = Some(storage.state(local_index(x, y, z)));
                }
            }
        }
    }
    /// `block` of each block of the column at `x`, `z` from `low` up to `high`,
    /// both inside the chunk, added to `out` a section at a time.
    pub fn column_states(&self, x: i32, z: i32, low: i32, high: i32, out: &mut Vec<BlockStateId>) {
        let blocks = &self.blocks;
        let mut y = low;
        while y <= high {
            let Some(section) = blocks.section_index(y) else {
                out.push(blocks.void_air);
                y += 1;
                continue;
            };
            let stop = high.min(y + 15 - ((y - blocks.min_y) & 15));
            if blocks.non_air[section] == 0 {
                out.resize(out.len() + (stop - y + 1) as usize, blocks.air);
            } else {
                blocks.sections[section].column(local_index(x, y, z), (stop - y + 1) as usize, out);
            }
            y = stop + 1;
        }
    }
    /// The states of the 16-block section starting at block `y` (a multiple
    /// of 16 inside this chunk), in `(y << 8) | (z << 4) | x` order, read in
    /// one pass; false (and `out` untouched) when `y` is not such a start.
    pub fn section_states(&self, y: i32, out: &mut [u32; 4096]) -> bool {
        match self.blocks.section_index(y) {
            Some(index) if y & 15 == 0 => {
                self.blocks.section_states(index, out);
                true
            }
            _ => false,
        }
    }
    /// `FeatureWorld::scan_column` in this chunk: an all-air section is
    /// tested once, a mixed one read without looking the section up per block.
    pub fn scan_column(
        &self,
        [x, mut y, z]: [i32; 3],
        step: i32,
        mut limit: i32,
        mut keep: impl FnMut(BlockStateId) -> bool,
    ) -> i32 {
        debug_assert!(step == 1 || step == -1);
        let blocks = &self.blocks;
        while limit > 0 {
            let Some(section) = blocks.section_index(y) else {
                if !keep(blocks.void_air) {
                    return y;
                }
                y = y.wrapping_add(step);
                limit -= 1;
                continue;
            };
            // Blocks from y to this section's end in the walk's direction.
            let within = (y - blocks.min_y) & 15;
            let run = if step > 0 { 16 - within } else { within + 1 }.min(limit);
            limit -= run;
            if blocks.non_air[section] == 0 {
                if !keep(blocks.air) {
                    return y;
                }
                y = y.wrapping_add(step * run);
                continue;
            }
            let storage = &blocks.sections[section];
            for _ in 0..run {
                if !keep(storage.state(local_index(x, y, z))) {
                    return y;
                }
                y = y.wrapping_add(step);
            }
        }
        y
    }
    pub fn section(&self, index: usize) -> Option<&GenSection<'r>> {
        self.blocks.sections.get(index)
    }
    pub fn heightmap(&self, kind: HeightmapType) -> Option<&Heightmap> {
        self.heightmaps[kind as usize].as_ref()
    }
    pub fn block_ticks(&self) -> &ProtoChunkTicks {
        &self.block_ticks
    }
    pub fn block_ticks_mut(&mut self) -> &mut ProtoChunkTicks {
        &mut self.block_ticks
    }
    pub fn fluid_ticks(&self) -> &ProtoChunkTicks {
        &self.fluid_ticks
    }
    pub fn fluid_ticks_mut(&mut self) -> &mut ProtoChunkTicks {
        &mut self.fluid_ticks
    }
    pub fn postprocessing(&self) -> &[Vec<u16>] {
        &self.postprocessing
    }

    pub fn ensure_heightmap(&mut self, kind: HeightmapType) -> &mut Heightmap {
        self.heightmaps[kind as usize].get_or_insert_with(|| {
            Heightmap::new(kind, self.blocks.min_y, self.blocks.height)
                .expect("validated chunk range")
        })
    }
    /// Section write only. The caller chooses which generation-stage maps to update.
    pub fn set_block_raw(
        &mut self,
        x: i32,
        y: i32,
        z: i32,
        state: BlockStateId,
    ) -> Result<BlockStateId, TerrainError> {
        let section = self
            .blocks
            .section_index(y)
            .ok_or(TerrainError::OutsideBuildHeight)?;
        let old = self.blocks.sections[section].set(local_index(x, y, z), state)?;
        let old_air = self.blocks.properties.heightmap_state(old).is_air();
        let new_air = self.blocks.properties.heightmap_state(state).is_air();
        if old_air && !new_air {
            self.blocks.non_air[section] += 1;
        } else if !old_air && new_air {
            self.blocks.non_air[section] -= 1;
        }
        Ok(old)
    }
    /// Write a vertical run of one non-air state from `y_top` downward, all
    /// inside the chunk. Returns how many blocks changed from air; section
    /// non-air counts are updated here and the caller owns the heightmaps.
    pub fn fill_solid_run(
        &mut self,
        x: i32,
        y_top: i32,
        z: i32,
        len: i32,
        state: BlockStateId,
    ) -> Result<u16, TerrainError> {
        let air = self.blocks.air;
        let mut added = 0u16;
        let mut top = y_top;
        let mut left = len;
        while left > 0 {
            let section = self
                .blocks
                .section_index(top)
                .ok_or(TerrainError::OutsideBuildHeight)?;
            let local_top = top & 15;
            let take = (local_top + 1).min(left);
            let local_start = local_top - take + 1;
            let now = self.blocks.sections[section].fill_run(
                x & 15,
                local_start,
                z & 15,
                take,
                state,
                air,
            )?;
            self.blocks.non_air[section] = self.blocks.non_air[section].saturating_add(now);
            added = added.saturating_add(now);
            top -= take;
            left -= take;
        }
        Ok(added)
    }
    /// `set_block_worldgen` of one state at each block of the column at `x`, `z` from `y_top`
    /// down to `y_low`, in that order, over blocks that are none of them air. Where the stage's
    /// heightmaps are primed and a block lies at least 2 below each one's first available
    /// height, its update changes nothing (`Heightmap::update`), so from the first such block
    /// down the run is written in one pass; the blocks above it, if any, one at a time. The
    /// state must not be air (a run of air would change the section's counts).
    pub fn replace_solid_run_worldgen(
        &mut self,
        x: i32,
        y_low: i32,
        y_top: i32,
        z: i32,
        state: BlockStateId,
    ) -> Result<(), TerrainError> {
        if self.blocks.registry.state(state).is_none() {
            return Err(TerrainError::InvalidState);
        }
        let bulk = !self.blocks.properties.heightmap_state(state).is_air();
        let mut top = y_top;
        while top >= y_low {
            if !bulk {
                self.set_block_worldgen(x, top, z, state)?;
                top -= 1;
                continue;
            }
            // The highest y every stage heightmap's update leaves alone.
            let mut floor = Some(i32::MAX);
            for &kind in self.stage.heightmaps() {
                floor = match (floor, self.heightmap(kind)) {
                    (Some(floor), Some(map)) => map
                        .first_available(x & 15, z & 15)
                        .ok()
                        .map(|first| floor.min(first.wrapping_sub(2))),
                    _ => None,
                };
            }
            if floor.is_some_and(|floor| top <= floor) {
                self.fill_solid_run(x, top, z, top - y_low + 1, state)?;
                return Ok(());
            }
            self.set_block_worldgen(x, top, z, state)?;
            top -= 1;
        }
        Ok(())
    }
    pub fn update_heightmap(
        &mut self,
        kind: HeightmapType,
        x: i32,
        y: i32,
        z: i32,
        state: BlockStateId,
    ) -> Result<bool, TerrainError> {
        if self.blocks.registry.state(state).is_none() {
            return Err(TerrainError::InvalidState);
        }
        self.ensure_heightmap(kind);
        let state = self.blocks.properties.heightmap_state(state);
        Ok(self.heightmaps[kind as usize]
            .as_mut()
            .unwrap()
            .update(&self.blocks, x, y, z, state)?)
    }
    pub fn prime_heightmaps(&mut self, kinds: &[HeightmapType]) -> Result<(), TerrainError> {
        let mut order = Vec::new();
        for &kind in kinds {
            self.ensure_heightmap(kind);
            if !order.contains(&(kind as usize)) {
                order.push(kind as usize);
            }
        }
        // Split references preserve the supplied set's iteration order.
        let mut maps: Vec<_> = self
            .heightmaps
            .iter_mut()
            .enumerate()
            .filter_map(|(i, map)| {
                order
                    .iter()
                    .position(|&key| key == i)
                    .map(|position| (position, map.as_mut().unwrap()))
            })
            .collect();
        maps.sort_by_key(|(position, _)| *position);
        Heightmap::prime(
            &self.blocks,
            &mut maps.into_iter().map(|(_, map)| map).collect::<Vec<_>>(),
        )?;
        Ok(())
    }
    /// Before replaying a saved chunk's `PostProcessing` lists.
    pub fn clear_postprocessing(&mut self) {
        self.postprocessing.iter_mut().for_each(Vec::clear);
    }
    /// Preserves duplicates and insertion order, as ProtoChunk does.
    pub fn mark_postprocessing(&mut self, x: i32, y: i32, z: i32) {
        if let Some(section) = self.blocks.section_index(y) {
            self.postprocessing[section]
                .push(((x & 15) | ((y & 15) << 4) | ((z & 15) << 8)) as u16);
        }
    }
}

/// Evaluate final density in bulk before writes, then visit Z/X/descending Y.
/// The aquifer and final density must share this already prepared sampler context.
/// Failures retain earlier writes and aquifer/cache state; there is no rollback.
/// Regular gameplay only: developer preliminary-surface markers are not applied.
pub fn fill_noise<B: TerrainBlockStates>(
    chunk: &mut TerrainChunk<'_, B>,
    volume: DensityVolume,
    final_density: &dyn DensitySampler,
    context: &mut SamplerContext,
    aquifer: &mut (impl TerrainAquifer + ?Sized),
    default_block: BlockStateId,
) -> Result<(), TerrainError> {
    fill_noise_proven(chunk, volume, final_density, context, aquifer, default_block, false)
}
/// How far above 0 a layer's bound must stay below for it to be proven air.
const PROOF_MARGIN: f64 = 1.0e-3;
/// `fill_noise`, first proving air where it can (Calcite's `pre_sky_top`): every
/// interpolated sampler's corners over the chunk are worked out and kept
/// (`DensitySampler::prepare`), and from the top down each 8 blocks the final
/// density's bound over every block above (`layer_bounds`) is checked. Blocks
/// above the aquifer's `air_above_y` whose density is proven below 0 are air
/// whatever it is, so the density is sampled only below the lowest such height,
/// from the volume's bottom (every value the whole volume's, the corners read
/// from those kept).
pub fn fill_noise_proven<B: TerrainBlockStates>(
    chunk: &mut TerrainChunk<'_, B>,
    volume: DensityVolume,
    final_density: &dyn DensitySampler,
    context: &mut SamplerContext,
    aquifer: &mut (impl TerrainAquifer + ?Sized),
    default_block: BlockStateId,
    prove: bool,
) -> Result<(), TerrainError> {
    let mut solid = None;
    let proven = match aquifer.air_above_y() {
        Some(limit) if prove && volume.steps() == [1; 3] => {
            context.keep_corners(true);
            match prove_air_from(final_density, context, volume, limit) {
                Ok(proven) => {
                    solid = prove_solid_tiles(final_density, context, volume, proven);
                    proven
                }
                Err(error) => {
                    context.keep_corners(false);
                    return Err(error.into());
                }
            }
        }
        _ => None,
    };
    let result = fill_noise_from(
        chunk,
        volume,
        final_density,
        context,
        aquifer,
        default_block,
        proven,
        solid.as_ref(),
    );
    context.keep_corners(false);
    result
}
fn prove_air_from(
    final_density: &dyn DensitySampler,
    context: &mut SamplerContext,
    volume: DensityVolume,
    limit: i32,
) -> Result<Option<i32>, SampleError> {
    final_density.prepare(context, volume)?;
    let bottom = volume.minimum()[1];
    let top = bottom + volume.sizes()[1] as i32 - 1;
    let mut from = None;
    let mut y = bottom + (top - bottom) / 8 * 8;
    while y > limit && y > bottom {
        match final_density.layer_bounds(context, volume, [y, top]) {
            Some((_, high)) if high < -PROOF_MARGIN => {
                from = Some(y);
                y -= 8;
            }
            _ => break,
        }
    }
    Ok(from)
}
/// Columns a side of a tile whose layers `prove_solid_tiles` proves, and blocks a layer.
const TILE: i32 = 4;
const TILE_LAYER: i32 = 8;
/// For each 4x4-column tile of a 16x16 chunk (x, then z), the 8-block layers below
/// the proven air (from the volume's bottom) whose density is proven above 0: the
/// final density's least value over the layer's cells, from the interpolated
/// samplers' kept corners, is past the margin. Such a block is the default block
/// whatever its density, so the fill doesn't sample it. None where the corners'
/// cells don't tile the layers (a partial fill would start inside a cell) or
/// nothing is proven.
/// Let go of this thread's density scratch (a worker idle for a while).
pub(super) fn release_scratch() {
    SCRATCH_DENSITY.with_borrow_mut(|scratch| *scratch = Vec::new());
}
fn prove_solid_tiles(
    final_density: &dyn DensitySampler,
    context: &SamplerContext,
    volume: DensityVolume,
    air_from: Option<i32>,
) -> Option<[u64; 16]> {
    let [sx, sy, sz] = volume.sizes();
    let [bx, by, bz] = volume.minimum();
    if sx != 16 || sz != 16 || volume.steps() != [1; 3] {
        return None;
    }
    if !context.corner_grids_tile([bx, by, bz], [TILE, TILE_LAYER, TILE]) {
        return None;
    }
    let top = air_from.unwrap_or(by.wrapping_add(sy as i32));
    let layers = (i64::from(top) - i64::from(by)) / i64::from(TILE_LAYER);
    if !(1..=64).contains(&layers) {
        return None;
    }
    let mut masks = [0u64; 16];
    for (tile, mask) in masks.iter_mut().enumerate() {
        let (tx, tz) = ((tile % 4) as i32, (tile / 4) as i32);
        let part = DensityVolume::new(
            [TILE, sy as i32, TILE],
            [bx + tx * TILE, by, bz + tz * TILE],
            [1; 3],
        )
        .ok()?;
        for layer in 0..layers as i32 {
            let y = by + layer * TILE_LAYER;
            if let Some((low, _)) = final_density.layer_bounds(context, part, [y, y + TILE_LAYER - 1])
                && low > PROOF_MARGIN
            {
                *mask |= 1 << layer;
            }
        }
    }
    masks.iter().any(|&mask| mask != 0).then_some(masks)
}
#[allow(clippy::too_many_arguments)]
fn fill_noise_from<B: TerrainBlockStates>(
    chunk: &mut TerrainChunk<'_, B>,
    volume: DensityVolume,
    final_density: &dyn DensitySampler,
    context: &mut SamplerContext,
    aquifer: &mut (impl TerrainAquifer + ?Sized),
    default_block: BlockStateId,
    proven_air_from: Option<i32>,
    solid: Option<&[u64; 16]>,
) -> Result<(), TerrainError> {
    let size = volume.size();
    SCRATCH_DENSITY.with_borrow_mut(|scratch| {
        if scratch.len() < size {
            scratch.resize(size, 0.0);
        }
        fill_noise_inner(
            chunk,
            volume,
            final_density,
            context,
            aquifer,
            default_block,
            &mut scratch[..size],
            proven_air_from,
            solid,
        )
    })
}

fn fill_noise_inner<B: TerrainBlockStates>(
    chunk: &mut TerrainChunk<'_, B>,
    volume: DensityVolume,
    final_density: &dyn DensitySampler,
    context: &mut SamplerContext,
    aquifer: &mut (impl TerrainAquifer + ?Sized),
    default_block: BlockStateId,
    density: &mut [f32],
    proven_air_from: Option<i32>,
    solid: Option<&[u64; 16]>,
) -> Result<(), TerrainError> {
    let [sx, sy, sz] = volume.sizes();
    let [bx, by, bz] = volume.minimum();
    if sx != 16
        || sz != 16
        || volume.steps() != [1; 3]
        || bx != chunk.position.x.wrapping_shl(4)
        || bz != chunk.position.z.wrapping_shl(4)
        || by < chunk.min_y()
        || i64::from(by) + sy as i64 > i64::from(chunk.min_y()) + i64::from(chunk.height())
        || chunk.blocks.registry.state(default_block).is_none()
    {
        return Err(TerrainError::InvalidVolume);
    }
    chunk.ensure_heightmap(HeightmapType::OceanFloorWg);
    chunk.ensure_heightmap(HeightmapType::WorldSurfaceWg);
    let below_air = match proven_air_from {
        Some(from) if from > by && from < by + sy as i32 => (from - by) as usize,
        _ => sy,
    };
    if let Some(masks) = solid {
        // Tile by tile: proven layers are 1 (above 0: the default block), the
        // runs of layers between them sampled each on its own from a layer's
        // first block (a cell's first corner). Omit the proven air above.
        let proven = (below_air / TILE_LAYER as usize).min(64);
        let is_proven = |mask: u64, y: usize| {
            let layer = y / TILE_LAYER as usize;
            layer < proven && mask >> layer & 1 == 1
        };
        let tile = TILE as usize;
        let mut part_values = Vec::new();
        for (index, &mask) in masks.iter().enumerate() {
            let (tx, tz) = (index % 4 * tile, index / 4 * tile);
            let mut y0 = 0;
            while y0 < below_air {
                let step = TILE_LAYER as usize;
                if is_proven(mask, y0) {
                    for z in tz..tz + tile {
                        for x in tx..tx + tile {
                            let base = (x + z * sx) * below_air;
                            density[base + y0..base + (y0 + step).min(below_air)].fill(1.0);
                        }
                    }
                    y0 += step;
                    continue;
                }
                let mut y1 = y0 + step;
                while y1 < below_air && !is_proven(mask, y1) {
                    y1 += step;
                }
                let y1 = y1.min(below_air);
                let height = y1 - y0;
                let part = DensityVolume::new(
                    [TILE, height as i32, TILE],
                    [bx + tx as i32, by + y0 as i32, bz + tz as i32],
                    [1; 3],
                )
                .map_err(SampleError::from)?;
                part_values.resize(part.size(), 0.0);
                final_density.sample_volume(context, &mut part_values, part)?;
                for z in 0..tile {
                    for x in 0..tile {
                        let from = (x + z * tile) * height;
                        let base = (tx + x + (tz + z) * sx) * below_air;
                        density[base + y0..base + y1]
                            .copy_from_slice(&part_values[from..from + height]);
                    }
                }
                y0 = y1;
            }
        }
    } else {
        // A general sampler may accumulate into its output. Tile mode
        // above overwrites every cell itself, including proven solid runs.
        let sampled = if below_air == sy {
            volume
        } else {
            volume.y_layers(0, below_air).map_err(SampleError::from)?
        };
        let out = &mut density[..sampled.size()];
        out.fill(0.0);
        final_density.sample_volume(context, out, sampled)?;
    }
    let air_above = aquifer.air_above_y();
    // A non-air, non-fluid default block may be written as a run without asking
    // the aquifer or touching the heightmap below the run's top.
    let solid_runs = default_block != chunk.blocks.air
        && !chunk
            .blocks
            .properties
            .heightmap_state(default_block)
            .has_fluid();
    const MAPS: [HeightmapType; 2] = [HeightmapType::OceanFloorWg, HeightmapType::WorldSurfaceWg];
    for z in 0..sz {
        let world_z = bz.wrapping_add(z as i32);
        for x in 0..sx {
            let world_x = bx.wrapping_add(x as i32);
            // No block above the proven air line can change this column.
            // Clear the aquifer's pending update once for the whole run.
            if below_air < sy {
                aquifer.note_skipped();
            }
            let col_base = (x + z * sx) * below_air;
            let col_density = &density[col_base..col_base + below_air];
            // Heightmap updates at or below first-available - 2 are no-ops. In a
            // top-down vertical sweep, once an opaque block updates first-available
            // to world_y + 1, all lower blocks have world_y <= bound and can be
            // skipped entirely.
            let mut bounds = MAPS.map(|kind| {
                chunk.heightmaps[kind as usize]
                    .as_ref()
                    .expect("ensured heightmap")
                    .first_available(x as i32, z as i32)
                    .map(|first| first.wrapping_sub(2))
            });
            let mut y = below_air;
            while y > 0 {
                y -= 1;
                let world_y = by.wrapping_add(y as i32);
                let value = col_density[y];
                // A positive-density run is entirely the default block. Write it
                // through the section once instead of per block; the heightmap
                // only changes at the run's top.
                if solid_runs && value > 0.0 {
                    let mut run = 1usize;
                    while run <= y && col_density[y - run] > 0.0 {
                        run += 1;
                    }
                    aquifer.note_skipped();
                    chunk.fill_solid_run(x as i32, world_y, z as i32, run as i32, default_block)?;
                    for (kind, bound) in MAPS.into_iter().zip(&mut bounds) {
                        if matches!(bound, Ok(current) if world_y <= *current) {
                            continue;
                        }
                        chunk.update_heightmap(kind, x as i32, world_y, z as i32, default_block)?;
                        *bound = chunk.heightmaps[kind as usize]
                            .as_ref()
                            .expect("ensured heightmap")
                            .first_available(x as i32, z as i32)
                            .map(|first| first.wrapping_sub(2));
                    }
                    y -= run - 1;
                    continue;
                }
                // The aquifer answers `None` for positive density, which the fill
                // writes as the default block, and air above its skip/fluid level.
                // Both are decided here so the per-block call is not made at all,
                // with the same pending-update side effect the call had.
                let solid = value > 0.0;
                if solid {
                    aquifer.note_skipped();
                }
                let state = if solid {
                    default_block
                } else if air_above.is_some_and(|limit| world_y > limit) {
                    aquifer.note_skipped();
                    continue;
                } else {
                    aquifer
                        .compute_substance(context, [world_x, world_y, world_z], f64::from(value))?
                        .unwrap_or(default_block)
                };
                if state == chunk.blocks.air {
                    continue;
                }
                chunk.set_block_raw(x as i32, world_y, z as i32, state)?;
                for (kind, bound) in MAPS.into_iter().zip(&mut bounds) {
                    if matches!(bound, Ok(current) if world_y <= *current) {
                        continue;
                    }
                    chunk.update_heightmap(kind, x as i32, world_y, z as i32, state)?;
                    *bound = chunk.heightmaps[kind as usize]
                        .as_ref()
                        .expect("ensured heightmap")
                        .first_available(x as i32, z as i32)
                        .map(|first| first.wrapping_sub(2));
                }
                if aquifer.should_schedule_fluid_update()
                    && chunk.blocks.properties.heightmap_state(state).has_fluid()
                {
                    chunk.mark_postprocessing(world_x, world_y, world_z);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nbt::Tag;
    use crate::worldgen::aquifer::FluidPicker;
    use horizon_core::density::ConstantSampler;

    #[derive(Clone, Copy)]
    struct State(u32);
    impl HeightmapState for State {
        fn is_air(self) -> bool {
            self.0 < 2
        }
        fn is_air_block(self) -> bool {
            self.0 == 0
        }
        fn has_fluid(self) -> bool {
            self.0 == 3
        }
        fn blocks_motion_in_heightmap(self) -> bool {
            self.0 == 2
        }
        fn blocks_motion_in_heightmap_no_leaves(self) -> bool {
            self.0 == 2
        }
    }
    struct Properties;
    impl TerrainBlockStates for Properties {
        type State = State;
        fn heightmap_state(&self, id: BlockStateId) -> Self::State {
            State(id.0)
        }
    }
    #[derive(Debug)]
    struct TestPicker;
    impl FluidPicker for TestPicker {
        fn compute(&self, _: [i32; 3]) -> crate::worldgen::aquifer::FluidStatus {
            crate::worldgen::aquifer::FluidStatus {
                level: -64,
                state: BlockStateId(3),
            }
        }
    }

    fn test_registry() -> BlockRegistry {
        BlockRegistry::from_nbt(&Tag::compound([
            ("DataVersion", Tag::Int(crate::DATA_VERSION)),
            (
                "states",
                Tag::List(vec![
                    Tag::compound([("id", Tag::String("minecraft:air".into()))]),
                    Tag::compound([("id", Tag::String("minecraft:void_air".into()))]),
                    Tag::compound([("id", Tag::String("minecraft:stone".into()))]),
                    Tag::compound([("id", Tag::String("minecraft:water".into()))]),
                ]),
            ),
            (
                "defaults",
                Tag::compound([
                    ("minecraft:air", Tag::Int(0)),
                    ("minecraft:void_air", Tag::Int(1)),
                    ("minecraft:stone", Tag::Int(2)),
                    ("minecraft:water", Tag::Int(3)),
                ]),
            ),
        ]))
        .unwrap()
    }

    #[test]
    fn parked_section_preserves_reads_writes_and_vertical_runs() {
        let registry = test_registry();
        let air = BlockStateId(0);
        let mut section = GenSection::uniform(air, &registry).unwrap();
        let mut reference = [0u32; 4096];
        for (i, cell) in reference.iter_mut().enumerate() {
            *cell = if (i / 256) % 2 == 0 { 2 } else { 0 };
            section.set(i, BlockStateId(*cell)).unwrap();
        }
        let before = section.heap_bytes();
        let nbt = section.to_nbt().unwrap();
        section.compact();
        assert!(section.heap_bytes() < before / 2);
        assert_eq!(section.to_nbt().unwrap(), nbt);
        for (i, &v) in reference.iter().enumerate() {
            assert_eq!(section.state(i).0, v);
        }
        assert_eq!(section.set(21, BlockStateId(3)).unwrap(), BlockStateId(2));
        reference[21] = 3;
        section.compact();
        assert_eq!(section.fill_run(2, 1, 4, 11, BlockStateId(2), air).unwrap(), 6);
        for y in 1..12 {
            reference[local_index(2, y, 4)] = 2;
        }
        section.compact();
        let mut actual = [0; 4096];
        section.fill_states(&mut actual);
        assert_eq!(actual, reference);
    }

    #[test]
    fn fill_noise_poisoned_scratch_does_not_leak() {
        let registry = test_registry();
        let volume = DensityVolume::new([16, 384, 16], [0, -64, 0], [1, 1, 1]).unwrap();
        let sampler = ConstantSampler(1.0);
        let mut context = SamplerContext::sparse();

        let mut chunk_clean =
            TerrainChunk::new(ChunkPos::new(0, 0), -64, 384, &registry, Properties).unwrap();
        let mut aquifer_clean = DisabledAquifer::new(TestPicker, BlockStateId(0));
        fill_noise(
            &mut chunk_clean,
            volume,
            &sampler,
            &mut context,
            &mut aquifer_clean,
            BlockStateId(2),
        )
        .unwrap();

        // Deliberately poison the thread-local scratch buffer with NaN
        SCRATCH_DENSITY.with_borrow_mut(|scratch| {
            scratch.fill(f32::NAN);
        });

        let mut chunk_poisoned =
            TerrainChunk::new(ChunkPos::new(0, 0), -64, 384, &registry, Properties).unwrap();
        let mut aquifer_poisoned = DisabledAquifer::new(TestPicker, BlockStateId(0));
        fill_noise(
            &mut chunk_poisoned,
            volume,
            &sampler,
            &mut context,
            &mut aquifer_poisoned,
            BlockStateId(2),
        )
        .unwrap();

        for (sec1, sec2) in chunk_clean
            .blocks
            .sections
            .iter()
            .zip(&chunk_poisoned.blocks.sections)
        {
            for idx in 0..4096 {
                assert_eq!(sec1.get(idx).unwrap(), sec2.get(idx).unwrap());
            }
        }
        for (h1, h2) in chunk_clean
            .heightmaps
            .iter()
            .zip(&chunk_poisoned.heightmaps)
        {
            assert_eq!(
                h1.as_ref().map(|m| m.raw_data()),
                h2.as_ref().map(|m| m.raw_data())
            );
        }
    }

    #[test]
    fn clipped_noise_preserves_column_stride_above_and_below_the_skyline() {
        // An uneven ceiling catches stale values from the next column, and
        // both types of tile share a scratch buffer previously filled with NaN.
        #[derive(Debug)]
        struct Hills;
        impl DensitySampler for Hills {
            fn sample_value(
                &self,
                _: &mut SamplerContext,
                [x, y, z]: [i32; 3],
            ) -> Result<f32, SampleError> {
                Ok(if y < (x + z * 3) % 23 { 1.0 } else { -1.0 })
            }
        }
        let registry = test_registry();
        let volume = DensityVolume::new([16, 64, 16], [0, -16, 0], [1; 3]).unwrap();
        let solid = [0b11u64; 16];
        for masks in [None, Some(&solid)] {
            SCRATCH_DENSITY.with_borrow_mut(|buf| *buf = vec![f32::NAN; volume.size()]);
            let mut chunk =
                TerrainChunk::new(ChunkPos::new(0, 0), -16, 64, &registry, Properties).unwrap();
            let mut aquifer = DisabledAquifer::new(TestPicker, BlockStateId(0));
            fill_noise_from(
                &mut chunk,
                volume,
                &Hills,
                &mut SamplerContext::default(),
                &mut aquifer,
                BlockStateId(2),
                Some(24),
                masks,
            )
            .unwrap();
            for z in 0..16 {
                for x in 0..16 {
                    let top = (x + z * 3) % 23;
                    for y in -16..48 {
                        assert_eq!(chunk.block(x, y, z).0, if y < top { 2 } else { 0 });
                    }
                    let map = chunk.heightmap(HeightmapType::WorldSurfaceWg).unwrap();
                    assert_eq!(map.first_available(x, z).unwrap(), top);
                }
            }
        }
    }

    #[test]
    fn fill_noise_heightmap_matches_top_down_surface() {
        let registry = test_registry();
        let volume = DensityVolume::new([16, 384, 16], [0, -64, 0], [1, 1, 1]).unwrap();
        let sampler = ConstantSampler(1.0);
        let mut context = SamplerContext::sparse();

        let mut chunk =
            TerrainChunk::new(ChunkPos::new(0, 0), -64, 384, &registry, Properties).unwrap();
        let mut aquifer = DisabledAquifer::new(TestPicker, BlockStateId(0));
        fill_noise(
            &mut chunk,
            volume,
            &sampler,
            &mut context,
            &mut aquifer,
            BlockStateId(2),
        )
        .unwrap();

        let ocean_floor = chunk.heightmaps[HeightmapType::OceanFloorWg as usize]
            .as_ref()
            .unwrap();
        let world_surface = chunk.heightmaps[HeightmapType::WorldSurfaceWg as usize]
            .as_ref()
            .unwrap();
        for z in 0..16 {
            for x in 0..16 {
                assert_eq!(ocean_floor.first_available(x, z).unwrap(), 320);
                assert_eq!(world_surface.first_available(x, z).unwrap(), 320);
            }
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn benchmark_fill_noise() {
        use std::time::Instant;
        let registry = test_registry();

        let volume = DensityVolume::new([16, 384, 16], [0, -64, 0], [1, 1, 1]).unwrap();
        let sampler = ConstantSampler(1.0);
        let mut context = SamplerContext::sparse();

        let iters = 50;
        let start = Instant::now();
        for _ in 0..iters {
            let mut chunk =
                TerrainChunk::new(ChunkPos::new(0, 0), -64, 384, &registry, Properties).unwrap();
            let mut aquifer = DisabledAquifer::new(TestPicker, BlockStateId(0));
            fill_noise(
                &mut chunk,
                volume,
                &sampler,
                &mut context,
                &mut aquifer,
                BlockStateId(2),
            )
            .unwrap();
        }
        let elapsed = start.elapsed();
        println!(
            "benchmark_fill_noise ({} chunks, 384 height): {:?} total, {:.2} ms/chunk",
            iters,
            elapsed,
            elapsed.as_secs_f64() * 1000.0 / iters as f64
        );
    }
}
