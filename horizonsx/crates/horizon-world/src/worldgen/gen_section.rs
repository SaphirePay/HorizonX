//! A chunk section's blocks while the chunk is generated: one state, or every
//! state of its 4096 blocks side by side, read and written by index with no
//! palette to look up or grow (Calcite keeps a generating chunk's blocks the
//! same way, a palette made only once it's done). A section stays one state,
//! a few bytes, until a block in it is set to another; then it holds two bytes
//! a block (four where the registry has more states than fit in two).
use crate::{
    chunk::BlockSection,
    nbt::Tag,
    registry::{BlockRegistry, BlockStateId},
};
use horizon_core::paletted::{PalettedContainer, Strategy, ceil_log2};
use std::io;

enum Store {
    Uniform(BlockStateId),
    Narrow(Box<[u16; 4096]>),
    Wide(Box<[u32; 4096]>),
    /// A partially generated neighbour held at the edge of a stationary
    /// view. Only used after the generation workers have become idle.
    Packed(Box<PalettedContainer>),
}

pub struct GenSection<'r> {
    store: Store,
    registry: &'r BlockRegistry,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

impl<'r> GenSection<'r> {
    pub fn uniform(state: BlockStateId, registry: &'r BlockRegistry) -> io::Result<Self> {
        if registry.state(state).is_none() {
            return Err(invalid("state ID outside registry"));
        }
        Ok(Self {
            store: Store::Uniform(state),
            registry,
        })
    }
    /// The heap bytes it holds (memory reports).
    pub fn heap_bytes(&self) -> usize {
        match self.store {
            Store::Uniform(_) => 0,
            Store::Narrow(_) => 4096 * 2,
            Store::Wide(_) => 4096 * 4,
            Store::Packed(ref p) => std::mem::size_of::<PalettedContainer>() + p.heap_bytes(),
        }
    }
    pub fn get(&self, index: usize) -> io::Result<BlockStateId> {
        if index >= 4096 {
            return Err(invalid("section index out of bounds"));
        }
        Ok(self.state(index))
    }
    /// The state at `index`, which must be below 4096 (a `local_index`).
    #[inline]
    pub fn state(&self, index: usize) -> BlockStateId {
        match &self.store {
            Store::Uniform(state) => *state,
            Store::Narrow(values) => BlockStateId(u32::from(values[index & 4095])),
            Store::Wide(values) => BlockStateId(values[index & 4095]),
            Store::Packed(values) => BlockStateId(values.get(index & 4095)),
        }
    }
    /// The `count` states from `index` up, one block (256 indices) apart, added to `out`.
    pub fn column(&self, index: usize, count: usize, out: &mut Vec<BlockStateId>) {
        match &self.store {
            Store::Uniform(state) => out.resize(out.len() + count, *state),
            Store::Narrow(values) => out.extend(
                values[index & 4095..]
                    .iter()
                    .step_by(256)
                    .take(count)
                    .map(|&value| BlockStateId(u32::from(value))),
            ),
            _ => out.extend((0..count).map(|i| self.state(index + i * 256))),
        }
    }
    /// Every state in index order.
    pub fn fill_states(&self, out: &mut [u32; 4096]) {
        match &self.store {
            Store::Uniform(state) => out.fill(state.0),
            Store::Narrow(values) => {
                for (out, value) in out.iter_mut().zip(values.iter()) {
                    *out = u32::from(*value);
                }
            }
            Store::Wide(values) => out.copy_from_slice(&values[..]),
            Store::Packed(values) => values.unpack(&mut out[..]),
        }
    }
    /// Keep the exact block states rather than generating the border again.
    /// Decoration may have already written into a neighbouring section.
    pub(super) fn compact(&mut self) {
        if matches!(self.store, Store::Uniform(_) | Store::Packed(_)) {
            return;
        }
        let mut values = [0u32; 4096];
        self.fill_states(&mut values);
        let strategy = Strategy::blocks(ceil_log2(self.registry.len()));
        let palette = PalettedContainer::from_values(strategy, &values);
        if let Some(state) = palette.uniform() {
            self.store = Store::Uniform(BlockStateId(state));
            return;
        }
        let packed = palette.frozen().unwrap_or(palette);
        if std::mem::size_of::<PalettedContainer>() + packed.heap_bytes() < self.heap_bytes() {
            self.store = Store::Packed(Box::new(packed));
        }
    }

    /// Holds each block's state, for a write of `state` to differ from the rest.
    fn spread(&mut self, state: BlockStateId) {
        if let Store::Packed(packed) = &self.store {
            let mut values = Box::new([0u32; 4096]);
            packed.unpack(&mut values[..]);
            self.store = if self.registry.len() <= usize::from(u16::MAX) + 1 {
                Store::Narrow(Box::new(std::array::from_fn(|i| values[i] as u16)))
            } else {
                Store::Wide(values)
            };
            return;
        }
        let Store::Uniform(fill) = self.store else {
            if let Store::Narrow(values) = &self.store
                && state.0 > u32::from(u16::MAX)
            {
                let wide: Vec<u32> = values.iter().map(|v| u32::from(*v)).collect();
                self.store = Store::Wide(wide.into_boxed_slice().try_into().unwrap());
            }
            return;
        };
        self.store = if self.registry.len() <= usize::from(u16::MAX) + 1 {
            Store::Narrow(Box::new([fill.0 as u16; 4096]))
        } else {
            Store::Wide(Box::new([fill.0; 4096]))
        };
    }
    pub fn set(&mut self, index: usize, state: BlockStateId) -> io::Result<BlockStateId> {
        if index >= 4096 {
            return Err(invalid("section index out of bounds"));
        }
        if state.0 as usize >= self.registry.len() {
            return Err(invalid("state ID outside registry"));
        }
        let old = self.state(index);
        if old == state {
            return Ok(old);
        }
        self.spread(state);
        match &mut self.store {
            Store::Uniform(_) | Store::Packed(_) => unreachable!("spread before a differing write"),
            Store::Narrow(values) => values[index] = state.0 as u16,
            Store::Wide(values) => values[index] = state.0,
        }
        Ok(old)
    }
    /// Write `len` consecutive values at (`x`, `y_start..y_start+len`, `z`) with
    /// `state`, all inside this section, as `len` calls to `set` from the top
    /// down; returns how many blocks went from `air` to another state (0 when `state` is air), what
    /// the section's non-air count grows by.
    pub fn fill_run(
        &mut self,
        x: i32,
        y_start: i32,
        z: i32,
        len: i32,
        state: BlockStateId,
        air: BlockStateId,
    ) -> io::Result<u16> {
        if !(0..16).contains(&x)
            || !(0..16).contains(&z)
            || len <= 0
            || y_start < 0
            || y_start + len > 16
        {
            return Err(invalid("section fill outside its bounds"));
        }
        if state.0 as usize >= self.registry.len() {
            return Err(invalid("state ID outside registry"));
        }
        let index = |y: i32| ((y as usize) << 8) | ((z as usize) << 4) | x as usize;
        if let Store::Uniform(fill) = self.store
            && fill == state
        {
            return Ok(0);
        }
        self.spread(state);
        let mut added = 0u16;
        match &mut self.store {
            Store::Uniform(_) | Store::Packed(_) => unreachable!("spread before a differing write"),
            Store::Narrow(values) => {
                for y in y_start..y_start + len {
                    let slot = &mut values[index(y)];
                    added += u16::from(u32::from(*slot) == air.0 && state != air);
                    *slot = state.0 as u16;
                }
            }
            Store::Wide(values) => {
                for y in y_start..y_start + len {
                    let slot = &mut values[index(y)];
                    added += u16::from(*slot == air.0 && state != air);
                    *slot = state.0;
                }
            }
        }
        Ok(added)
    }
    /// The section as a paletted section: its states in the order they first
    /// come in, packed as `BlockSection::compact` packs them.
    pub fn to_block_section(&self) -> io::Result<BlockSection<'r>> {
        let mut section = BlockSection::uniform(self.state(0), self.registry)?;
        if !matches!(self.store, Store::Uniform(_)) {
            for index in 1..4096 {
                let state = self.state(index);
                if state != self.state(0) {
                    section.set(index, state)?;
                }
            }
            section.compact()?;
        }
        Ok(section)
    }
    pub fn to_nbt(&self) -> io::Result<Tag> {
        self.to_block_section()?.to_nbt()
    }
}
