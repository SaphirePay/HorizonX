//! Packing measured on a real world: `world_pack measure DIR SIDE SEEDS THREADS STRIDE`
//! packs every STRIDE-th region file of DIR, unpacks it and compares each chunk tag for tag.
//! `world_pack sample OUT DIR...` writes the text the byte model starts out from.
use horizon_core::position::ChunkPos;
use horizon_world::{
    nbt::{self, Limits, NamedTag, Tag},
    pack::{Saved, decode, encode},
    region::RegionFile,
};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn regions(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    files.retain(|p| p.extension().is_some_and(|e| e == "mca"));
    files.sort();
    Ok(files)
}
fn load(path: &Path) -> Result<Vec<Saved>> {
    let mut region = RegionFile::open(path)?;
    let list: Vec<(ChunkPos, u32)> = region.chunks().collect();
    list.into_iter()
        .map(|(position, _)| {
            let record = region.read(position)?.ok_or("a listed chunk is missing")?;
            Ok(Saved {
                position,
                root: record.nbt(Limits::saved())?.tag,
            })
        })
        .collect()
}
fn sample(out: &str, dirs: &[String]) -> Result<()> {
    let mut kinds: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut rests = Vec::new();
    for dir in dirs {
        for path in regions(Path::new(dir))?.iter().step_by(4) {
            for chunk in load(path)?.into_iter().step_by(7) {
                for section in match chunk.root.get("sections") {
                    Some(Tag::List(l)) => l.as_slice(),
                    _ => &[],
                } {
                    for part in ["biomes", "block_states"] {
                        if let Some(Tag::List(palette)) =
                            section.get(part).and_then(|p| p.get("palette"))
                        {
                            for tag in palette {
                                *kinds
                                    .entry(nbt::write_network(tag, Limits::saved())?)
                                    .or_default() += 1;
                            }
                        }
                    }
                }
                let empty =
                    |key: &str| matches!(chunk.root.get(key), Some(Tag::List(l)) if l.is_empty());
                if empty("block_entities") && rests.len() < 400 {
                    let Tag::Compound(mut root) = chunk.root else {
                        continue;
                    };
                    for key in ["sections", "Heightmaps", "xPos", "zPos"] {
                        root.remove(&key.into());
                    }
                    rests.push(nbt::write_named(
                        &NamedTag {
                            name: "".into(),
                            tag: Tag::Compound(root),
                        },
                        Limits::saved(),
                    )?);
                }
            }
        }
    }
    let mut kinds: Vec<_> = kinds.into_iter().collect();
    kinds.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    kinds.truncate(260);
    kinds.sort();
    let mut bytes: Vec<u8> = kinds
        .into_iter()
        .flat_map(|(k, _)| {
            let mut v = vec![k.len() as u8];
            v.extend(k);
            v
        })
        .collect();
    rests.sort_by_key(Vec::len);
    for i in [rests.len() / 2, rests.len() * 3 / 4] {
        bytes.extend(rests[i].iter().take(1500));
    }
    println!("{} bytes", bytes.len());
    std::fs::write(out, bytes)?;
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "sample" {
        return sample(&args[1], &args[2..]);
    }
    let files = regions(Path::new(&args[1]))?;
    let side: usize = args[2].parse()?;
    let seeds: Vec<i64> = args[3]
        .split(',')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    let stride: usize = args[5].parse()?;
    let next = AtomicUsize::new(0);
    // Files, packed, chunks, seconds to pack, seconds to unpack, slowest group.
    let total = Mutex::new((0u64, 0usize, 0usize, 0f64, 0f64, 0f64));
    std::thread::scope(|scope| {
        for _ in 0..args[4].parse().unwrap_or(1) {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(stride, Ordering::Relaxed)) {
                    let chunks = load(path).unwrap();
                    let mut groups: BTreeMap<(i32, i32), Vec<Saved>> = BTreeMap::new();
                    for c in chunks {
                        groups
                            .entry((
                                c.position.z.div_euclid(side as i32),
                                c.position.x.div_euclid(side as i32),
                            ))
                            .or_default()
                            .push(c);
                    }
                    for group in groups.into_values() {
                        let start = Instant::now();
                        let data = encode(&group, side, &seeds).unwrap();
                        let packed = start.elapsed().as_secs_f64();
                        let positions: Vec<ChunkPos> = group.iter().map(|c| c.position).collect();
                        let start = Instant::now();
                        let back = decode(&data, &positions, side).unwrap();
                        let unpacked = start.elapsed().as_secs_f64();
                        assert!(back == group, "{}: not the same back", path.display());
                        let mut t = total.lock().unwrap();
                        t.1 += data.len();
                        t.2 += group.len();
                        t.3 += packed;
                        t.4 += unpacked;
                        t.5 = t.5.max(unpacked);
                    }
                    total.lock().unwrap().0 += std::fs::metadata(path).unwrap().len();
                }
            });
        }
    });
    let t = total.into_inner()?;
    let mb = |b: f64| b / 1_048_576.;
    println!(
        "{} side {side}: {} chunks, {:.2} MB -> {:.2} MB ({:.2}x, {:.0} bytes a chunk); pack {:.2} ms, unpack {:.2} ms a chunk, slowest group {:.0} ms",
        args[1].rsplit(['/', '\\']).nth(1).unwrap_or(""),
        t.2,
        mb(t.0 as f64),
        mb(t.1 as f64),
        t.0 as f64 / t.1 as f64,
        t.1 as f64 / t.2 as f64,
        t.3 * 1e3 / t.2 as f64,
        t.4 * 1e3 / t.2 as f64,
        t.5 * 1e3
    );
    Ok(())
}
