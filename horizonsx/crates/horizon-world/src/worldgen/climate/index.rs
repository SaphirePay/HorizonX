//! Immutable climate search tree with an explicit per-worker previous result.
use super::{TargetPoint, quantize};
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parameter {
    pub min: i64,
    pub max: i64,
}
impl Parameter {
    /// The record constructor does not validate endpoint order.
    pub const fn new(min: i64, max: i64) -> Self {
        Self { min, max }
    }
    pub fn point(value: f32) -> Self {
        let value = quantize(value);
        Self::new(value, value)
    }
    pub fn span(min: f32, max: f32) -> Result<Self, IndexError> {
        if min > max {
            return Err(IndexError::InvertedSpan);
        }
        Ok(Self::new(quantize(min), quantize(max)))
    }
    pub fn distance(self, value: i64) -> i64 {
        let above = value.wrapping_sub(self.max);
        if above > 0 {
            above
        } else {
            self.min.wrapping_sub(value).max(0)
        }
    }
    fn union(self, other: Self) -> Self {
        Self::new(self.min.min(other.min), self.max.max(other.max))
    }
    fn center(self) -> i64 {
        self.min.wrapping_add(self.max) / 2
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParameterPoint {
    /// Temperature, humidity, continentalness, erosion, depth, weirdness.
    pub coordinates: [Parameter; 6],
    pub offset: i64,
}
impl ParameterPoint {
    pub fn fitness(self, target: TargetPoint) -> i64 {
        self.coordinates.iter().zip(target.parameters()).fold(
            self.offset.wrapping_mul(self.offset),
            |sum, (parameter, value)| {
                let distance = parameter.distance(value);
                sum.wrapping_add(distance.wrapping_mul(distance))
            },
        )
    }
    pub fn parameter_space(self) -> [Parameter; 7] {
        std::array::from_fn(|i| {
            if i < 6 {
                self.coordinates[i]
            } else {
                Parameter::new(self.offset, self.offset)
            }
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexError {
    Empty,
    TooManyEntries,
    InvalidBranching,
    InvertedSpan,
    NoSplit,
    NoResult,
}
impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "climate search requires at least one entry",
            Self::TooManyEntries => "climate search is limited to 65536 entries",
            Self::InvalidBranching => "climate branching must be in 2..=32",
            Self::InvertedSpan => "climate interval endpoints are inverted",
            Self::NoSplit => "climate tree could not select a split",
            Self::NoResult => "climate search found no result",
        })
    }
}
impl std::error::Error for IndexError {}

#[derive(Debug)]
enum Children {
    Leaf(usize),
    Branch(Vec<usize>),
}
#[derive(Debug)]
struct Node {
    space: [Parameter; 7],
    children: Children,
}
fn distance(space: &[Parameter; 7], values: &[i64; 7]) -> i64 {
    space
        .iter()
        .zip(values)
        .fold(0i64, |sum, (parameter, value)| {
            let distance = parameter.distance(*value);
            sum.wrapping_add(distance.wrapping_mul(distance))
        })
}
fn compare_space(a: &[Parameter; 7], b: &[Parameter; 7], axis: usize, absolute: bool) -> Ordering {
    for i in 0..7 {
        let coordinate = (axis + i) % 7;
        let key = |p: Parameter| {
            if absolute {
                p.center().wrapping_abs()
            } else {
                p.center()
            }
        };
        let result = key(a[coordinate]).cmp(&key(b[coordinate]));
        if result != Ordering::Equal {
            return result;
        }
    }
    Ordering::Equal
}
#[derive(Debug)]
struct Bucket {
    space: [Parameter; 7],
    children: Vec<usize>,
}
fn space(nodes: &[Node], children: &[usize]) -> [Parameter; 7] {
    let mut space = nodes[children[0]].space;
    for child in &children[1..] {
        for (parameter, other) in space.iter_mut().zip(nodes[*child].space) {
            *parameter = parameter.union(other);
        }
    }
    space
}
fn build(
    nodes: &mut Vec<Node>,
    mut children: Vec<usize>,
    branching: usize,
) -> Result<usize, IndexError> {
    if children.len() == 1 {
        return Ok(children[0]);
    }
    if children.len() <= branching {
        // Stable sorting matters when centers and total center distance tie.
        children.sort_by_key(|id| {
            nodes[*id]
                .space
                .iter()
                .fold(0i64, |sum, p| sum.wrapping_add(p.center().wrapping_abs()))
        });
    } else {
        // For this bounded domain this is the same bucket size as vanilla's
        // pow(branching,floor(log(length-0.01)/log(branching))). Integer powers
        // avoid depending on platform double logarithms during construction.
        let mut bucket_size = 1;
        while bucket_size * branching < children.len() {
            bucket_size *= branching;
        }
        let mut best_cost = i64::MAX;
        let mut best = None;
        for axis in 0..7 {
            children.sort_by(|a, b| compare_space(&nodes[*a].space, &nodes[*b].space, axis, false));
            let buckets: Vec<_> = children
                .chunks(bucket_size)
                .map(|children| Bucket {
                    space: space(nodes, children),
                    children: children.to_vec(),
                })
                .collect();
            let cost = buckets.iter().fold(0i64, |sum, bucket| {
                bucket.space.iter().fold(sum, |sum, p| {
                    sum.wrapping_add(p.max.wrapping_sub(p.min).wrapping_abs())
                })
            });
            if best_cost > cost {
                best_cost = cost;
                best = Some((axis, buckets));
            }
        }
        let (axis, mut buckets) = best.ok_or(IndexError::NoSplit)?;
        buckets.sort_by(|a, b| compare_space(&a.space, &b.space, axis, true));
        children = buckets
            .into_iter()
            .map(|bucket| build(nodes, bucket.children, branching))
            .collect::<Result<_, _>>()?;
    }
    let space = space(nodes, &children);
    let id = nodes.len();
    nodes.push(Node {
        space,
        children: Children::Branch(children),
    });
    Ok(id)
}

/// The index is immutable and can be shared; each searcher owns its cache.
/// Entry count and branching are explicit limits of this bounded Rust API.
#[derive(Debug)]
pub struct ClimateIndex<T> {
    entries: Vec<(ParameterPoint, T)>,
    /// The built tree renumbered breadth first, root at 0, so each branch's
    /// children are one contiguous run and a search walks memory in order.
    spaces: Vec<[Parameter; 7]>,
    /// Per node: its first child and child count, or its entry and 0 for a leaf.
    links: Vec<(u32, u32)>,
    /// This index among every one built in the process (a worker's memo's key).
    id: u64,
}
impl<T> ClimateIndex<T> {
    pub fn new(entries: Vec<(ParameterPoint, T)>) -> Result<Self, IndexError> {
        Self::with_branching(entries, 19)
    }
    pub fn with_branching(
        entries: Vec<(ParameterPoint, T)>,
        branching: usize,
    ) -> Result<Self, IndexError> {
        if entries.is_empty() {
            return Err(IndexError::Empty);
        }
        if entries.len() > 65536 {
            return Err(IndexError::TooManyEntries);
        }
        if !(2..=32).contains(&branching) {
            return Err(IndexError::InvalidBranching);
        }
        let mut nodes: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(id, (point, _))| Node {
                space: point.parameter_space(),
                children: Children::Leaf(id),
            })
            .collect();
        let children = (0..nodes.len()).collect();
        let root = build(&mut nodes, children, branching)?;
        let mut order = vec![root];
        let mut links = Vec::with_capacity(nodes.len());
        let mut next = 0;
        while next < order.len() {
            let node = &nodes[order[next]];
            next += 1;
            links.push(match &node.children {
                Children::Leaf(entry) => (*entry as u32, 0),
                Children::Branch(children) => {
                    let first = order.len() as u32;
                    order.extend_from_slice(children);
                    (first, children.len() as u32)
                }
            });
        }
        static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Ok(Self {
            entries,
            spaces: order.iter().map(|id| nodes[*id].space).collect(),
            links,
            id: IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        })
    }
    pub fn entries(&self) -> &[(ParameterPoint, T)] {
        &self.entries
    }
    pub fn searcher(&self) -> ClimateSearch<'_, T> {
        ClimateSearch {
            index: self,
            last: None,
        }
    }
    /// Vanilla's separate reference path: ties retain input-list order and do
    /// not consult or update the searcher's previous indexed result.
    pub fn brute_force(&self, target: TargetPoint) -> &T {
        let mut best = 0;
        let mut fitness = self.entries[0].0.fitness(target);
        for (id, (point, _)) in self.entries.iter().enumerate().skip(1) {
            let next = point.fitness(target);
            if next < fitness {
                fitness = next;
                best = id;
            }
        }
        &self.entries[best].1
    }
    /// Preorder leaf entry indices expose stable tree layout for comparison.
    pub fn leaf_order(&self) -> Vec<usize> {
        fn walk(links: &[(u32, u32)], id: usize, out: &mut Vec<usize>) {
            match links[id] {
                (entry, 0) => out.push(entry as usize),
                (first, count) => {
                    for child in first..first + count {
                        walk(links, child as usize, out);
                    }
                }
            }
        }
        let mut result = Vec::with_capacity(self.entries.len());
        walk(&self.links, 0, &mut result);
        result
    }
    fn search(
        &self,
        id: usize,
        values: &[i64; 7],
        previous: Option<usize>,
    ) -> Result<usize, IndexError> {
        let (first, count) = self.links[id];
        if count == 0 {
            return Ok(id);
        }
        let mut best = previous;
        let mut fitness = previous.map_or(i64::MAX, |id| distance(&self.spaces[id], values));
        for child in first as usize..(first + count) as usize {
            let lower = distance(&self.spaces[child], values);
            if fitness > lower {
                let result = self.search(child, values, best)?;
                let next = if result == child {
                    lower
                } else {
                    distance(&self.spaces[result], values)
                };
                if fitness > next {
                    fitness = next;
                    best = Some(result);
                }
            }
        }
        best.ok_or(IndexError::NoResult)
    }
}
#[derive(Debug)]
pub struct ClimateSearch<'a, T> {
    index: &'a ClimateIndex<T>,
    last: Option<usize>,
}
/// The depth's place among a target's parameters: the only one that changes up a
/// column of quarts, the others being the column's (2D noises).
const DEPTH: usize = 4;
/// Columns a worker keeps node distances for, and nodes per column (both powers of 2).
const MEMO_COLUMNS: usize = 32;
const MEMO_NODES: usize = 256;
/// A node's distance over a column's parameters but the depth, for the nodes a
/// search of the column met: a later search in the column adds only the depth's
/// term. Sums of squares in wrapping i64 arithmetic don't depend on their order,
/// so each distance is `distance`'s.
struct ColumnMemo {
    key: [i64; 6],
    nodes: [u32; MEMO_NODES],
    partial: [i64; MEMO_NODES],
}
struct Memo {
    /// The index the memo is for (`ClimateIndex::id`).
    index: u64,
    columns: Vec<ColumnMemo>,
}
thread_local! {
    static MEMO: std::cell::RefCell<Option<Memo>> = const { std::cell::RefCell::new(None) };
}
/// Let go of this thread's column memo (a worker idle for a while).
pub(crate) fn release_memo() {
    MEMO.with_borrow_mut(|memo| *memo = None);
}
fn column_key(values: &[i64; 7]) -> [i64; 6] {
    [values[0], values[1], values[2], values[3], values[5], values[6]]
}
impl ColumnMemo {
    fn distance(&mut self, node: usize, space: &[Parameter; 7], values: &[i64; 7]) -> i64 {
        let slot = node & (MEMO_NODES - 1);
        let partial = if self.nodes[slot] == node as u32 {
            self.partial[slot]
        } else {
            let mut sum = 0i64;
            for axis in [0, 1, 2, 3, 5, 6] {
                let d = space[axis].distance(values[axis]);
                sum = sum.wrapping_add(d.wrapping_mul(d));
            }
            self.nodes[slot] = node as u32;
            self.partial[slot] = sum;
            sum
        };
        let d = space[DEPTH].distance(values[DEPTH]);
        partial.wrapping_add(d.wrapping_mul(d))
    }
}
impl<T> ClimateIndex<T> {
    /// `search` with each node's distance through the column's memo.
    fn search_memo(
        &self,
        id: usize,
        values: &[i64; 7],
        previous: Option<usize>,
        memo: &mut ColumnMemo,
    ) -> Result<usize, IndexError> {
        let (first, count) = self.links[id];
        if count == 0 {
            return Ok(id);
        }
        let mut best = previous;
        let mut fitness =
            previous.map_or(i64::MAX, |id| memo.distance(id, &self.spaces[id], values));
        for child in first as usize..(first + count) as usize {
            let lower = memo.distance(child, &self.spaces[child], values);
            if fitness > lower {
                let result = self.search_memo(child, values, best, memo)?;
                let next = if result == child {
                    lower
                } else {
                    memo.distance(result, &self.spaces[result], values)
                };
                if fitness > next {
                    fitness = next;
                    best = Some(result);
                }
            }
        }
        best.ok_or(IndexError::NoResult)
    }
    /// `search` from the root, through this thread's memo of the target's column.
    fn search_column(&self, values: &[i64; 7], previous: Option<usize>) -> Result<usize, IndexError> {
        if self.spaces.len() > u32::MAX as usize {
            return self.search(0, values, previous);
        }
        MEMO.with_borrow_mut(|memo| {
            let index = self.id;
            let memo = match memo {
                Some(memo) if memo.index == index => memo,
                _ => memo.insert(Memo {
                    index,
                    columns: (0..MEMO_COLUMNS)
                        .map(|_| ColumnMemo {
                            key: [i64::MIN; 6],
                            nodes: [u32::MAX; MEMO_NODES],
                            partial: [0; MEMO_NODES],
                        })
                        .collect(),
                }),
            };
            let key = column_key(values);
            let hash = key.iter().fold(0u64, |h, &v| {
                (h ^ v as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            });
            let column = &mut memo.columns[(hash >> 58) as usize & (MEMO_COLUMNS - 1)];
            if column.key != key {
                column.key = key;
                column.nodes.fill(u32::MAX);
            }
            self.search_memo(0, values, previous, column)
        })
    }
}
impl<'a, T> ClimateSearch<'a, T> {
    pub fn find(&mut self, target: TargetPoint) -> Result<&'a T, IndexError> {
        let result = self.index.search_column(&target.parameters(), self.last)?;
        self.last = Some(result);
        let (entry, 0) = self.index.links[result] else {
            unreachable!("search returns a leaf");
        };
        Ok(&self.index.entries[entry as usize].1)
    }
}
