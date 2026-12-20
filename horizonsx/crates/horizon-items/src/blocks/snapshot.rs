//! A disposable snapshot of the decoded block facts and their gameplay projection.
//!
//! The resources stay authoritative: a missing, stale, unreadable or corrupt snapshot, or any failure writing
//! one, falls back to the normal loader (`gameplay-facts.json`, 53 MB, read and parsed in ~0.25 s of every start).
//! The snapshot lives in the game's own cache folder ([`set_dir`]), never beside the shared resources. Its key holds
//! the running program, the source files' sizes and times and every registry state, so another build, other
//! resources or another registry never read it. Shared values are kept shared: every string, class chain and shape
//! is stored once and rebuilt as one `Arc`, as the loader interns them.
use super::{BlockFacts, Fluid, GameplayProjection, RenderShape, Sounds, StateFacts};
use horizon_world::registry::{BlockRegistry, BlockStateId};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::UNIX_EPOCH,
};

const MAGIC: &[u8; 8] = b"HZFACTS\0";
const VERSION: u32 = 1;
const FILE_NAME: &str = "block-facts-v1.bin";
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keep snapshots in `dir` (the game passes `<game folder>/.horizon-cache`). Without it (tests, tools), the loader
/// never reads or writes one.
pub fn set_dir(dir: PathBuf) {
    let _ = DIR.set(dir);
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    strings: Vec<String>,
    chains: Vec<Vec<u32>>,
    shapes: Vec<Vec<[f64; 6]>>,
    states: Vec<State>,
    projections: Vec<Projection>,
    air: u32,
}

#[derive(Serialize, Deserialize)]
struct State {
    name: u32,
    emission: u8,
    dampening: u8,
    flags: u16,
    hardness: f32,
    render_shape: u8,
    friction: f32,
    explosion_resistance: f32,
    item: u32,
    volume: f32,
    pitch: f32,
    sounds: [u32; 5],
    fluid: u8,
    fluid_level: u8,
    sturdy_full: u8,
    classes: u32,
    outline: u32,
    outline_edges: u32,
    map_color: u8,
}

#[derive(Serialize, Deserialize)]
struct Projection {
    flags: u16,
    emission: u64,
    dampening: u64,
    hardness: f64,
    push: u32,
    volume: f64,
    pitch: f64,
    place: u32,
    break_sound: u32,
    fall: u32,
}

pub(super) fn present() -> bool {
    DIR.get().is_some_and(|dir| dir.join(FILE_NAME).is_file())
}

/// The facts from the snapshot, when there is a current one for `root` and `registry`.
pub(super) fn read(root: &Path, registry: &BlockRegistry) -> Option<(BlockFacts, Vec<GameplayProjection>)> {
    let path = DIR.get()?.join(FILE_NAME);
    if std::fs::metadata(&path).ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let key = key(root, registry)?;
    let bytes = std::fs::read(&path).ok()?;
    let body = bytes.strip_prefix(MAGIC.as_slice())?;
    let (version, body) = body.split_first_chunk::<4>()?;
    let (stored, body) = body.split_first_chunk::<8>()?;
    if u32::from_le_bytes(*version) != VERSION || u64::from_le_bytes(*stored) != key {
        return None;
    }
    let snapshot: Snapshot = postcard::from_bytes(body).ok()?;
    rebuild(snapshot, registry)
}

/// Write the snapshot of what the loader decoded, on a thread of its own (a failure leaves none).
pub(super) fn write_later(root: &Path, registry: &BlockRegistry, facts: &BlockFacts, projections: &[GameplayProjection]) {
    let (Some(dir), Some(key)) = (DIR.get(), key(root, registry)) else {
        return;
    };
    let snapshot = flatten(facts, projections);
    let dir = dir.clone();
    let _ = std::thread::Builder::new().name("block facts snapshot".into()).spawn(move || {
        let Ok(body) = postcard::to_allocvec(&snapshot) else {
            return;
        };
        let mut bytes = Vec::with_capacity(body.len() + 20);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&key.to_le_bytes());
        bytes.extend_from_slice(&body);
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        // Written beside it, then renamed: a reader never sees half a file.
        let temp = dir.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
        if std::fs::write(&temp, &bytes).is_ok() && std::fs::rename(&temp, dir.join(FILE_NAME)).is_err() {
            let _ = std::fs::remove_file(&temp);
        }
    });
}

/// The running program, the sources' sizes and times, and every registry state.
fn key(root: &Path, registry: &BlockRegistry) -> Option<u64> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "horizon block facts".hash(&mut hasher);
    VERSION.hash(&mut hasher);
    let exe = std::env::current_exe().ok()?;
    file_identity(&exe, &mut hasher)?;
    for name in ["gameplay-facts.json", "block-behaviours.json", "facts.json"] {
        let path = root.join(name);
        path.hash(&mut hasher);
        file_identity(&path, &mut hasher).or_else(|| Some(false.hash(&mut hasher)))?;
    }
    registry.len().hash(&mut hasher);
    for index in 0..registry.len() {
        let state = registry.state(BlockStateId(index as u32))?;
        state.name.hash(&mut hasher);
        for (k, v) in &state.properties {
            k.hash(&mut hasher);
            v.hash(&mut hasher);
        }
    }
    Some(hasher.finish())
}

fn file_identity(path: &Path, hasher: &mut impl Hasher) -> Option<()> {
    let meta = std::fs::metadata(path).ok()?;
    path.hash(hasher);
    meta.len().hash(hasher);
    meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos().hash(hasher);
    Some(())
}

/// Shared values by address, each stored once.
#[derive(Default)]
struct Tables {
    strings: Vec<String>,
    string_ids: HashMap<String, u32>,
    chains: Vec<Vec<u32>>,
    chain_ids: HashMap<usize, u32>,
    shapes: Vec<Vec<[f64; 6]>>,
    shape_ids: HashMap<usize, u32>,
}
impl Tables {
    fn string(&mut self, s: &str) -> u32 {
        if let Some(id) = self.string_ids.get(s) {
            return *id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(s.to_owned());
        self.string_ids.insert(s.to_owned(), id);
        id
    }
    fn chain(&mut self, chain: &Arc<[Arc<str>]>) -> u32 {
        let address = Arc::as_ptr(chain) as *const () as usize;
        if let Some(id) = self.chain_ids.get(&address) {
            return *id;
        }
        let names = chain.iter().map(|c| self.string(c)).collect();
        let id = self.chains.len() as u32;
        self.chains.push(names);
        self.chain_ids.insert(address, id);
        id
    }
    fn shape(&mut self, shape: &Arc<[[f64; 6]]>) -> u32 {
        let address = Arc::as_ptr(shape) as *const () as usize;
        if let Some(id) = self.shape_ids.get(&address) {
            return *id;
        }
        let id = self.shapes.len() as u32;
        self.shapes.push(shape.to_vec());
        self.shape_ids.insert(address, id);
        id
    }
}

fn flatten(facts: &BlockFacts, projections: &[GameplayProjection]) -> Snapshot {
    let mut t = Tables::default();
    let states = facts
        .states
        .iter()
        .map(|s| State {
            name: t.string(&s.name),
            emission: s.emission,
            dampening: s.dampening,
            flags: [
                s.skylight_down,
                s.shape_occlusion,
                s.can_occlude,
                s.solid_render,
                s.requires_tool,
                s.replaceable,
                s.random_ticks,
                s.block_entity,
                s.full_collision,
                s.fluid_falling,
                s.waterlogged,
                s.random_offset,
                s.outline_offset,
                s.legacy_solid,
            ]
            .iter()
            .enumerate()
            .fold(0, |bits, (i, &on)| bits | (u16::from(on) << i)),
            hardness: s.hardness,
            render_shape: match s.render_shape {
                RenderShape::Model => 0,
                RenderShape::Invisible => 1,
                RenderShape::Animated => 2,
            },
            friction: s.friction,
            explosion_resistance: s.explosion_resistance,
            item: t.string(&s.item),
            volume: s.sounds.volume,
            pitch: s.sounds.pitch,
            sounds: [
                t.string(&s.sounds.break_sound),
                t.string(&s.sounds.step),
                t.string(&s.sounds.place),
                t.string(&s.sounds.hit),
                t.string(&s.sounds.fall),
            ],
            fluid: match s.fluid {
                Fluid::None => 0,
                Fluid::Water => 1,
                Fluid::Lava => 2,
            },
            fluid_level: s.fluid_level,
            sturdy_full: s.sturdy_full,
            classes: t.chain(&s.classes),
            outline: t.shape(&s.outline),
            outline_edges: t.shape(&s.outline_edges),
            map_color: s.map_color,
        })
        .collect();
    let projections = projections
        .iter()
        .map(|p| Projection {
            flags: p.flags,
            emission: p.emission,
            dampening: p.dampening,
            hardness: p.hardness,
            push: t.string(&p.push),
            volume: p.volume,
            pitch: p.pitch,
            place: t.string(&p.place),
            break_sound: t.string(&p.break_sound),
            fall: t.string(&p.fall),
        })
        .collect();
    Snapshot {
        strings: t.strings,
        chains: t.chains,
        shapes: t.shapes,
        states,
        projections,
        air: facts.air.0,
    }
}

fn rebuild(snapshot: Snapshot, registry: &BlockRegistry) -> Option<(BlockFacts, Vec<GameplayProjection>)> {
    if snapshot.states.len() != registry.len() || snapshot.projections.len() != registry.len() {
        return None;
    }
    let strings: Vec<Arc<str>> = snapshot.strings.iter().map(|s| Arc::from(s.as_str())).collect();
    let string = |i: u32| strings.get(i as usize).cloned();
    let chains: Vec<Arc<[Arc<str>]>> = snapshot
        .chains
        .iter()
        .map(|chain| chain.iter().map(|&i| string(i)).collect::<Option<Vec<_>>>().map(Arc::from))
        .collect::<Option<_>>()?;
    let shapes: Vec<Arc<[[f64; 6]]>> = snapshot.shapes.into_iter().map(Arc::from).collect();
    let bit = |flags: u16, i: u32| flags >> i & 1 == 1;
    let mut states = Vec::with_capacity(snapshot.states.len());
    for s in snapshot.states {
        states.push(StateFacts {
            name: string(s.name)?,
            emission: s.emission,
            dampening: s.dampening,
            skylight_down: bit(s.flags, 0),
            shape_occlusion: bit(s.flags, 1),
            can_occlude: bit(s.flags, 2),
            solid_render: bit(s.flags, 3),
            hardness: s.hardness,
            requires_tool: bit(s.flags, 4),
            replaceable: bit(s.flags, 5),
            random_ticks: bit(s.flags, 6),
            block_entity: bit(s.flags, 7),
            render_shape: match s.render_shape {
                0 => RenderShape::Model,
                1 => RenderShape::Invisible,
                2 => RenderShape::Animated,
                _ => return None,
            },
            full_collision: bit(s.flags, 8),
            friction: s.friction,
            explosion_resistance: s.explosion_resistance,
            item: string(s.item)?,
            sounds: Sounds {
                volume: s.volume,
                pitch: s.pitch,
                break_sound: string(s.sounds[0])?,
                step: string(s.sounds[1])?,
                place: string(s.sounds[2])?,
                hit: string(s.sounds[3])?,
                fall: string(s.sounds[4])?,
            },
            fluid: match s.fluid {
                0 => Fluid::None,
                1 => Fluid::Water,
                2 => Fluid::Lava,
                _ => return None,
            },
            fluid_level: s.fluid_level,
            fluid_falling: bit(s.flags, 9),
            waterlogged: bit(s.flags, 10),
            random_offset: bit(s.flags, 11),
            outline_offset: bit(s.flags, 12),
            legacy_solid: bit(s.flags, 13),
            sturdy_full: s.sturdy_full,
            classes: chains.get(s.classes as usize)?.clone(),
            outline: shapes.get(s.outline as usize)?.clone(),
            outline_edges: shapes.get(s.outline_edges as usize)?.clone(),
            map_color: s.map_color,
        });
    }
    let projections = snapshot
        .projections
        .into_iter()
        .map(|p| {
            Some(GameplayProjection {
                flags: p.flags,
                emission: p.emission,
                dampening: p.dampening,
                hardness: p.hardness,
                push: string(p.push)?,
                volume: p.volume,
                pitch: p.pitch,
                place: string(p.place)?,
                break_sound: string(p.break_sound)?,
                fall: string(p.fall)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    if registry.state(BlockStateId(snapshot.air)).is_none() {
        return None;
    }
    Some((BlockFacts { states, air: BlockStateId(snapshot.air) }, projections))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot's facts are the loader's, field for field. Runs with HORIZON_RESOURCES set to the prepared resources.
    #[test]
    fn snapshot_round_trip_matches_the_loader() {
        let Some(root) = std::env::var_os("HORIZON_RESOURCES").map(PathBuf::from) else {
            return;
        };
        let registry = horizon_world::level::data::load_registry(&root).expect("registry");
        let behaviours: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("block-behaviours.json")).unwrap()).unwrap();
        let (facts, projections) = BlockFacts::load_with_callback(&root, &registry, &behaviours, |entries| {
            let mut strings = HashMap::new();
            Ok(entries.iter().map(|entry| GameplayProjection::from_entry(entry, &mut strings)).collect::<Vec<_>>())
        })
        .unwrap();
        let bytes = postcard::to_allocvec(&flatten(&facts, &projections)).unwrap();
        let (back, back_projections) = rebuild(postcard::from_bytes(&bytes).unwrap(), &registry).unwrap();
        assert_eq!(back.air, facts.air);
        assert_eq!(back.states.len(), facts.states.len());
        for (a, b) in facts.states.iter().zip(&back.states) {
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        for (a, b) in projections.iter().zip(&back_projections) {
            assert_eq!(
                (a.flags, a.emission, a.dampening, a.hardness.to_bits(), &*a.push, a.volume.to_bits(), a.pitch.to_bits()),
                (b.flags, b.emission, b.dampening, b.hardness.to_bits(), &*b.push, b.volume.to_bits(), b.pitch.to_bits())
            );
            assert_eq!((&*a.place, &*a.break_sound, &*a.fall), (&*b.place, &*b.break_sound, &*b.fall));
        }
    }
}
