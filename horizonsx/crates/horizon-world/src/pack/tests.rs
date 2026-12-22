use super::{Saved, decode, encode, pack_region, unpack_region};
use crate::{
    compression::Compression,
    nbt::{Limits, NamedTag, Tag},
    region::{ChunkRecord, RegionFile},
};
use horizon_core::position::ChunkPos;
use std::path::{Path, PathBuf};

fn text(value: &str) -> Tag {
    Tag::String(value.into())
}
/// Numbers that look random and are the same on every run.
struct Dice(u64);
impl Dice {
    fn roll(&mut self, below: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % below
    }
}
/// The words of 4,096 cells with `bits` each.
fn words(cells: &[u64], bits: usize) -> Tag {
    let word = |c: &[u64]| {
        c.iter()
            .enumerate()
            .fold(0, |all, (i, v)| all | v << (i * bits)) as i64
    };
    Tag::LongArray(cells.chunks(64 / bits).map(word).collect())
}
/// A chunk with rock, ore, air, light, height maps, ticks and marks.
fn chunk(x: i32, z: i32, dice: &mut Dice) -> Saved {
    let names = [
        "minecraft:deepslate",
        "minecraft:bedrock",
        "minecraft:iron_ore",
        "minecraft:air",
        "minecraft:deepslate_iron_ore",
    ];
    let sections = (-4i8..4)
        .map(|y| {
            let mut entries = vec![
                ("Y", Tag::Byte(y)),
                (
                    "biomes",
                    Tag::compound([("palette", Tag::List(vec![text("minecraft:plains")]))]),
                ),
            ];
            if y == 3 {
                entries.push((
                    "block_states",
                    Tag::compound([("palette", Tag::List(vec![text("minecraft:air")]))]),
                ));
            } else {
                // In order of appearance, as the game saves them.
                let mut order: Vec<u64> = Vec::new();
                let cells: Vec<u64> = (0..4096)
                    .map(|i| {
                        let kind = if i >> 8 > 12 && y == 2 {
                            3
                        } else if dice.roll(40) == 0 {
                            dice.roll(5)
                        } else {
                            0
                        };
                        order.iter().position(|k| *k == kind).unwrap_or_else(|| {
                            order.push(kind);
                            order.len() - 1
                        }) as u64
                    })
                    .collect();
                let palette = order.iter().map(|&k| text(names[k as usize])).collect();
                entries.push((
                    "block_states",
                    Tag::compound([("palette", Tag::List(palette)), ("data", words(&cells, 4))]),
                ));
                entries.push((
                    "BlockLight",
                    Tag::ByteArray(
                        (0..2048)
                            .map(|_| {
                                if dice.roll(9) == 0 {
                                    dice.roll(256) as u8
                                } else {
                                    0
                                }
                            })
                            .collect(),
                    ),
                ));
                entries.push(("SkyLight", Tag::ByteArray(vec![0xff; 2048])));
            }
            Tag::compound(entries)
        })
        .collect();
    let heights: Vec<u64> = (0..256).map(|_| 100 + dice.roll(20)).collect();
    let ticks = (0..dice.roll(20))
        .map(|_| {
            Tag::compound([
                ("i", text("minecraft:water")),
                ("p", Tag::Int(dice.roll(3) as i32 - 1)),
                ("t", Tag::Int(dice.roll(90) as i32 - 40)),
                ("x", Tag::Int(x * 16 + dice.roll(16) as i32)),
                ("y", Tag::Int(dice.roll(300) as i32 - 64)),
                ("z", Tag::Int(z * 16 + dice.roll(16) as i32)),
            ])
        })
        .collect();
    let marks = (0..8)
        .map(|_| {
            Tag::List(
                (0..dice.roll(4))
                    .map(|_| Tag::Short(dice.roll(4096) as i16))
                    .collect(),
            )
        })
        .collect();
    let root = Tag::compound([
        ("DataVersion", Tag::Int(5023)),
        ("xPos", Tag::Int(x)),
        ("zPos", Tag::Int(z)),
        ("sections", Tag::List(sections)),
        (
            "Heightmaps",
            Tag::compound([("WORLD_SURFACE", words(&heights, 9))]),
        ),
        ("block_ticks", Tag::List(vec![])),
        ("fluid_ticks", Tag::List(ticks)),
        ("PostProcessing", Tag::List(marks)),
        (
            "block_entities",
            Tag::List(vec![Tag::compound([
                ("id", text("minecraft:sign")),
                ("line", text("h\u{e9}llo \u{1f600}")),
            ])]),
        ),
    ]);
    Saved {
        position: ChunkPos::new(x, z),
        root,
    }
}
fn positions(chunks: &[Saved]) -> Vec<ChunkPos> {
    chunks.iter().map(|c| c.position).collect()
}

#[test]
fn chunks_come_back_as_they_were() {
    let mut dice = Dice(7);
    let chunks: Vec<Saved> = [(-8, -8), (-7, -8), (-1, -3), (-8, -1)]
        .map(|(x, z)| chunk(x, z, &mut dice))
        .into();
    let packed = encode(&chunks, 8, &[1, 2]).unwrap();
    assert_eq!(decode(&packed, &positions(&chunks), 8).unwrap(), chunks);
}

/// Shapes the game does not save go in whole.
#[test]
fn unusual_chunks_come_back_as_they_were() {
    let mut dice = Dice(8);
    let change = |c: Saved, key: &str, tag: Option<Tag>| {
        let Tag::Compound(mut root) = c.root else {
            unreachable!()
        };
        match tag {
            Some(tag) => root.insert(key.into(), tag),
            None => root.remove(&key.into()),
        };
        Saved {
            root: Tag::Compound(root),
            ..c
        }
    };
    let section = |entries: Vec<(&str, Tag)>| Some(Tag::List(vec![Tag::compound(entries)]));
    let one = |name| Tag::compound([("palette", Tag::List(vec![text(name)]))]);
    let mut next = |x| chunk(x, 0, &mut dice);
    let chunks = vec![
        change(next(0), "sections", None),
        change(
            next(1),
            "sections",
            section(vec![("Y", Tag::Byte(0)), ("extra", Tag::Int(1))]),
        ),
        change(
            next(2),
            "sections",
            section(vec![
                ("Y", Tag::Byte(-5)),
                ("SkyLight", Tag::ByteArray(vec![0x3f; 2048])),
            ]),
        ),
        change(
            next(3),
            "sections",
            section(vec![
                ("Y", Tag::Byte(127)),
                ("block_states", one("mod:block")),
            ]),
        ),
        change(next(4), "xPos", Some(Tag::Int(99))),
        change(
            next(5),
            "Heightmaps",
            Some(Tag::compound([("odd", Tag::LongArray(vec![-1; 37]))])),
        ),
        change(next(6), "fluid_ticks", Some(Tag::List(vec![Tag::Int(3)]))),
        Saved {
            position: ChunkPos::new(7, 0),
            root: Tag::compound([("nothing", Tag::Byte(1))]),
        },
    ];
    let packed = encode(&chunks, 8, &[]).unwrap();
    assert_eq!(decode(&packed, &positions(&chunks), 8).unwrap(), chunks);
}

/// Damaged bytes past a checksum give an error or other chunks, never a panic.
#[test]
fn damaged_packs_do_not_panic() {
    let chunks = vec![chunk(0, 0, &mut Dice(9))];
    let packed = encode(&chunks, 8, &[]).unwrap();
    let mut dice = Dice(10);
    for _ in 0..60 {
        let mut bad = packed.clone();
        let at = dice.roll(bad.len().min(900) as u64) as usize;
        bad[at] ^= 1 << dice.roll(8);
        let _ = decode(&bad, &[ChunkPos::new(0, 0)], 8);
    }
}

struct Folder(PathBuf);
impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("horizon-pack-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn record(chunk: &Saved, timestamp: u32) -> ChunkRecord {
    let root = NamedTag {
        name: "".into(),
        tag: chunk.root.clone(),
    };
    ChunkRecord::from_nbt(&root, Compression::Zlib, timestamp, Limits::saved()).unwrap()
}
fn read(path: &Path, at: ChunkPos) -> Option<(Tag, u32)> {
    let record = RegionFile::open(path).unwrap().read(at).unwrap()?;
    Some((record.nbt(Limits::saved()).unwrap().tag, record.timestamp))
}

#[test]
fn a_region_is_packed_changed_packed_again_and_unpacked() {
    let folder = Folder::new("region");
    let path = folder.0.join("r.-1.0.mca");
    let mut dice = Dice(11);
    let mut chunks: Vec<Saved> = (0..12).map(|i| chunk(-1 - i * 2, i, &mut dice)).collect();
    let mut region = RegionFile::open_writable(&path, true).unwrap();
    for (i, c) in chunks.iter().enumerate() {
        region.write(c.position, &record(c, i as u32)).unwrap();
    }
    drop(region);
    let check = |chunks: &[Saved], times: &dyn Fn(usize) -> u32| {
        for (i, c) in chunks.iter().enumerate() {
            assert!(
                read(&path, c.position) == Some((c.root.clone(), times(i))),
                "chunk {i}"
            );
        }
    };
    // The two saved last stay as they are.
    let done = pack_region(&path, 10, &[]).unwrap().unwrap();
    assert!(
        (done.chunks, done.all) == (10, 12) && done.after < done.before,
        "{done:?}"
    );
    check(&chunks, &|i| i as u32);
    assert_eq!(pack_region(&path, 10, &[]).unwrap(), None);

    // Saved again, a packed chunk is an ordinary one; the others do not change.
    let changed = Saved {
        position: chunks[3].position,
        ..chunk(chunks[3].position.x, chunks[3].position.z, &mut dice)
    };
    let mut region = RegionFile::open_writable(&path, false).unwrap();
    region
        .write(changed.position, &record(&changed, 50))
        .unwrap();
    assert!(!region.is_packed(changed.position) && region.is_packed(chunks[4].position));
    assert!(region.clear(chunks[0].position, 51).unwrap());
    drop(region);
    chunks[3] = changed;
    let gone = chunks.remove(0).position;
    let times = |i: usize| if i == 2 { 50 } else { i as u32 + 1 };
    assert_eq!(read(&path, gone), None);
    check(&chunks, &times);

    // What the engine asks of a whole region is known without unpacking it.
    if let Tag::Compound(root) = &mut chunks[5].root {
        root.insert("DataVersion".into(), Tag::Int(3000));
    }
    let mut region = RegionFile::open_writable(&path, false).unwrap();
    region
        .write(chunks[5].position, &record(&chunks[5], 6))
        .unwrap();
    assert_eq!(region.packed_is_old(chunks[5].position), None);
    drop(region);
    let done = pack_region(&path, 100, &[]).unwrap().unwrap();
    let region = RegionFile::open(&path).unwrap();
    for (i, c) in chunks.iter().enumerate() {
        assert_eq!(region.packed_is_old(c.position), Some(i == 5));
    }
    drop(region);
    assert_eq!((done.chunks, done.all), (11, 11));
    check(&chunks, &times);
    let done = unpack_region(&path).unwrap().unwrap();
    assert_eq!(done.chunks, 11);
    let region = RegionFile::open(&path).unwrap();
    assert!(chunks.iter().all(|c| !region.is_packed(c.position)));
    check(&chunks, &times);
    assert_eq!(unpack_region(&path).unwrap(), None);
}

#[test]
fn a_visited_chunk_becomes_ordinary_but_never_replaces_a_newer_save() {
    let folder = Folder::new("visited");
    let path = folder.0.join("r.0.0.mca");
    let mut dice = Dice(13);
    let chunks: Vec<Saved> = (0..6).map(|i| chunk(i, 0, &mut dice)).collect();
    let mut region = RegionFile::open_writable(&path, true).unwrap();
    for c in &chunks {
        region.write(c.position, &record(c, 1)).unwrap();
    }
    drop(region);
    pack_region(&path, 2, &[]).unwrap().unwrap();

    let mut region = RegionFile::open_writable(&path, false).unwrap();
    let (visited, saved) = (chunks[0].position, chunks[1].position);
    let read_visited = region.read(visited).unwrap().unwrap();
    let read_saved = region.read(saved).unwrap().unwrap();
    let newer = Saved {
        position: saved,
        ..chunk(1, 0, &mut dice)
    };
    region.write(saved, &record(&newer, 60)).unwrap();
    region.keep_unpacked(visited, &read_visited, 70).unwrap();
    region.keep_unpacked(saved, &read_saved, 70).unwrap();
    assert!(!region.is_packed(visited) && region.is_packed(chunks[2].position));
    drop(region);
    assert!(read(&path, visited) == Some((chunks[0].root.clone(), 70)));
    assert!(read(&path, saved) == Some((newer.root, 60)));
    for c in &chunks[2..] {
        assert!(read(&path, c.position) == Some((c.root.clone(), 1)));
    }
    // Visited a moment ago: packing leaves it, until it is old enough again.
    assert_eq!(pack_region(&path, 50, &[]).unwrap(), None);
    assert_eq!(pack_region(&path, 100, &[]).unwrap().unwrap().chunks, 6);
}

#[test]
fn a_damaged_pack_is_an_error() {
    let folder = Folder::new("damage");
    let path = folder.0.join("r.0.0.mca");
    let mut dice = Dice(12);
    let chunks: Vec<Saved> = (0..6).map(|i| chunk(i, 0, &mut dice)).collect();
    let mut region = RegionFile::open_writable(&path, true).unwrap();
    chunks
        .iter()
        .for_each(|c| region.write(c.position, &record(c, 1)).unwrap());
    drop(region);
    pack_region(&path, 2, &[]).unwrap().unwrap();
    let good = std::fs::read(&path).unwrap();
    // One bit of a group, and one of the table.
    for (at, table) in [(8192 + 600, false), (8192 + 30, true)] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        let path = folder.0.join(if table { "r.0.1.mca" } else { "r.0.2.mca" });
        std::fs::write(&path, bad).unwrap();
        let read = RegionFile::open(&path)
            .and_then(|mut r| r.read(ChunkPos::new(0, if table { 32 } else { 64 })));
        assert!(read.is_err());
    }
}
