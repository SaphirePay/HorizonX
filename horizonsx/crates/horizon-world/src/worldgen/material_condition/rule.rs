//! Compiled material rule composition, sharing the condition worker's context.
use super::{
    Compiled, Context, Facts, MaterialCondition, MaterialConditions, MaterialSurfaceQueries,
    density::MaterialDensitySources,
};
use crate::{registry::BlockStateId, worldgen::DecodeError};
use horizon_core::{
    density::DensitySampler,
    position::BlockPos,
    random::{PositionalRandom, RandomSource},
};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum MaterialRule {
    Block(BlockStateId),
    Reference(Arc<MaterialRule>),
    /// Density roots must be compiled for the same world and sampler context.
    OreVein {
        ore: BlockStateId,
        raw_ore: BlockStateId,
        filler: BlockStateId,
        raw_ore_chance: f32,
        density: Arc<dyn DensitySampler>,
        richness: Arc<dyn DensitySampler>,
        filler_gap: Arc<dyn DensitySampler>,
    },
    Sequence(Vec<MaterialRule>),
    Condition {
        if_true: MaterialCondition,
        then_run: Box<MaterialRule>,
    },
    /// Vanilla calls this rule "bandlands"; it queries terracotta bands.
    Bandlands,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterialRuleError {
    UnknownRule,
    UnknownCondition,
    MissingBiomeProvider,
    BiomeQueryFailed,
    MissingBiome,
    CachedConditionUnavailable,
    MissingBandProvider,
    MissingDensityProvider,
    Density(horizon_core::density::SampleError),
    InvalidBandIndex,
}
impl std::fmt::Display for MaterialRuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::Density(error) = self {
            return error.fmt(f);
        }
        f.write_str(match self {
            Self::Density(_) => unreachable!(),
            Self::MissingDensityProvider => "missing material density provider",
            Self::UnknownRule => "unknown material rule",
            Self::UnknownCondition => "unknown material condition",
            Self::MissingBiomeProvider => "missing material biome provider",
            Self::BiomeQueryFailed => "material biome lookup failed",
            Self::MissingBiome => "material position has no biome",
            Self::CachedConditionUnavailable => "condition was updated without a cached result",
            Self::MissingBandProvider => "missing material band provider",
            Self::InvalidBandIndex => "negative material band index",
        })
    }
}
impl std::error::Error for MaterialRuleError {}
impl From<horizon_core::density::SampleError> for MaterialRuleError {
    fn from(error: horizon_core::density::SampleError) -> Self {
        Self::Density(error)
    }
}

pub(super) enum CompiledRule<R: RandomSource> {
    Empty,
    Block(BlockStateId),
    OreVein {
        blocks: [BlockStateId; 3],
        raw_ore_chance: f32,
        densities: [usize; 3],
        random: R::Positional,
    },
    Sequence(Vec<Self>),
    Condition {
        condition: Compiled<R>,
        rule: Box<Self>,
    },
    Bandlands,
}
impl<R: RandomSource> CompiledRule<R> {
    fn compile<S: MaterialSurfaceQueries>(
        rule: MaterialRule,
        root: &R::Positional,
        context: &mut Context<S>,
        depth: usize,
        nodes: &mut usize,
    ) -> Result<Self, DecodeError> {
        *nodes += 1;
        if depth >= 256 || *nodes > 65536 {
            return Err(DecodeError::Field("material rule size"));
        }
        Ok(match rule {
            MaterialRule::Block(block) => Self::Block(block),
            MaterialRule::Reference(value) => {
                return Self::compile((*value).clone(), root, context, depth + 1, nodes);
            }
            MaterialRule::OreVein {
                ore,
                raw_ore,
                filler,
                raw_ore_chance,
                density,
                richness,
                filler_gap,
            } => {
                let density = context.surface.bind_vein(density, true)?;
                let richness = context.surface.bind_vein(richness, false)?;
                let gap = context.surface.bind_density(filler_gap, false)?;
                let random = root.from_hash_of("minecraft:ore").fork_positional();
                Self::OreVein {
                    blocks: [ore, raw_ore, filler],
                    raw_ore_chance,
                    densities: [density, richness, gap],
                    random,
                }
            }
            MaterialRule::Bandlands => Self::Bandlands,
            MaterialRule::Condition { if_true, then_run } => {
                // Compile the predicate before the nested rule, regardless of
                // whether the predicate will match any subsequent position.
                let condition = Compiled::compile(if_true, root, context, depth + 1)?;
                let rule = Box::new(Self::compile(*then_run, root, context, depth + 1, nodes)?);
                // Compile both sides first: binding and errors must retain their order.
                match condition.constant_result() {
                    Some(false) => Self::Empty,
                    Some(true) => *rule,
                    None => Self::Condition { condition, rule },
                }
            }
            MaterialRule::Sequence(mut children) => {
                if children.len() == 1 {
                    return Self::compile(children.pop().unwrap(), root, context, depth + 1, nodes);
                }
                let mut result = Vec::with_capacity(children.len());
                for child in children {
                    let child = Self::compile(child, root, context, depth + 1, nodes)?;
                    if !matches!(child, Self::Empty) {
                        result.push(child);
                    }
                }
                match result.len() {
                    0 => Self::Empty,
                    1 => result.pop().unwrap(),
                    _ => Self::Sequence(result),
                }
            }
        })
    }
    fn apply<S: MaterialSurfaceQueries>(
        &mut self,
        position: BlockPos,
        context: &mut Context<S>,
    ) -> Result<Option<BlockStateId>, MaterialRuleError> {
        match self {
            Self::Empty => Ok(None),
            Self::Block(block) => Ok(Some(*block)),
            Self::OreVein {
                blocks,
                raw_ore_chance,
                densities,
                random,
            } => {
                // Densities use the context; randomness uses application coordinates.
                let density = context.surface.density(densities[0], context.position)?;
                if density <= 0.0 {
                    return Ok(None);
                }
                let mut random = random.at(position);
                if random.next_float() > density {
                    return Ok(None);
                }
                let richness = context.surface.density(densities[1], context.position)?;
                if random.next_float() < richness
                    && context.surface.density(densities[2], context.position)? < 0.0
                {
                    Ok(Some(if random.next_float() < *raw_ore_chance {
                        blocks[1]
                    } else {
                        blocks[0]
                    }))
                } else {
                    Ok(Some(blocks[2]))
                }
            }
            Self::Bandlands => context.surface.band(position).map(Some),
            Self::Condition { condition, rule } => {
                if condition.test(context)? {
                    rule.apply(position, context)
                } else {
                    Ok(None)
                }
            }
            Self::Sequence(children) => {
                for child in children {
                    if let Some(block) = child.apply(position, context)? {
                        return Ok(Some(block));
                    }
                }
                Ok(None)
            }
        }
    }
}
impl<R: RandomSource> CompiledRule<R>
where
    R::Positional: Clone,
{
    /// This rule where `facts` hold: conditions they decide are folded away,
    /// with what can no longer produce a block, and a sequence stops at its
    /// first child that always produces one. For every position the facts
    /// cover it gives the block the whole rule gives.
    fn specialize(&self, facts: Facts, veins: bool) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::Block(block) => Self::Block(*block),
            Self::Bandlands => Self::Bandlands,
            Self::OreVein { .. } if !veins => Self::Empty,
            Self::OreVein {
                blocks,
                raw_ore_chance,
                densities,
                random,
            } => Self::OreVein {
                blocks: *blocks,
                raw_ore_chance: *raw_ore_chance,
                densities: *densities,
                random: random.clone(),
            },
            Self::Condition { condition, rule } => match condition.decided(facts) {
                Some(false) => Self::Empty,
                Some(true) => rule.specialize(facts, veins),
                None => match rule.specialize(facts, true) {
                    Self::Empty => Self::Empty,
                    rule => Self::Condition {
                        condition: condition.clone(),
                        rule: Box::new(rule),
                    },
                },
            },
            Self::Sequence(children) => {
                let mut result = Vec::new();
                for child in children {
                    let child = child.specialize(facts, veins);
                    if matches!(child, Self::Empty) {
                        continue;
                    }
                    let last = child.always_produces();
                    result.push(child);
                    if last {
                        break;
                    }
                }
                match result.len() {
                    0 => Self::Empty,
                    1 => result.pop().unwrap(),
                    _ => Self::Sequence(result),
                }
            }
        }
    }
    /// The ore densities that gate this rule, and what it gives past them, when
    /// it is made only of ore veins, empty rules and blocks: where each gate
    /// density is at most 0 at a block, every vein gives `None` at its first
    /// test, with no draw and nothing else read, so the rule gives its first
    /// block after them (`Some(Some(block))`), or `None` (`Some(None)`).
    /// Other rules have no gate (`None`).
    fn ore_gate(&self, out: &mut Vec<usize>) -> Option<Option<BlockStateId>> {
        match self {
            Self::Empty => Some(None),
            Self::Block(block) => Some(Some(*block)),
            Self::OreVein { densities, .. } => {
                if !out.contains(&densities[0]) {
                    out.push(densities[0]);
                }
                Some(None)
            }
            Self::Sequence(children) => {
                for child in children {
                    if let Some(block) = child.ore_gate(out)? {
                        return Some(Some(block));
                    }
                }
                Some(None)
            }
            Self::Bandlands | Self::Condition { .. } => None,
        }
    }
    /// Whether applying this rule never gives `None` (only an error).
    fn always_produces(&self) -> bool {
        match self {
            Self::Block(_) | Self::Bandlands => true,
            Self::Sequence(children) => children.iter().any(Self::always_produces),
            Self::Empty | Self::OreVein { .. } | Self::Condition { .. } => false,
        }
    }
    fn inputs(&self, gradients: &mut Vec<(i32, i32)>, surface: &mut bool, ores: &mut Vec<usize>) {
        match self {
            Self::Condition { condition, rule } => {
                condition.inputs(gradients, surface);
                rule.inputs(gradients, surface, ores);
            }
            Self::Sequence(children) => {
                for child in children {
                    child.inputs(gradients, surface, ores);
                }
            }
            Self::OreVein { densities, .. } => ores.push(densities[0]),
            _ => {}
        }
    }
}
/// A rule specialised (`CompiledRule::specialize`) for each band of y between
/// its vertical gradients' bounds, and below and at or above the preliminary
/// surface when the rule asks for it: most blocks of a column, deep stone,
/// then evaluate only the few rules that can apply there.
pub struct SurfaceVariants {
    /// The first y of each band after the first, ascending.
    starts: Vec<i32>,
    /// The rule index per band (two per band, below then above the surface,
    /// when `surface`).
    rules: Vec<usize>,
    /// Each variant's ore gate (`CompiledRule::ore_gate`), beside `rules`.
    gates: Vec<Option<OreGate>>,
    pub surface: bool,
    /// The same rules without ore tests, for columns where no vein can start.
    without_veins: Option<(Vec<usize>, Box<Self>)>,
}
/// A variant rule made only of ore veins and blocks (`CompiledRule::ore_gate`):
/// where every density of `densities` is at most 0 at a block, the rule gives
/// `then` there.
pub struct OreGate {
    pub densities: Box<[usize]>,
    pub then: Option<BlockStateId>,
}
/// The variant a block's rule is (`SurfaceVariants::slot_info`).
pub struct VariantSlot<'a> {
    pub rule: usize,
    pub gate: Option<&'a OreGate>,
    /// The lowest y of the variant's band: below it another variant applies.
    pub band_low: i32,
}
impl SurfaceVariants {
    /// The rule for a block at `y`, `above` the preliminary surface (ignored
    /// unless `surface`).
    #[inline]
    pub fn rule(&self, y: i32, above: bool) -> usize {
        self.rules[self.slot(y, above).0]
    }
    /// The rule for a block at `y` (as `rule`), its ore gate, and how far down
    /// the same variant applies to blocks just as far above the surface.
    #[inline]
    pub fn slot_info(&self, y: i32, above: bool) -> VariantSlot<'_> {
        let (slot, band) = self.slot(y, above);
        VariantSlot {
            rule: self.rules[slot],
            gate: self.gates[slot].as_ref(),
            band_low: if band == 0 {
                i32::MIN
            } else {
                self.starts[band - 1]
            },
        }
    }
    #[inline]
    fn slot(&self, y: i32, above: bool) -> (usize, usize) {
        let band = self.starts.partition_point(|&start| start <= y);
        if self.surface {
            (band * 2 + usize::from(above), band)
        } else {
            (band, band)
        }
    }
}
impl<R: RandomSource, S: MaterialSurfaceQueries> MaterialConditions<R, S>
where
    R::Positional: Clone,
{
    /// Add the specialised variants of rule `index` (`SurfaceVariants`).
    pub fn surface_variants(&mut self, index: usize) -> Result<SurfaceVariants, MaterialRuleError> {
        let rule = self
            .rules
            .get(index)
            .ok_or(MaterialRuleError::UnknownRule)?;
        let (mut gradients, mut surface) = (Vec::new(), false);
        let mut ores = Vec::new();
        rule.inputs(&mut gradients, &mut surface, &mut ores);
        // A gradient is true at and below `low`, random between, false at
        // and above `high`: it is decided within each band these bound.
        let mut starts: Vec<i32> = gradients
            .iter()
            .flat_map(|&(low, high)| [low.saturating_add(1), high])
            .collect();
        starts.sort_unstable();
        starts.dedup();
        let without_veins = (!ores.is_empty()).then(|| {
            let plain = self.add_variants(index, starts.clone(), surface, false);
            (ores, Box::new(plain))
        });
        let mut full = self.add_variants(index, starts, surface, true);
        full.without_veins = without_veins;
        Ok(full)
    }

    /// Densities are evaluated in the usual order when the rule is bound.
    /// A column may only skip an ore test if every position it could read
    /// is in that buffer and would return immediately, before any RNG draw.
    pub(crate) fn column_variants<'a>(
        &self,
        variants: &'a SurfaceVariants,
        x: i32,
        z: i32,
        lo: i32,
        hi: i32,
    ) -> &'a SurfaceVariants {
        if let Some((ores, plain)) = &variants.without_veins
            && ores.iter().all(|&ore| {
                if self.context.surface.never_positive(ore, x, z, lo, hi) {
                    return true;
                }
                let Some((values, first)) = self.context.surface.density_column(ore, x, z) else {
                    return false;
                };
                if lo < first || hi < lo || hi >= first.saturating_add(values.len() as i32) {
                    return false;
                }
                values[(lo - first) as usize..=(hi - first) as usize]
                    .iter()
                    .fold(true, |ok, &v| ok & (v <= 0.0))
            })
        {
            plain
        } else {
            variants
        }
    }

    fn add_variants(
        &mut self,
        index: usize,
        starts: Vec<i32>,
        surface: bool,
        veins: bool,
    ) -> SurfaceVariants {
        let mut variants = Vec::new();
        for band in 0..=starts.len() {
            let low = if band == 0 {
                i32::MIN
            } else {
                starts[band - 1]
            };
            let high = starts.get(band).map_or(i32::MAX, |&next| next - 1);
            let sides: &[Option<bool>] = if surface {
                &[Some(false), Some(true)]
            } else {
                &[None]
            };
            for &above_surface in sides {
                let facts = Facts {
                    low,
                    high,
                    above_surface,
                };
                variants.push(self.rules[index].specialize(facts, veins));
            }
        }
        let gates = variants
            .iter()
            .map(|variant| {
                let mut densities = Vec::new();
                variant.ore_gate(&mut densities).map(|then| OreGate {
                    densities: densities.into_boxed_slice(),
                    then,
                })
            })
            .collect();
        let first = self.rules.len();
        self.rules.extend(variants);
        SurfaceVariants {
            starts,
            rules: (first..self.rules.len()).collect(),
            gates,
            surface,
            without_veins: None,
        }
    }
}
impl<R: RandomSource, T: MaterialSurfaceQueries> MaterialConditions<R, MaterialDensitySources<T>> {
    /// Re-target the per-cell density bindings for a reused worker.
    pub fn retarget_surface_densities(&mut self, position: [i32; 3]) -> Result<(), DecodeError> {
        self.context.surface.retarget(position)
    }
}
impl<R: RandomSource, S: MaterialSurfaceQueries> MaterialConditions<R, S> {
    /// Compile all children in order, even after an unconditional block rule.
    /// Failed compilation never adds a partial rule to this worker.
    pub fn add_rule(&mut self, rule: MaterialRule) -> Result<usize, DecodeError> {
        if self.rules.len() >= 8192 {
            return Err(DecodeError::Field("material rule count"));
        }
        let compiled = CompiledRule::compile(rule, &self.root, &mut self.context, 0, &mut 0)?;
        let index = self.rules.len();
        self.rules.push(compiled);
        Ok(index)
    }
    /// Whether an ore gate holds at each block of the column at `x`, `z` from
    /// `top` down, `mask[i]` for `top - i`: every gate density is at most 0
    /// there, as the veins' first test reads it (a NaN proves nothing). False,
    /// with `mask` unspecified, where a density isn't prefilled over the run.
    pub fn gate_mask(&self, gate: &[usize], x: i32, z: i32, top: i32, mask: &mut [bool]) -> bool {
        mask.fill(true);
        let low = top.wrapping_sub(mask.len() as i32).wrapping_add(1);
        for &density in gate {
            if self.context.surface.never_positive(density, x, z, low, top) {
                continue;
            }
            let Some((values, first)) = self.context.surface.density_column(density, x, z) else {
                return false;
            };
            if low < first || top >= first.saturating_add(values.len() as i32) {
                return false;
            }
            let base = (top - first) as usize;
            for (i, holds) in mask.iter_mut().enumerate() {
                *holds &= values[base - i] <= 0.0;
            }
        }
        true
    }
    /// Predicates read the worker's updated context. Position arguments are
    /// forwarded to block-producing rules independently, as in vanilla.
    pub fn try_apply(
        &mut self,
        index: usize,
        position: BlockPos,
    ) -> Result<Option<BlockStateId>, MaterialRuleError> {
        self.rules
            .get_mut(index)
            .ok_or(MaterialRuleError::UnknownRule)?
            .apply(position, &mut self.context)
    }
}
