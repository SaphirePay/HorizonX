//! The parts of a chunk that fill space: blocks, biomes, light and height
//! maps, each cell told from the cells around it that came before.
use super::model::{Coder, Model, Symbols, hash};
use horizon_core::{
    position::BlockPos,
    random::{PositionalRandom, RandomSource, XoroshiroPositionalRandom, XoroshiroRandom},
};

/// Blocks along one side of a section.
const S: usize = 16;

/// The two dice rolls of the overworld's terrain that the seed repeats: how
/// high the bedrock floor reaches and where deepslate turns to stone.
/// Only a hint for the guesses: wrong rolls cost space, never blocks.
pub struct Rolls {
    floor: XoroshiroPositionalRandom,
    deepslate: XoroshiroPositionalRandom,
}
impl Rolls {
    pub fn new(seed: i64) -> Self {
        let root = XoroshiroRandom::new(seed).fork_positional();
        Self {
            floor: root
                .from_hash_of("minecraft:bedrock_floor")
                .fork_positional(),
            deepslate: root.from_hash_of("minecraft:deepslate").fork_positional(),
        }
    }
    /// 0: nothing is rolled at this height; 1: the lower block; 2: the upper.
    pub fn at(&self, x: i32, y: i32, z: i32) -> u32 {
        let (random, above, span) = match y {
            -63..=-60 => (&self.floor, y + 64, 5.0),
            1..=7 => (&self.deepslate, y, 8.0),
            _ => return 0,
        };
        let chance = 1.0 - f64::from(above) / span;
        let roll = f64::from(random.at(BlockPos::new(x, y, z)).next_float());
        if roll < chance { 1 } else { 2 }
    }
}

/// Where a chunk lies: its position, and its corner in the group's grid.
#[derive(Clone, Copy)]
pub struct Place {
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub x: usize,
    pub z: usize,
}

/// The blocks of a group of chunks as far as they are known.
pub struct Blocks {
    model: Model<6>,
    /// Inside one block's mass: fewer views are enough, and most cells are.
    inside: Model<4>,
    /// The same for sixteen cells at once.
    rows: Model<3>,
    uniform: Model<3>,
    symbols: Symbols,
    width: usize,
    /// The section Y of the grid's first section.
    bottom: i32,
    symbol_bits: u32,
    pub grid: Vec<u16>,
    /// Each state's deepslate or stone twin, itself without one.
    twins: Vec<u16>,
    rolls: Option<Rolls>,
}
impl Blocks {
    pub fn new(
        side: usize,
        bottom: i32,
        sections: usize,
        twins: Vec<u16>,
        rolls: Option<Rolls>,
    ) -> Self {
        let width = side * S + 2;
        Self {
            model: Model::new(19, 192),
            inside: Model::new(16, 16),
            rows: Model::new(12, 1),
            uniform: Model::new(12, 1),
            symbols: Symbols::new(18),
            width,
            bottom,
            symbol_bits: usize::BITS - twins.len().leading_zeros(),
            grid: vec![0; width * width * (sections * S + 2)],
            twins,
            rolls,
        }
    }
    /// The block at a place in the chunk, if the grid reaches there.
    pub fn block(&self, place: Place, [x, y, z]: [i32; 3]) -> u32 {
        let up = y - self.bottom * 16;
        let inside = up >= 0 && self.width > 2;
        inside
            .then(|| {
                self.grid
                    .get(self.index(place, x as usize, up as usize, z as usize))
            })
            .flatten()
            .map_or(u32::MAX, |&b| b.into())
    }
    /// The grid index of a chunk's cell; `y` counts from the grid's bottom.
    #[inline]
    pub fn index(&self, place: Place, x: usize, y: usize, z: usize) -> usize {
        ((y + 2) * self.width + place.z + z + 1) * self.width + place.x + x + 1
    }
    pub fn layer(&self) -> usize {
        self.width * self.width
    }
    pub fn width(&self) -> usize {
        self.width
    }
    /// Deepslate and stone trade places where the seed put deepslate, so the
    /// guesses see one kind of rock all the way down. Its own inverse.
    fn swap_rock(&self, place: Place, section: i32, cells: &mut [u16]) {
        let Some(rolls) = self.rolls.as_ref().filter(|_| section <= 0) else {
            return;
        };
        for (i, cell) in cells.iter_mut().enumerate() {
            let y = section * 16 + (i >> 8) as i32;
            let (x, z) = ((i & 15) as i32, (i >> 4 & 15) as i32);
            if y <= 0 || y < 8 && rolls.at(place.chunk_x * 16 + x, y, place.chunk_z * 16 + z) == 1 {
                *cell = self.twins.get(usize::from(*cell)).copied().unwrap_or(*cell);
            }
        }
    }
    /// One section of a chunk; `below` is what the section under it was
    /// (`section`'s last result, `u32::MAX` for the first).
    pub fn section(
        &mut self,
        c: &mut impl Coder,
        place: Place,
        section: i32,
        cells: &mut [u16],
        below: u32,
    ) -> u32 {
        self.swap_rock(place, section, cells);
        let base = (section - self.bottom) as usize * S;
        let height = section as u32;
        let flat = cells.iter().all(|&v| v == cells[0]);
        let contexts = [height, hash([height, below]), below];
        let result = if self.uniform.code(c, flat, &contexts, 0) {
            let v = self
                .symbols
                .code(c, cells[0], self.symbol_bits, below, 0x1_0000 ^ height);
            cells.fill(v);
            for y in 0..S {
                for z in 0..S {
                    let at = self.index(place, 0, base + y, z);
                    self.grid[at..at + S].fill(v);
                }
            }
            u32::from(v)
        } else {
            for (row, cells) in cells.chunks_exact_mut(S).enumerate() {
                let (y, z) = (row >> 4, row & 15);
                let world_y = section * 16 + y as i32;
                let start = self.index(place, 0, base + y, z);
                let rolled = self.rolls.is_some() && (-63..=-60).contains(&world_y);
                if let Some(d) = self.mass(start).filter(|_| !rolled) {
                    let whole = cells.iter().all(|&v| v == d);
                    let two = u32::from(self.grid[start - 2 * self.layer()] == d);
                    let d = u32::from(d);
                    let contexts = [
                        d,
                        hash([d, world_y as u32]),
                        hash([d, two, world_y as u32 >> 3]),
                    ];
                    if self.rows.code(c, whole, &contexts, 0) {
                        cells.fill(d as u16);
                        self.grid[start..start + S].fill(d as u16);
                        continue;
                    }
                }
                for (x, cell) in cells.iter_mut().enumerate() {
                    let roll = match &self.rolls {
                        Some(rolls) if world_y < -59 => rolls.at(
                            place.chunk_x * 16 + x as i32,
                            world_y,
                            place.chunk_z * 16 + z as i32,
                        ),
                        _ => 0,
                    };
                    *cell = self.cell(c, *cell, start + x, world_y as u32, x, z, roll);
                    self.grid[start + x] = *cell;
                }
            }
            0x2_0000
        };
        self.swap_rock(place, section, cells);
        result
    }
    /// The block a row starting at `start` lies in the middle of, if every
    /// cell known around it is that block.
    fn mass(&self, start: usize) -> Option<u16> {
        let (row, layer) = (self.width, self.layer());
        let d = self.grid[start - layer];
        let around = [
            start - row,
            start - layer - row,
            start - layer,
            start - layer + row,
        ];
        let whole = around
            .iter()
            .all(|&at| self.grid[at - 1..=at + S].iter().all(|&v| v == d));
        (whole && self.grid[start - 1] == d).then_some(d)
    }
    #[inline]
    #[allow(clippy::too_many_arguments)] // One hot call: a struct of these would be built per block.
    fn cell(
        &mut self,
        c: &mut impl Coder,
        value: u16,
        at: usize,
        y: u32,
        x: usize,
        z: usize,
        roll: u32,
    ) -> u16 {
        let (row, layer) = (self.width, self.width * self.width);
        let grid = &self.grid;
        let block = |i: usize| u32::from(grid[i]);
        // d: down, w: west, n: north, e: east, s: south, doubled: two away.
        let (d, w, n) = (block(at - layer), block(at - 1), block(at - row));
        let (nw, ne) = (block(at - row - 1), block(at - row + 1));
        let (de, ds) = (block(at - layer + 1), block(at - layer + row));
        let (dw, dn) = (block(at - layer - 1), block(at - layer - row));
        let (dd, dse) = (block(at - 2 * layer), block(at - layer + row + 1));
        let ww = block(at - if x > 1 { 2 } else { 1 });
        let nn = block(at - if z > 1 { 2 * row } else { row });
        let band = y as i32 as u32 >> 3;
        if roll == 0 && [w, n, nw, ne, de, ds, dw, dn].iter().all(|&v| v == d) {
            let wide = u32::from(d == dd)
                | u32::from(d == ww) << 1
                | u32::from(d == nn) << 2
                | u32::from(d == dse) << 3;
            let contexts = [
                hash([d, 1]),
                hash([d, y, 2]),
                hash([d, wide, 3]),
                hash([d, wide, band, 4]),
            ];
            if self
                .inside
                .code(c, u32::from(value) == d, &contexts, wide as usize)
            {
                return d as u16;
            }
            return self
                .symbols
                .code(c, value, self.symbol_bits, d, 0x3_0000 ^ band);
        }
        let dww = block(at - layer - if x > 1 { 2 } else { 1 });
        let dnn = block(at - layer - if z > 1 { 2 * row } else { row });
        let same = u32::from(w == dw)
            | u32::from(n == dn) << 1
            | u32::from(d == dw) << 2
            | u32::from(d == dn) << 3;
        let mut candidates = [d, w, n, ne, nw, de, ds, dd];
        if w == n && w != d && w != dw {
            candidates.swap(0, 1);
        }
        let salt = roll.wrapping_mul(0x1B87_3593);
        let contexts = [
            hash([d, w, n, 1]),
            hash([d, w, n, nw, ne, dw, dn, 2]),
            hash([d, dd, w, 4]),
            hash([d, w, n, de, ds, nw, ne, dd, 6]),
            hash([w, n, ne, y >> 2, 7]),
            hash([d, w, n, ww, nn, dse, dww, dnn, de, ds, 10]),
        ];
        let mut tried = [0; 4];
        let mut count = 0;
        for candidate in candidates {
            if tried[..count].contains(&candidate) {
                continue;
            }
            let step = match count {
                0 => 0,
                k => (k as u32).wrapping_mul(0x5851_F42D) ^ candidate.wrapping_mul(0x2545_F491),
            };
            let views = contexts.map(|h| (h ^ salt).wrapping_add(step));
            let set = (roll as usize) << 6 | count << 4 | same as usize;
            if self
                .model
                .code(c, u32::from(value) == candidate, &views, set)
            {
                return candidate as u16;
            }
            tried[count] = candidate;
            count += 1;
            if count == tried.len() {
                break;
            }
        }
        self.symbols
            .code(c, value, self.symbol_bits, d, 0x2_0000 ^ band)
    }
}

/// Biomes: 4 x 4 x 4 cells a section, large even patches.
pub struct Biomes {
    model: Model<3>,
    symbols: Symbols,
}
impl Biomes {
    pub fn new() -> Self {
        Self {
            model: Model::new(14, 1),
            symbols: Symbols::new(14),
        }
    }
    /// `below` is the section under this one, `[u16::MAX; 64]` for the first.
    pub fn section(&mut self, c: &mut impl Coder, cells: &mut [u16], below: &[u16], bits: u32) {
        for i in 0..64 {
            let d = if i >= 16 {
                cells[i - 16]
            } else {
                below[48 + i]
            };
            let w = if i & 3 > 0 { cells[i - 1] } else { d };
            let n = if i & 12 > 0 { cells[i - 4] } else { d };
            let (d, w, n) = (u32::from(d), u32::from(w), u32::from(n));
            // The layer below, else the cell beside.
            let guess = if d == u32::from(u16::MAX) { w } else { d };
            let contexts = [
                hash([d, w, n]),
                hash([u32::from(d == w), u32::from(w == n)]),
                i as u32,
            ];
            cells[i] = if self
                .model
                .code(c, u32::from(cells[i]) == guess, &contexts, 0)
            {
                guess as u16
            } else {
                self.symbols.code(c, cells[i], bits, d, w)
            };
        }
    }
}

/// Light: what the blocks above and beside let through, learned per block.
pub struct Light {
    model: Model<5>,
    uniform: Model<3>,
    rows: Model<3>,
    symbols: Symbols,
    /// The level last seen under each of two contexts.
    usual: Vec<u8>,
    grid: Vec<u8>,
}
const USUAL_BITS: u32 = 16;
impl Light {
    pub fn new(blocks: &Blocks) -> Self {
        Self {
            model: Model::new(18, 2),
            uniform: Model::new(12, 1),
            rows: Model::new(12, 1),
            symbols: Symbols::new(16),
            usual: vec![0; 2 << USUAL_BITS],
            // One layer above the blocks, for the light over the top.
            grid: vec![0; blocks.grid.len() + blocks.layer()],
        }
    }
    /// Nothing lit yet: sky light starts full, block light dark.
    pub fn clear(&mut self, level: u8) {
        self.grid.fill(level);
    }
    /// The one block of the row starting at `start` and the one light level
    /// over, behind and beside it, where they are the same all along.
    fn even(&self, blocks: &Blocks, start: usize) -> Option<(u16, u8)> {
        let (row, layer) = (blocks.width(), blocks.layer());
        let (block, light) = (blocks.grid[start], self.grid[start + layer]);
        let same = |at: usize| self.grid[at..at + S].iter().all(|&v| v == light);
        (self.grid[start - 1] == light
            && blocks.grid[start..start + S].iter().all(|&b| b == block)
            && same(start + layer)
            && same(start - row))
        .then_some((block, light))
    }
    /// One section's 2,048 bytes, two cells each, from its top layer down.
    pub fn section(
        &mut self,
        c: &mut impl Coder,
        blocks: &Blocks,
        place: Place,
        base: usize,
        bytes: &mut [u8],
        sky: bool,
    ) {
        let kind = u32::from(sky);
        let top = self.grid[blocks.index(place, 0, base + S, 0)];
        let flat = bytes[0] & 15 == bytes[0] >> 4 && bytes.iter().all(|b| *b == bytes[0]);
        let contexts = [
            kind,
            hash([kind, u32::from(top)]),
            hash([kind, base as u32]),
        ];
        if self.uniform.code(c, flat, &contexts, 0) {
            let v = self
                .symbols
                .code(c, u16::from(bytes[0] & 15), 4, u32::from(top), kind)
                as u8;
            bytes.fill(v << 4 | v);
            for y in 0..S {
                for z in 0..S {
                    let at = blocks.index(place, 0, base + y, z);
                    self.grid[at..at + S].fill(v);
                }
            }
            return;
        }
        let (row, layer) = (blocks.width(), blocks.layer());
        for y in (0..S).rev() {
            for z in 0..S {
                let start = blocks.index(place, 0, base + y, z);
                if let Some((block, light)) = self.even(blocks, start) {
                    let half = y << 7 | z << 3;
                    let row = &mut bytes[half..half + S / 2];
                    let whole = row.iter().all(|&b| b == light << 4 | light);
                    let (block, level) = (u32::from(block), u32::from(light));
                    let contexts = [
                        hash([level, kind]),
                        hash([block, level, kind]),
                        hash([level, kind, base as u32]),
                    ];
                    if self.rows.code(c, whole, &contexts, 0) {
                        row.fill(light << 4 | light);
                        self.grid[start..start + S].fill(light);
                        continue;
                    }
                }
                for x in 0..S {
                    let i = y << 8 | z << 4 | x;
                    let at = start + x;
                    let level = |i: usize| u32::from(self.grid[i]);
                    let block = |i: usize| u32::from(blocks.grid.get(i).copied().unwrap_or(0));
                    let (u, w, n) = (level(at + layer), level(at - 1), level(at - row));
                    let (ue, us) = (level(at + layer + 1), level(at + layer + row));
                    let here = block(at);
                    let near = hash([here, u, w, n, kind]);
                    let wide = hash([
                        near,
                        ue,
                        us,
                        block(at - layer),
                        block(at + 1),
                        block(at + row),
                    ]);
                    let first = (near >> (32 - USUAL_BITS)) as usize;
                    let second = (wide >> (32 - USUAL_BITS)) as usize | 1 << USUAL_BITS;
                    let (a, b) = (self.usual[first], self.usual[second]);
                    let value = bytes[i >> 1] >> ((i & 1) * 4) & 15;
                    let contexts = [
                        near,
                        wide,
                        hash([u, w, n, u32::from(b), kind]),
                        hash([here, u32::from(b), kind]),
                        hash([u32::from(a), u32::from(b), kind]),
                    ];
                    let v = if self.model.code(c, value == b, &contexts, 0) {
                        b
                    } else if a != b && self.model.code(c, value == a, &contexts.map(|h| !h), 1) {
                        a
                    } else {
                        self.symbols
                            .code(c, u16::from(value), 4, near, hash([u, w, n]))
                            as u8
                    };
                    self.usual[first] = v;
                    self.usual[second] = v;
                    self.grid[at] = v;
                    let shift = (i & 1) * 4;
                    bytes[i >> 1] = bytes[i >> 1] & !(15 << shift) | v << shift;
                }
            }
        }
    }
}

/// Height maps: which blocks count as ground for each map, learned per block.
pub struct Heights {
    model: Model<3>,
    plain: Model<1>,
    symbols: Symbols,
}
impl Heights {
    pub fn new() -> Self {
        Self {
            model: Model::new(16, 1),
            plain: Model::new(8, 1),
            symbols: Symbols::new(14),
        }
    }
    /// Each column's changes of block from the top: (height over it, block).
    pub fn columns(blocks: &Blocks, place: Place, height: usize) -> Vec<Vec<(u16, u16)>> {
        (0..256)
            .map(|i| {
                let mut runs = Vec::new();
                let mut last = None;
                let mut at = blocks.index(place, i & 15, height, i >> 4);
                for y in (0..height).rev() {
                    at -= blocks.layer();
                    let block = blocks.grid[at];
                    if last != Some(block) {
                        runs.push((y as u16 + 1, block));
                        last = Some(block);
                    }
                }
                runs
            })
            .collect()
    }
    pub fn map(
        &mut self,
        c: &mut impl Coder,
        columns: &[Vec<(u16, u16)>],
        kind: u32,
        values: &mut [u16],
    ) {
        let found = columns
            .iter()
            .zip(values.iter())
            .all(|(runs, &v)| v == 0 || runs.iter().any(|r| r.0 == v));
        if !self.plain.code(c, found, &[kind], 0) {
            for v in values {
                *v = self.symbols.code(c, *v, 16, kind, 0);
            }
            return;
        }
        for (runs, value) in columns.iter().zip(values) {
            let mut above = u32::MAX;
            let mut result = 0;
            for &(y, block) in runs {
                let block = u32::from(block);
                let contexts = [hash([kind, block]), hash([kind, block, above]), kind];
                if self.model.code(c, *value == y, &contexts, 0) {
                    result = y;
                    break;
                }
                above = block;
            }
            *value = result;
        }
    }
}

/// Lists of places in a chunk (ticks to come, blocks to look at again), which
/// mostly step from one block to one beside it.
pub struct Spots {
    across: Symbols,
    up: Symbols,
    last: [i32; 3],
    step: [i32; 3],
}
impl Spots {
    pub fn new() -> Self {
        Self {
            across: Symbols::new(14),
            up: Symbols::new(14),
            last: [0; 3],
            step: [0; 3],
        }
    }
    /// x and z within the chunk, y below `1 << height_bits`.
    pub fn code(
        &mut self,
        c: &mut impl Coder,
        spot: [i32; 3],
        height_bits: u32,
        kind: u32,
    ) -> [i32; 3] {
        let [lx, ly, lz] = self.last.map(|v| v as u32);
        let [sx, sy, sz] = self.step.map(|v| v.clamp(-2, 2) as u32);
        let x = i32::from(self.across.code(
            c,
            spot[0] as u16,
            4,
            hash([kind, lx, sx]),
            hash([kind, lx, sz, 1]),
        ));
        let dx = (x - self.last[0]).clamp(-3, 3) as u32;
        let z = i32::from(self.across.code(
            c,
            spot[2] as u16,
            4,
            hash([kind, lz, dx, 2]),
            hash([kind, lz, sz, sx, dx, 3]),
        ));
        let dz = (z - self.last[2]).clamp(-3, 3) as u32;
        let all = (1u32 << height_bits) - 1;
        let rise = (spot[1] as u32).wrapping_sub(ly) & all;
        let rise = u32::from(self.up.code(
            c,
            rise as u16,
            height_bits,
            hash([kind, dx, dz]),
            hash([kind, dx, dz, sy, 1]),
        ));
        let y = (ly.wrapping_add(rise) & all) as i32;
        let next = [x, y, z];
        self.step = [0, 1, 2].map(|i| next[i] - self.last[i]);
        self.last = next;
        next
    }
}
