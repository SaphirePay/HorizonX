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
    groups: Option<DepthGroups>,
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
        let spaces: Vec<_> = order.iter().map(|id| nodes[*id].space).collect();
        Ok(Self {
            entries,
            groups: DepthGroups::new(&spaces, &links),
            spaces,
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
            columns: None,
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
    columns: Option<Box<[Option<Winners>; 16]>>,
}
/// The depth's place among a target's parameters: the only one that changes up a
/// column of quarts, the others being the column's (2D noises).
const DEPTH: usize = 4;
const GROUPS: usize = u8::BITS as usize;
// Seven squared differences of at most 2 * GROUP_LIMIT fit in an i64.
// Outside that range keep vanilla's wrapping distances and tree pruning.
const GROUP_LIMIT: i64 = 500_000_000;

#[derive(Debug)]
struct DepthGroups {
    intervals: Vec<Parameter>,
    /// For each subtree, which depth intervals its leaves use.
    masks: Vec<u8>,
}
impl DepthGroups {
    fn new(spaces: &[[Parameter; 7]], links: &[(u32, u32)]) -> Option<Self> {
        let mut intervals = Vec::new();
        let mut masks = vec![0; links.len()];
        for (i, &(first, count)) in links.iter().enumerate().rev() {
            if count == 0 {
                let space = &spaces[i];
                if space
                    .iter()
                    .any(|p| p.min < -GROUP_LIMIT || p.max > GROUP_LIMIT || p.min > p.max)
                {
                    return None;
                }
                let depth = space[DEPTH];
                let group = intervals
                    .iter()
                    .position(|d| *d == depth)
                    .unwrap_or_else(|| {
                        intervals.push(depth);
                        intervals.len() - 1
                    });
                if group >= GROUPS {
                    return None;
                }
                masks[i] = 1 << group;
            } else {
                for child in first..first + count {
                    masks[i] |= masks[child as usize];
                }
            }
        }
        Some(Self { intervals, masks })
    }
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    partial: i64,
    node: u32,
    order: u32,
}
#[derive(Debug)]
struct Winners {
    key: [i64; 6],
    candidates: [Candidate; GROUPS],
}

impl<T> ClimateIndex<T> {
    /// The depth term is identical for all leaves of a group. Walk the
    /// original tree once for the other six terms, pruning a branch only
    /// if no group below it can improve. Number improvements in traversal
    /// order so ties across groups still pick the first leaf visited.
    fn collect_winners(
        &self,
        groups: &DepthGroups,
        values: &[i64; 7],
        node: usize,
        winners: &mut [Candidate; GROUPS],
        order: &mut u32,
    ) {
        let (first, count) = self.links[node];
        let mut mask = groups.masks[node];
        let mut partial = 0;
        for i in [0, 1, 2, 3, 5, 6] {
            let d = self.spaces[node][i].distance(values[i]);
            partial += d * d;
        }
        // Visit children in tree order. A later equal distance never wins.
        while mask != 0 {
            let group = mask.trailing_zeros() as usize;
            if partial < winners[group].partial {
                if count == 0 {
                    winners[group] = Candidate {
                        partial,
                        node: node as u32,
                        order: *order,
                    };
                    *order += 1;
                } else {
                    for child in first..first + count {
                        self.collect_winners(groups, values, child as usize, winners, order);
                    }
                }
                break;
            }
            mask &= mask - 1;
        }
    }
}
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
    [
        values[0], values[1], values[2], values[3], values[5], values[6],
    ]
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
    fn search_column(
        &self,
        values: &[i64; 7],
        previous: Option<usize>,
    ) -> Result<usize, IndexError> {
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
    /// A prepared chunk has 4x4 quart columns, each sampled many times.
    /// Reuse the nearest leaf for each depth interval while all other
    /// coordinates match. Custom climates with many intervals or wrapping
    /// arithmetic keep the general search.
    pub(crate) fn find_prepared(
        &mut self,
        target: TargetPoint,
        quart: [i32; 3],
    ) -> Result<&'a T, IndexError> {
        let values = target.parameters();
        let Some(groups) = &self.index.groups else {
            return self.find(target);
        };
        if values
            .iter()
            .any(|&v| !(-GROUP_LIMIT..=GROUP_LIMIT).contains(&v))
        {
            return self.find(target);
        }
        let key = column_key(&values);
        let columns = self
            .columns
            .get_or_insert_with(|| Box::new(std::array::from_fn(|_| None)));
        let slot = &mut columns[((quart[0] & 3) * 4 + (quart[2] & 3)) as usize];
        let column = match slot {
            Some(c) if c.key == key => c,
            _ => {
                let mut candidates = [Candidate {
                    partial: i64::MAX,
                    node: 0,
                    order: 0,
                }; GROUPS];
                self.index
                    .collect_winners(groups, &values, 0, &mut candidates, &mut 0);
                slot.insert(Winners { key, candidates })
            }
        };
        let mut best = (i64::MAX, 0, 0);
        for (p, c) in groups.intervals.iter().zip(&column.candidates) {
            let d = p.distance(values[DEPTH]);
            best = best.min((c.partial + d * d, c.order, c.node as usize));
        }
        // A tied previous result wins, even if it came from another column.
        let mut result = best.2;
        if let Some(last) = self.last
            && last != result
            && distance(&self.index.spaces[last], &values) == best.0
        {
            result = last;
        }
        Ok(self.select(result))
    }
    pub fn find(&mut self, target: TargetPoint) -> Result<&'a T, IndexError> {
        let result = self.index.search_column(&target.parameters(), self.last)?;
        Ok(self.select(result))
    }
    fn select(&mut self, result: usize) -> &'a T {
        self.last = Some(result);
        let (entry, 0) = self.index.links[result] else {
            unreachable!("search returns a leaf");
        };
        &self.index.entries[entry as usize].1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn climate(x: i64, depth: Parameter) -> ParameterPoint {
        let mut coordinates = [Parameter::new(0, 0); 6];
        coordinates[0] = Parameter::new(x, x);
        coordinates[DEPTH] = depth;
        ParameterPoint {
            coordinates,
            offset: 0,
        }
    }

    fn target(x: i64, depth: i64) -> TargetPoint {
        let mut t = TargetPoint::from_values([0.; 6]);
        t.temperature = x;
        t.depth = depth;
        t
    }

    #[test]
    fn prepared_search_keeps_previous_ties_and_rechecks_changed_columns() {
        let low = Parameter::new(0, 0);
        let high = Parameter::new(10, 10);
        let index = ClimateIndex::with_branching(
            vec![
                (climate(0, low), 0),
                (climate(0, high), 1),
                (climate(10, low), 2),
                (climate(10, high), 3),
            ],
            2,
        )
        .unwrap();
        let mut search = index.searcher();
        for (x, y, expected) in [(10, 10, 3), (5, 5, 3), (0, 0, 0), (5, 5, 0), (10, 0, 2)] {
            assert_eq!(
                *search.find_prepared(target(x, y), [-1, 0, -4]).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn prepared_columns_match_tree_order_at_boundaries_and_on_custom_climates() {
        for groups in [1, 4, GROUPS, GROUPS + 1] {
            let entries = (0..117)
                .map(|i| {
                    let d = (i % groups) as i64 * 3;
                    (climate(i as i64 % 11, Parameter::new(d, d + 1)), i)
                })
                .collect();
            let index = ClimateIndex::with_branching(entries, 5).unwrap();
            let mut search = index.searcher();
            let mut last = None;
            for x in [-2, 3, 5, 7, 100, i64::MAX, i64::MIN, 3] {
                for y in -8..48 {
                    let t = target(x, y);
                    let leaf = index.search(0, &t.parameters(), last).unwrap();
                    let expected = index.links[leaf].0 as usize;
                    assert_eq!(
                        *search.find_prepared(t, [x as i32, y as i32, 1]).unwrap(),
                        expected
                    );
                    last = Some(leaf);
                }
            }
        }
    }
}
