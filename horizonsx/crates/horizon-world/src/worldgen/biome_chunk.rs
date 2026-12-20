//! Quart-resolution biome storage and section-atomic noise-biome filling.
use crate::heightmap::{Heightmap, HeightmapError, HeightmapType};
use horizon_core::{
    biome::BiomeZoom,
    position::{BlockPos, ChunkPos},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Clone, Debug)]
pub struct BiomeChunk<T> {
    position: ChunkPos,
    min_y: i32,
    height: i32,
    // Adjacent generators borrow the same nine columns. A later biome
    // fill must not mutate any of those snapshots.
    storage: Arc<Sections<T>>,
}

#[derive(Clone, Debug)]
struct Sections<T> {
    values: Vec<[T; 64]>,
    // Empty while filling. Repeated rows are folded after generation.
    slots: Box<[u16]>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum BiomeFillError<E> {
    InvalidBounds,
    Resolve(E),
}
impl<E: std::fmt::Display> std::fmt::Display for BiomeFillError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBounds => f.write_str("biome generation bounds are outside the chunk"),
            Self::Resolve(error) => error.fmt(f),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for BiomeFillError<E> {}
impl<T> BiomeChunk<T> {
    /// The heap bytes its quart cells hold (memory reports).
    pub fn heap_bytes(&self) -> usize {
        self.storage.values.capacity() * std::mem::size_of::<[T; 64]>()
            + std::mem::size_of_val(&*self.storage.slots)
    }
}
impl<T: Clone> BiomeChunk<T> {
    /// A chunk's biome values use the same supported vertical bounds as terrain.
    /// Each section stores a dense 4×4×4 array; palette/network codecs are separate.
    pub fn new(
        position: ChunkPos,
        min_y: i32,
        height: i32,
        default: T,
    ) -> Result<Self, HeightmapError> {
        Heightmap::new(HeightmapType::WorldSurfaceWg, min_y, height)?;
        Ok(Self {
            position,
            min_y,
            height,
            storage: Arc::new(Sections {
                values: (0..height / 16)
                    .map(|_| std::array::from_fn(|_| default.clone()))
                    .collect(),
                slots: Box::default(),
            }),
        })
    }
    /// Cache identical vertical neighbours once, retaining the original
    /// quart order and all 64 values of every distinct section.
    pub(super) fn compact(&mut self)
    where
        T: Eq,
    {
        let data = Arc::make_mut(&mut self.storage);
        let count = data.values.len();
        if count < 2 || count > u16::MAX as usize || !data.slots.is_empty() {
            return;
        }
        let mut slots = vec![0; count];
        let mut last = 0;
        for (i, slot) in slots.iter_mut().enumerate().skip(1) {
            if data.values[i] != data.values[last] {
                last += 1;
                data.values.swap(last, i);
            }
            *slot = last as u16;
        }
        if last + 1 < count {
            data.values.truncate(last + 1);
            data.values.shrink_to_fit();
            data.slots = slots.into_boxed_slice();
        }
    }

    /// For set membership only. Visiting the retained rows suffices to
    /// find every biome in the column.
    pub(super) fn stored_sections(&self) -> &[[T; 64]] {
        &self.storage.values
    }

    pub fn section(&self, index: usize) -> Option<&[T; 64]> {
        let slot = if self.storage.slots.is_empty() {
            index
        } else {
            usize::from(*self.storage.slots.get(index)?)
        };
        self.storage.values.get(slot)
    }
    /// Vanilla clamps quart Y to the chunk and wraps X/Z to the local 4×4 grid.
    /// The caller is responsible for selecting the chunk containing X/Z.
    pub fn noise_biome(&self, quart: [i32; 3]) -> &T {
        let bottom = self.min_y >> 2;
        let y = quart[1].clamp(bottom, bottom + (self.height >> 2) - 1);
        let section = ((y - bottom) >> 2) as usize;
        &self.section(section).expect("clamped biome section")[index(quart[0], y, quart[2])]
    }
    /// The quart Ys `noise_biome` clamps to: the lowest and the highest.
    pub fn quart_range(&self) -> (i32, i32) {
        let bottom = self.min_y >> 2;
        (bottom, bottom + (self.height >> 2) - 1)
    }
    /// Fill the sections intersecting inclusive generation bounds. Sections are
    /// visited bottom to top; each resolver sees X/Y/Z loop order. A failed
    /// section retains its previous values while earlier sections stay committed.
    /// This does not decorate the resolver with blending or below-zero retrogen.
    pub fn fill<E>(
        &mut self,
        min_y: i32,
        max_y: i32,
        mut resolve: impl FnMut([i32; 3]) -> Result<T, E>,
    ) -> Result<(), BiomeFillError<E>> {
        self.fill_using_chunk(min_y, max_y, |quart, _| resolve(quart))
    }
    /// Decorate candidate sampling with the pinned below-zero biome policy.
    /// `upgrading` is captured once for this fill, as at native resolver creation.
    /// Keys describe holder identity; unkeyed/direct values must return `None`.
    pub fn fill_with_retrogen<E>(
        &mut self,
        min_y: i32,
        max_y: i32,
        upgrading: bool,
        resolve: impl FnMut([i32; 3]) -> Result<T, E>,
        biome_key: impl Fn(&T) -> Option<&str>,
    ) -> Result<(), BiomeFillError<E>> {
        let mut resolver = crate::retrogen::RetrogenBiomeResolver::new(upgrading, resolve);
        self.fill_using_chunk(min_y, max_y, |quart, chunk| {
            resolver.sample(quart, &biome_key, |old| Ok(chunk.noise_biome(old).clone()))
        })
    }
    fn fill_using_chunk<E>(
        &mut self,
        min_y: i32,
        max_y: i32,
        mut resolve: impl FnMut([i32; 3], &Self) -> Result<T, E>,
    ) -> Result<(), BiomeFillError<E>> {
        if min_y < self.min_y || max_y >= self.min_y + self.height || min_y > max_y {
            return Err(BiomeFillError::InvalidBounds);
        }
        if !self.storage.slots.is_empty() {
            let values = self
                .storage
                .slots
                .iter()
                .map(|&slot| self.storage.values[usize::from(slot)].clone())
                .collect();
            self.storage = Arc::new(Sections {
                values,
                slots: Box::default(),
            });
        }
        let x = self.position.x.wrapping_shl(4) >> 2;
        let z = self.position.z.wrapping_shl(4) >> 2;
        for section_y in (min_y >> 4)..=(max_y >> 4) {
            let section = (section_y - (self.min_y >> 4)) as usize;
            let mut values = self.storage.values[section].clone();
            for dx in 0..4 {
                for dy in 0..4 {
                    for dz in 0..4 {
                        let quart = [
                            x.wrapping_add(dx),
                            section_y.wrapping_shl(2).wrapping_add(dy),
                            z.wrapping_add(dz),
                        ];
                        values[index(dx, dy, dz)] =
                            resolve(quart, self).map_err(BiomeFillError::Resolve)?;
                    }
                }
            }
            Arc::make_mut(&mut self.storage).values[section] = values;
        }
        Ok(())
    }
}
fn index(x: i32, y: i32, z: i32) -> usize {
    (((y & 3) << 4) | ((z & 3) << 2) | (x & 3)) as usize
}

/// Resident biome sections shared by decoration selection and block biome zoom.
/// The seed is already obfuscated, as for `BiomeZoom` and the client protocol.
pub struct BiomeRegion<T> {
    chunks: BTreeMap<(i32, i32), BiomeChunk<T>>,
    zoom: BiomeZoom,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BiomeRegionError {
    InvalidChunks,
    MissingChunk(ChunkPos),
}
impl std::fmt::Display for BiomeRegionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for BiomeRegionError {}
impl<T: Clone> BiomeRegion<T> {
    pub fn new(chunks: Vec<BiomeChunk<T>>, obfuscated_seed: i64) -> Result<Self, BiomeRegionError> {
        if chunks.is_empty() || chunks.len() > 4096 {
            return Err(BiomeRegionError::InvalidChunks);
        }
        let min = chunks[0].min_y;
        let height = chunks[0].height;
        let mut stored = BTreeMap::new();
        for chunk in chunks {
            if chunk.min_y != min || chunk.height != height {
                return Err(BiomeRegionError::InvalidChunks);
            }
            if stored
                .insert((chunk.position.x, chunk.position.z), chunk)
                .is_some()
            {
                return Err(BiomeRegionError::InvalidChunks);
            }
        }
        Ok(Self {
            chunks: stored,
            zoom: BiomeZoom::new(obfuscated_seed),
        })
    }
    pub fn chunk(&self, p: ChunkPos) -> Result<&BiomeChunk<T>, BiomeRegionError> {
        self.chunks
            .get(&(p.x, p.z))
            .ok_or(BiomeRegionError::MissingChunk(p))
    }
    pub fn chunk_mut(&mut self, p: ChunkPos) -> Result<&mut BiomeChunk<T>, BiomeRegionError> {
        self.chunks
            .get_mut(&(p.x, p.z))
            .ok_or(BiomeRegionError::MissingChunk(p))
    }
    pub fn noise_biome(&self, quart: [i32; 3]) -> Result<&T, BiomeRegionError> {
        Ok(self
            .chunk(ChunkPos::new(quart[0] >> 2, quart[2] >> 2))?
            .noise_biome(quart))
    }
    pub fn biome(&self, block: BlockPos) -> Result<&T, BiomeRegionError> {
        self.noise_biome(self.zoom.quart_at_block(block))
    }
    pub fn quart_at_block(&self, block: BlockPos) -> [i32; 3] {
        self.zoom.quart_at_block(block)
    }
    pub fn zoom(&self) -> BiomeZoom {
        self.zoom
    }
    /// Distinct values currently stored anywhere in the chunk. The result is
    /// sorted by biome identity; callers must not use this order as registry order.
    pub fn present_in_chunk(&self, p: ChunkPos) -> Result<Vec<T>, BiomeRegionError>
    where
        T: Ord,
    {
        Ok(self
            .chunk(p)?
            .stored_sections()
            .iter()
            .flatten()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    #[test]
    fn shared_rows_preserve_quarts_and_partial_refills() {
        let mut chunk = BiomeChunk::new(ChunkPos::new(0, 0), -32, 128, 0u32).unwrap();
        let labels = [8, 8, 5, 7, 7, 8, 8, 8];
        chunk
            .fill(-32, 95, |[x, y, z]| {
                Ok::<_, ()>(labels[((y + 8) >> 2) as usize] * 100 + index(x, y, z) as u32)
            })
            .unwrap();
        let dense = chunk.clone();
        chunk.compact();
        assert_eq!(chunk.stored_sections().len(), 4);
        assert!(chunk.heap_bytes() < dense.heap_bytes());
        assert_eq!(chunk.section(8), None);
        for i in 0..8 {
            assert_eq!(chunk.section(i), dense.section(i));
        }
        for y in -12..30 {
            for x in -2..5 {
                assert_eq!(chunk.noise_biome([x, y, 3]), dense.noise_biome([x, y, 3]));
            }
        }
        let snapshot = chunk.clone();
        assert!(Arc::ptr_eq(&chunk.storage, &snapshot.storage));
        let result = chunk.fill(-16, 15, |[_, y, _]| if y == 1 { Err(()) } else { Ok(5) });
        assert!(matches!(result, Err(BiomeFillError::Resolve(()))));
        assert_eq!(chunk.section(1), Some(&[5; 64]));
        assert_eq!(chunk.section(2), dense.section(2));
        assert_eq!(chunk.section(0), dense.section(0));
        assert_eq!(snapshot.section(1), dense.section(1));
        assert!(!Arc::ptr_eq(&chunk.storage, &snapshot.storage));
    }
}
