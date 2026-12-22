//! Chunks taken apart into what each model is good at, and put together again.
use super::{
    cells::{Biomes, Blocks, Heights, Light, Place, Rolls, Spots},
    model::{Bytes, Coder, Decoder, Encoder, Symbols},
};
use crate::{
    compression::invalid,
    nbt::{self, Compound, JavaString, Limits, NamedTag, Tag},
};
use horizon_core::position::ChunkPos;
use std::{collections::HashMap, io};

/// A saved chunk, its data as the game reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub position: ChunkPos,
    pub root: Tag,
}

const MAX_SECTIONS: i32 = 256;
const BLOCK_CELLS: usize = 4096;
const BIOME_CELLS: usize = 64;
const LIGHT_BYTES: usize = 2048;

/// Bits a cell takes in a saved container of `count` kinds.
fn cell_bits(count: usize, least: u32) -> usize {
    (usize::BITS - (count - 1).leading_zeros()).max(least) as usize
}
/// A container's kinds and its cells (one number each into them).
fn open_container(tag: &Tag, cells: usize, least: u32) -> Option<(&[Tag], Vec<u16>)> {
    let Tag::Compound(map) = tag else { return None };
    let Some(Tag::List(palette)) = map.get(&"palette".into()) else {
        return None;
    };
    if palette.is_empty() || palette.len() > cells {
        return None;
    }
    let Some(data) = map.get(&"data".into()) else {
        return (map.len() == 1 && palette.len() == 1).then(|| (&palette[..], vec![0; cells]));
    };
    let Tag::LongArray(words) = data else {
        return None;
    };
    let bits = cell_bits(palette.len(), least);
    let per_word = 64 / bits;
    if map.len() != 2 || words.len() != cells.div_ceil(per_word) {
        return None;
    }
    let read = |i: usize| words[i / per_word] as u64 >> (i % per_word * bits) & ((1 << bits) - 1);
    let values: Vec<u16> = (0..cells).map(|i| read(i) as u16).collect();
    values
        .iter()
        .all(|&v| usize::from(v) < palette.len())
        .then_some((&palette[..], values))
}
/// The container the game saves for these cells: kinds in order of appearance.
fn close_container(cells: &[u16], kinds: &[Tag], least: u32) -> Option<Tag> {
    let mut palette: Vec<u16> = Vec::new();
    let mut last = (u16::MAX, 0u64);
    let mut places: HashMap<u16, u64> = HashMap::new();
    let values: Vec<u64> = cells
        .iter()
        .map(|&v| {
            if last.0 != v || palette.is_empty() {
                let next = palette.len() as u64;
                let place = *places.entry(v).or_insert_with(|| {
                    palette.push(v);
                    next
                });
                last = (v, place);
            }
            last.1
        })
        .collect();
    let tags: Option<Vec<Tag>> = palette
        .iter()
        .map(|&v| kinds.get(usize::from(v)).cloned())
        .collect();
    let mut entries = vec![("palette", Tag::List(tags?))];
    if palette.len() > 1 {
        let bits = cell_bits(palette.len(), least);
        let words = values
            .chunks(64 / bits)
            .map(|word| {
                word.iter()
                    .enumerate()
                    .fold(0, |all, (i, v)| all | v << (i * bits)) as i64
            })
            .collect();
        entries.push(("data", Tag::LongArray(words)));
    }
    Some(Tag::compound(entries))
}
/// A height map's 256 values and the bits each takes, from its words.
fn open_heights(words: &[i64]) -> Option<(u32, Vec<u16>)> {
    let bits = (1..=16).find(|bits| 256usize.div_ceil(64 / bits) == words.len())?;
    let per_word = 64 / bits;
    let values: Vec<u16> = (0..256)
        .map(|i| (words[i / per_word] as u64 >> (i % per_word * bits) & ((1 << bits) - 1)) as u16)
        .collect();
    (close_heights(bits as u32, &values) == words).then_some((bits as u32, values))
}
fn close_heights(bits: u32, values: &[u16]) -> Vec<i64> {
    values
        .chunks(64 / bits as usize)
        .map(|word| {
            word.iter().enumerate().fold(0u64, |all, (i, v)| {
                all | u64::from(*v) << (i * bits as usize)
            }) as i64
        })
        .collect()
}

/// Every kind of block or biome in a group, by number.
#[derive(Default)]
struct Kinds {
    tags: Vec<Tag>,
    numbers: HashMap<Vec<u8>, u16>,
}
impl Kinds {
    fn number(&mut self, tag: &Tag) -> Option<u16> {
        let key = nbt::write_network(tag, Limits::saved()).ok()?;
        if let Some(&n) = self.numbers.get(&key) {
            return Some(n);
        }
        let n = u16::try_from(self.tags.len())
            .ok()
            .filter(|&n| n < u16::MAX)?;
        self.tags.push(tag.clone());
        self.numbers.insert(key, n);
        Some(n)
    }
    fn code(&mut self, c: &mut impl Coder, bytes: &mut Bytes) -> io::Result<()> {
        let count = bytes.number(c, self.tags.len() as u32);
        if count >= u32::from(u16::MAX) {
            return Err(invalid("packed chunks: too many kinds"));
        }
        for i in 0..count as usize {
            let saved = match self.tags.get(i) {
                Some(tag) => {
                    nbt::write_network(tag, Limits::saved()).map_err(|e| invalid(e.to_string()))?
                }
                None => Vec::new(),
            };
            let read = bytes
                .slice(c, &saved, 1 << 20)
                .ok_or_else(|| invalid("packed chunks: a kind is too long"))?;
            if i >= self.tags.len() {
                self.tags.push(
                    nbt::read_network(&read, Limits::saved())
                        .map_err(|e| invalid(e.to_string()))?
                        .0,
                );
            }
        }
        Ok(())
    }
    /// Each block's deepslate or stone twin.
    fn twins(&self) -> Vec<u16> {
        let name = |tag: &Tag| -> Option<String> {
            let name = match tag {
                Tag::String(name) => name.to_string_lossy(),
                Tag::Compound(map) => {
                    let Some(Tag::String(name)) = map.get(&"Name".into()) else {
                        return None;
                    };
                    let name = name.to_string_lossy();
                    let upright = tag.get("Properties").and_then(|p| p.get("axis"))
                        == Some(&Tag::String("y".into()));
                    if map.len() > 1 && !(name == "minecraft:deepslate" && upright) {
                        return None;
                    }
                    name
                }
                _ => return None,
            };
            Some(name.strip_prefix("minecraft:")?.to_owned())
        };
        let names: HashMap<String, u16> = (0u16..)
            .zip(&self.tags)
            .filter_map(|(i, t)| Some((name(t)?, i)))
            .collect();
        let mut twins: Vec<u16> = (0..self.tags.len() as u16).collect();
        for (name, &deep) in &names {
            let twin = match name.strip_prefix("deepslate") {
                Some("") => "stone",
                Some(ore) if ore.ends_with("_ore") => &ore[1..],
                _ => continue,
            };
            if let Some(&twin) = names.get(twin) {
                twins[usize::from(deep)] = twin;
                twins[usize::from(twin)] = deep;
            }
        }
        twins
    }
}

struct Section {
    y: i8,
    blocks: Option<Vec<u16>>,
    biomes: Option<Vec<u16>>,
    /// Block light, sky light.
    light: [Option<Vec<u8>>; 2],
}
struct HeightMap {
    name: JavaString,
    bits: u32,
    values: Vec<u16>,
}
/// A block or fluid tick to come.
#[derive(Clone, Copy, Default)]
struct Tick {
    name: u16,
    spot: [i32; 3],
    delay: i32,
    priority: i32,
}
/// A chunk taken apart. One with a shape the game does not save keeps
/// everything in `rest`.
#[derive(Default)]
struct Parts {
    shaped: bool,
    sections: Vec<Section>,
    heights: Vec<HeightMap>,
    /// `block_ticks` and `fluid_ticks`, where every one is of the usual shape.
    ticks: [Option<Vec<Tick>>; 2],
    /// `PostProcessing`: each section's packed places.
    marks: Option<Vec<Vec<u16>>>,
    rest: Compound,
}
const TICK_NAMES: [&str; 2] = ["block_ticks", "fluid_ticks"];
/// Ticks lie between these heights; others stay in `rest`.
const TICK_HEIGHTS: std::ops::Range<i32> = -2048..2048;
fn open_tick(tag: &Tag, position: ChunkPos, names: &mut Kinds) -> Option<Tick> {
    let Tag::Compound(map) = tag else { return None };
    let int = |key: &str| match map.get(&key.into()) {
        Some(&Tag::Int(v)) => Some(v),
        _ => None,
    };
    let (x, y, z) = (int("x")?, int("y")?, int("z")?);
    let name = map
        .get(&"i".into())
        .filter(|t| matches!(t, Tag::String(_)))?;
    let inside = ChunkPos::new(x >> 4, z >> 4) == position && TICK_HEIGHTS.contains(&y);
    (inside && map.len() == 6).then_some(())?;
    Some(Tick {
        name: names.number(name)?,
        spot: [x & 15, y, z & 15],
        delay: int("t")?,
        priority: int("p")?,
    })
}
fn close_tick(tick: &Tick, position: ChunkPos, names: &[Tag]) -> Option<Tag> {
    let [x, y, z] = tick.spot;
    Some(Tag::compound([
        ("i", names.get(usize::from(tick.name))?.clone()),
        ("p", Tag::Int(tick.priority)),
        ("t", Tag::Int(tick.delay)),
        ("x", Tag::Int(position.x * 16 + x)),
        ("y", Tag::Int(y)),
        ("z", Tag::Int(position.z * 16 + z)),
    ]))
}
fn open_marks(tag: &Tag) -> Option<Vec<Vec<u16>>> {
    let Tag::List(lists) = tag else { return None };
    let mark = |tag: &Tag| match tag {
        &Tag::Short(v @ 0..4096) => Some(v as u16),
        _ => None,
    };
    lists
        .iter()
        .map(|list| match list {
            Tag::List(marks) => marks.iter().map(mark).collect(),
            _ => None,
        })
        .collect()
}
const LIGHT_NAMES: [&str; 2] = ["BlockLight", "SkyLight"];

impl Parts {
    fn take(chunk: &Saved, kinds: &mut [Kinds; 3]) -> io::Result<Self> {
        let Tag::Compound(root) = &chunk.root else {
            return Err(invalid("a chunk is not a compound"));
        };
        if let Some(parts) = Self::take_shaped(chunk.position, root, kinds) {
            // Exactly what was saved, or it goes in whole.
            if parts.build(chunk.position, kinds).as_ref() == Some(root) {
                return Ok(parts);
            }
        }
        Ok(Self {
            rest: root.clone(),
            ..Self::default()
        })
    }
    fn take_shaped(
        position: ChunkPos,
        root: &Compound,
        [blocks, biomes, names]: &mut [Kinds; 3],
    ) -> Option<Self> {
        let mut rest = root.clone();
        let Some(Tag::List(saved)) = rest.remove(&"sections".into()) else {
            return None;
        };
        let mut sections: Vec<Section> = Vec::with_capacity(saved.len());
        for tag in &saved {
            let Tag::Compound(map) = tag else { return None };
            let Some(&Tag::Byte(y)) = map.get(&"Y".into()) else {
                return None;
            };
            if sections.last().is_some_and(|s| s.y >= y) {
                return None;
            }
            let read = |key: &str, cells, least, kinds: &mut Kinds| -> Option<Option<Vec<u16>>> {
                let Some(tag) = map.get(&key.into()) else {
                    return Some(None);
                };
                let (palette, mut values) = open_container(tag, cells, least)?;
                let numbers: Option<Vec<u16>> = palette.iter().map(|t| kinds.number(t)).collect();
                let numbers = numbers?;
                values
                    .iter_mut()
                    .for_each(|v| *v = numbers[usize::from(*v)]);
                Some(Some(values))
            };
            let light = LIGHT_NAMES.map(|name| match map.get(&name.into()) {
                Some(Tag::ByteArray(bytes)) if bytes.len() == LIGHT_BYTES => Some(bytes.clone()),
                _ => None,
            });
            sections.push(Section {
                y,
                blocks: read("block_states", BLOCK_CELLS, 4, blocks)?,
                biomes: read("biomes", BIOME_CELLS, 1, biomes)?,
                light,
            });
        }
        let mut heights = Vec::new();
        if let Some(Tag::Compound(maps)) = rest.remove(&"Heightmaps".into()) {
            for (name, words) in maps {
                let Tag::LongArray(words) = words else {
                    return None;
                };
                let (bits, values) = open_heights(&words)?;
                heights.push(HeightMap { name, bits, values });
            }
        }
        for (key, at) in [("xPos", position.x), ("zPos", position.z)] {
            if rest.remove(&key.into()) != Some(Tag::Int(at)) {
                return None;
            }
        }
        let ticks = TICK_NAMES.map(|key| {
            let Some(Tag::List(list)) = rest.get(&key.into()) else {
                return None;
            };
            let ticks: Option<Vec<Tick>> =
                list.iter().map(|t| open_tick(t, position, names)).collect();
            if ticks.is_some() {
                rest.remove(&key.into());
            }
            ticks
        });
        let marks = rest.get(&"PostProcessing".into()).and_then(open_marks);
        if marks.is_some() {
            rest.remove(&"PostProcessing".into());
        }
        Some(Self {
            shaped: true,
            sections,
            heights,
            ticks,
            marks,
            rest,
        })
    }
    fn build(&self, position: ChunkPos, [blocks, biomes, names]: &[Kinds; 3]) -> Option<Compound> {
        let mut root = self.rest.clone();
        if !self.shaped {
            return Some(root);
        }
        let mut sections = Vec::with_capacity(self.sections.len());
        for section in &self.sections {
            let mut entries = vec![("Y", Tag::Byte(section.y))];
            if let Some(cells) = &section.blocks {
                entries.push(("block_states", close_container(cells, &blocks.tags, 4)?));
            }
            if let Some(cells) = &section.biomes {
                entries.push(("biomes", close_container(cells, &biomes.tags, 1)?));
            }
            for (name, bytes) in LIGHT_NAMES.into_iter().zip(&section.light) {
                if let Some(bytes) = bytes {
                    entries.push((name, Tag::ByteArray(bytes.clone())));
                }
            }
            sections.push(Tag::compound(entries));
        }
        let heights = self.heights.iter().map(|m| {
            (
                m.name.clone(),
                Tag::LongArray(close_heights(m.bits, &m.values)),
            )
        });
        root.insert("sections".into(), Tag::List(sections));
        root.insert("Heightmaps".into(), Tag::Compound(heights.collect()));
        for (key, ticks) in TICK_NAMES.into_iter().zip(&self.ticks) {
            if let Some(ticks) = ticks {
                let list: Option<Vec<Tag>> = ticks
                    .iter()
                    .map(|t| close_tick(t, position, &names.tags))
                    .collect();
                root.insert(key.into(), Tag::List(list?));
            }
        }
        if let Some(marks) = &self.marks {
            let list =
                |marks: &Vec<u16>| Tag::List(marks.iter().map(|&v| Tag::Short(v as i16)).collect());
            root.insert(
                "PostProcessing".into(),
                Tag::List(marks.iter().map(list).collect()),
            );
        }
        root.insert("xPos".into(), Tag::Int(position.x));
        root.insert("zPos".into(), Tag::Int(position.z));
        Some(root)
    }
}

/// The seed whose bedrock floor these chunks have, of those that may be it.
fn seed_of(chunks: &[(ChunkPos, Parts)], blocks: &Kinds, seeds: &[i64]) -> Option<i64> {
    let bedrock = |tag: &Tag| match tag {
        Tag::String(name) => *name == "minecraft:bedrock".into(),
        other => other.get("Name") == Some(&Tag::String("minecraft:bedrock".into())),
    };
    let bedrock = blocks.tags.iter().position(bedrock)? as u16;
    seeds.iter().copied().find(|&seed| {
        let rolls = Rolls::new(seed);
        let (mut right, mut all) = (0, 0);
        for (position, parts) in chunks {
            let floor = parts
                .sections
                .iter()
                .find(|s| s.y == -4)
                .and_then(|s| s.blocks.as_ref());
            for (i, &cell) in floor
                .into_iter()
                .flat_map(|cells| cells.iter().enumerate().take(5 * 256).skip(256))
            {
                let (x, y, z) = ((i & 15) as i32, (i >> 8) as i32 - 64, (i >> 4 & 15) as i32);
                let low = rolls.at(position.x * 16 + x, y, position.z * 16 + z) == 1;
                right += usize::from(low == (cell == bedrock));
                all += 1;
            }
        }
        all > 0 && right * 10 > all * 9
    })
}

/// Every model of a group.
struct Models {
    bytes: Bytes,
    blocks: Blocks,
    biomes: Biomes,
    biome_bits: u32,
    light: [Light; 2],
    heights: Heights,
    spots: [Spots; 3],
    tick_names: Symbols,
    bottom: i32,
    count: usize,
}
impl Models {
    fn new(
        bytes: Bytes,
        side: usize,
        bottom: i32,
        count: usize,
        kinds: &[Kinds; 3],
        seed: Option<i64>,
    ) -> Self {
        let blocks = Blocks::new(side, bottom, count, kinds[0].twins(), seed.map(Rolls::new));
        let mut light = [Light::new(&blocks), Light::new(&blocks)];
        light[1].clear(15);
        Self {
            bytes,
            biomes: Biomes::new(),
            biome_bits: usize::BITS - kinds[1].tags.len().leading_zeros(),
            light,
            heights: Heights::new(),
            spots: [Spots::new(), Spots::new(), Spots::new()],
            tick_names: Symbols::new(14),
            blocks,
            bottom,
            count,
        }
    }
    /// One chunk, written from `parts` or read into it.
    fn chunk(&mut self, c: &mut impl Coder, place: Place, parts: &mut Parts) -> io::Result<()> {
        let bytes = &mut self.bytes;
        let rest = NamedTag {
            name: "".into(),
            tag: Tag::Compound(std::mem::take(&mut parts.rest)),
        };
        let saved = nbt::write_named(&rest, Limits::saved()).map_err(|e| invalid(e.to_string()))?;
        let read = bytes
            .slice(c, &saved, Limits::saved().max_bytes)
            .ok_or_else(|| invalid("packed chunk too long"))?;
        let (
            NamedTag {
                tag: Tag::Compound(rest),
                ..
            },
            _,
        ) = nbt::read_named(&read, Limits::saved()).map_err(|e| invalid(e.to_string()))?
        else {
            return Err(invalid("packed chunk is not a compound"));
        };
        parts.rest = rest;
        parts.shaped = bytes.code(c, u8::from(parts.shaped)) == 1;
        if !parts.shaped {
            return Ok(());
        }
        let sections = usize::from(bytes.code(c, parts.sections.len() as u8));
        for i in 0..sections {
            let mut head = [0; 2];
            if let Some(s) = parts.sections.get(i) {
                let has = [
                    s.blocks.is_some(),
                    s.biomes.is_some(),
                    s.light[0].is_some(),
                    s.light[1].is_some(),
                ];
                let has = has
                    .iter()
                    .enumerate()
                    .fold(0, |all, (i, &b)| all | u8::from(b) << i);
                // The Y each section would have if none were missing.
                head = [
                    s.y.wrapping_sub(self.bottom as i8)
                        .wrapping_sub(i as u8 as i8) as u8,
                    has,
                ];
            }
            head = head.map(|b| bytes.code(c, b));
            if i >= parts.sections.len() {
                let (y, has) = (
                    head[0]
                        .wrapping_add(i as u8)
                        .wrapping_add(self.bottom as u8) as i8,
                    head[1],
                );
                let light = |bit: u8| (has >> bit & 1 != 0).then(|| vec![0; LIGHT_BYTES]);
                parts.sections.push(Section {
                    y,
                    blocks: (has & 1 != 0).then(|| vec![0; BLOCK_CELLS]),
                    biomes: (has & 2 != 0).then(|| vec![0; BIOME_CELLS]),
                    light: [light(2), light(3)],
                });
            }
        }
        let (bottom, count) = (self.bottom, self.count);
        let inside = |y: i8| {
            usize::try_from(i32::from(y) - bottom)
                .ok()
                .filter(|&i| i < count)
        };
        let mut below = u32::MAX;
        let mut biome_below = vec![u16::MAX; BIOME_CELLS];
        for section in &mut parts.sections {
            if let Some(cells) = &mut section.blocks {
                inside(section.y).ok_or_else(|| invalid("packed section outside its chunk"))?;
                below = self
                    .blocks
                    .section(c, place, i32::from(section.y), cells, below);
            }
            if let Some(cells) = &mut section.biomes {
                self.biomes.section(c, cells, &biome_below, self.biome_bits);
                biome_below.clone_from(cells);
            }
        }
        self.lists(c, place, parts)?;
        let maps = usize::from(self.bytes.code(c, parts.heights.len() as u8));
        if maps > 0 {
            let columns = Heights::columns(&self.blocks, place, self.count * 16);
            for i in 0..maps {
                let (name, bits) = parts
                    .heights
                    .get(i)
                    .map_or_else(Default::default, |m| (m.name.to_string_lossy(), m.bits));
                let name = self
                    .bytes
                    .slice(c, name.as_bytes(), 1024)
                    .ok_or_else(|| invalid("packed name too long"))?;
                let bits = u32::from(self.bytes.code(c, bits as u8));
                if i >= parts.heights.len() {
                    if !(1..=16).contains(&bits) {
                        return Err(invalid("packed height map is damaged"));
                    }
                    let name = String::from_utf8_lossy(&name).as_ref().into();
                    parts.heights.push(HeightMap {
                        name,
                        bits,
                        values: vec![0; 256],
                    });
                }
                self.heights
                    .map(c, &columns, i as u32, &mut parts.heights[i].values);
            }
        }
        for kind in 0..2 {
            for section in parts.sections.iter_mut().rev() {
                let Some(bytes) = &mut section.light[kind] else {
                    continue;
                };
                match inside(section.y) {
                    Some(i) => {
                        self.light[kind].section(c, &self.blocks, place, i * 16, bytes, kind == 1)
                    }
                    None => return Err(invalid("packed light outside its chunk")),
                }
            }
        }
        Ok(())
    }
}
impl Models {
    /// The ticks to come and the marked places.
    fn lists(&mut self, c: &mut impl Coder, place: Place, parts: &mut Parts) -> io::Result<()> {
        let too_long = || invalid("packed list too long");
        for (kind, ticks) in parts.ticks.iter_mut().enumerate() {
            let count = self
                .bytes
                .length(c, ticks.as_ref().map(Vec::len))
                .ok_or_else(too_long)?;
            let Some(count) = count else { continue };
            let ticks = ticks.get_or_insert_default();
            let mut last = Tick::default();
            for i in 0..count {
                let mut tick = ticks.get(i).copied().unwrap_or_default();
                let [x, y, z] = tick.spot;
                let low = TICK_HEIGHTS.start;
                let [x, y, z] = self.spots[kind].code(c, [x, y - low, z], 12, kind as u32);
                tick.spot = [x, y + low, z];
                let block = self.blocks.block(place, tick.spot);
                tick.name = self.tick_names.code(
                    c,
                    tick.name,
                    16,
                    block,
                    u32::from(last.name) << 1 | kind as u32,
                );
                tick.delay = last
                    .delay
                    .wrapping_add(self.bytes.signed(c, tick.delay.wrapping_sub(last.delay)));
                tick.priority = last.priority.wrapping_add(
                    self.bytes
                        .signed(c, tick.priority.wrapping_sub(last.priority)),
                );
                last = tick;
                match ticks.get_mut(i) {
                    Some(t) => *t = tick,
                    None => ticks.push(tick),
                }
            }
        }
        let count = self
            .bytes
            .length(c, parts.marks.as_ref().map(Vec::len))
            .ok_or_else(too_long)?;
        let Some(count) = count else { return Ok(()) };
        let marks = parts.marks.get_or_insert_default();
        for i in 0..count {
            if i >= marks.len() {
                marks.push(Vec::new());
            }
            let list = &mut marks[i];
            let count = self
                .bytes
                .length(c, Some(list.len()))
                .flatten()
                .ok_or_else(too_long)?;
            for j in 0..count {
                let v = i32::from(list.get(j).copied().unwrap_or(0));
                let [x, y, z] = self.spots[2].code(c, [v & 15, v >> 4 & 15, v >> 8], 4, 2);
                let v = (x | y << 4 | z << 8) as u16;
                match list.get_mut(j) {
                    Some(old) => *old = v,
                    None => list.push(v),
                }
            }
        }
        Ok(())
    }
}
fn place(position: ChunkPos, side: usize) -> Place {
    let corner = |v: i32| v.rem_euclid(side as i32) as usize * 16;
    Place {
        chunk_x: position.x,
        chunk_z: position.z,
        x: corner(position.x),
        z: corner(position.z),
    }
}

/// Pack chunks of one `side` x `side` square. `seeds`: the world's, where
/// known; the one whose terrain this is helps, a wrong one is left out.
pub fn encode(chunks: &[Saved], side: usize, seeds: &[i64]) -> io::Result<Vec<u8>> {
    let mut kinds: [Kinds; 3] = Default::default();
    let mut taken = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        taken.push((chunk.position, Parts::take(chunk, &mut kinds)?));
    }
    let heights = |f: fn(&Section) -> bool| {
        taken
            .iter()
            .flat_map(|(_, p)| &p.sections)
            .filter(move |s| f(s))
            .map(|s| i32::from(s.y))
    };
    let any: fn(&Section) -> bool = |s| s.blocks.is_some() || s.light.iter().any(Option::is_some);
    let bottom = heights(any).min().unwrap_or(0);
    let count = heights(any).max().map_or(0, |top| top - bottom + 1);
    let seed = seed_of(&taken, &kinds[0], seeds);

    let mut c = Encoder::new();
    let mut bytes = Bytes::new();
    bytes.code(&mut c, bottom as i8 as u8);
    bytes.number(&mut c, count as u32);
    bytes.code(&mut c, u8::from(seed.is_some()));
    for b in seed.into_iter().flat_map(i64::to_be_bytes) {
        bytes.code(&mut c, b);
    }
    for kinds in &mut kinds {
        kinds.code(&mut c, &mut bytes)?;
    }
    let mut models = Models::new(bytes, side, bottom, count as usize, &kinds, seed);
    for (position, parts) in &mut taken {
        models.chunk(&mut c, place(*position, side), parts)?;
    }
    Ok(c.finish())
}

/// Unpack what `encode` packed: the chunks at `positions`, in that order.
pub fn decode(data: &[u8], positions: &[ChunkPos], side: usize) -> io::Result<Vec<Saved>> {
    let c = &mut Decoder::new(data);
    let mut bytes = Bytes::new();
    let bottom = i32::from(bytes.code(c, 0) as i8);
    let count = bytes.number(c, 0) as i32;
    if !(0..=MAX_SECTIONS).contains(&count) {
        return Err(invalid("packed chunks are damaged"));
    }
    let seed =
        (bytes.code(c, 0) == 1).then(|| i64::from_be_bytes([0; 8].map(|_| bytes.code(c, 0))));
    let mut kinds: [Kinds; 3] = Default::default();
    for kinds in &mut kinds {
        kinds.code(c, &mut bytes)?;
    }
    let mut models = Models::new(bytes, side, bottom, count as usize, &kinds, seed);
    positions
        .iter()
        .map(|&position| {
            let mut parts = Parts::default();
            models.chunk(c, place(position, side), &mut parts)?;
            let root = parts
                .build(position, &kinds)
                .ok_or_else(|| invalid("packed chunk is damaged"))?;
            Ok(Saved {
                position,
                root: Tag::Compound(root),
            })
        })
        .collect()
}
