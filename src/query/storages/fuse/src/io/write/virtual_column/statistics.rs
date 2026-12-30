// Copyright 2021 Datafuse Labs
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Shapes and scalar types of the values of each path of a source column.
//!
//! Object fields and array elements are both walked: every element of an
//! array has the path of one `ListElement` node, whatever its index, so
//! `a[0].b` and `a[7].b` are counted as `a[*].b`.

use ahash::AHashMap;
use databend_common_expression::ColumnId;
use jsonb::ArrayVisit;
use jsonb::ExtensionValue;
use jsonb::Leaf;
use jsonb::LeafKind;
use jsonb::LeafValue;
use jsonb::LeafVisitor;
use jsonb::Number;
use jsonb::ObjectVisit;
use jsonb::RawJsonb;

use super::policy::VirtualLayoutPolicy;
use crate::io::write::legacy_virtual_column::canonicalize_noncanonical_jsonb;

pub(super) const ROOT: u32 = 0;
/// The node of a value whose path is not tracked, because of a limit.
const UNTRACKED: u32 = u32::MAX;
/// Distinct timezone offsets counted per path; the others share one count.
const MAX_TIMEZONE_OFFSETS: usize = 8;

/// Scalar values counted per path, by how they could be shredded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum ScalarSlot {
    Null,
    Boolean,
    String,
    Binary,
    /// `Int64` below zero.
    NegativeInt64,
    /// `Int64` of zero or more; only typed by `VirtualTypedKind::Int64`.
    NonNegativeInt64,
    /// `UInt64` up to `i64::MAX`.
    UInt64,
    /// `UInt64` above `i64::MAX`, never typed.
    LargeUInt64,
    Float64,
    Date,
    Timestamp,
    TimestampNtz,
    Decimal256,
    Interval,
    /// A kind added to jsonb after this code was written.
    Unknown,
}

pub(super) const SCALAR_SLOTS: usize = ScalarSlot::Unknown as usize + 1;

#[derive(Clone, Debug)]
pub(super) enum StatsStep {
    Root,
    Field(Box<str>),
    ListElement,
}

/// Counts by a small key, such as a decimal scale. Keys beyond `cap` share
/// `other`, so that a path cannot grow without bound.
#[derive(Clone, Debug, Default)]
pub(super) struct SmallCounts<K> {
    entries: Vec<(K, u64)>,
    other: u64,
}

impl<K: Copy + Ord> SmallCounts<K> {
    fn add(&mut self, key: K, weight: u64, cap: usize) {
        if let Some((_, count)) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            *count += weight;
        } else if self.entries.len() < cap {
            self.entries.push((key, weight));
        } else {
            self.other += weight;
        }
    }

    pub(super) fn total(&self) -> u64 {
        self.entries.iter().map(|(_, count)| count).sum::<u64>() + self.other
    }

    /// The most frequent key; ties select the smallest key.
    pub(super) fn best(&self) -> Option<(K, u64)> {
        self.entries
            .iter()
            .copied()
            .max_by(|(lk, lc), (rk, rc)| lc.cmp(rc).then_with(|| rk.cmp(lk)))
    }
}

#[derive(Clone, Debug)]
pub(super) struct StatsNode {
    pub(super) parent: u32,
    pub(super) step: StatsStep,
    pub(super) depth: usize,
    pub(super) fields: AHashMap<Box<str>, u32>,
    pub(super) element: Option<u32>,
    /// Row that last counted in `rows`, so that a row with many elements at
    /// this path counts once.
    last_row: u64,
    /// Rows with at least one value at this path.
    pub(super) rows: u64,
    /// Objects at this path, empty ones included; each element of an array
    /// counts, as for the other values.
    pub(super) objects: u64,
    /// Arrays at this path, empty ones included.
    pub(super) lists: u64,
    pub(super) scalars: [u64; SCALAR_SLOTS],
    /// Decimals stored as 64 or 128 bits, by scale.
    pub(super) decimal64: SmallCounts<u8>,
    pub(super) decimal128: SmallCounts<u8>,
    /// TimestampTz values by offset in seconds.
    pub(super) timestamp_tz: SmallCounts<i32>,
}

impl StatsNode {
    fn new(parent: u32, step: StatsStep, depth: usize) -> Self {
        Self {
            parent,
            step,
            depth,
            fields: AHashMap::new(),
            element: None,
            last_row: u64::MAX,
            rows: 0,
            objects: 0,
            lists: 0,
            scalars: [0; SCALAR_SLOTS],
            decimal64: SmallCounts::default(),
            decimal128: SmallCounts::default(),
            timestamp_tz: SmallCounts::default(),
        }
    }

    pub(super) fn scalar(&self, slot: ScalarSlot) -> u64 {
        self.scalars[slot as usize]
    }

    /// Values that are not Jsonb null: objects, arrays and other scalars.
    pub(super) fn non_null_values(&self) -> u64 {
        let scalars = self.scalars.iter().sum::<u64>() - self.scalar(ScalarSlot::Null);
        self.objects
            + self.lists
            + scalars
            + self.decimal64.total()
            + self.decimal128.total()
            + self.timestamp_tz.total()
    }
}

/// Statistics of one source Variant column.
#[derive(Clone, Debug)]
pub(super) struct SourceStats {
    pub(super) source_column_id: ColumnId,
    /// Offset of the source column in the blocks given to the planner.
    pub(super) offset: usize,
    /// `nodes[ROOT]` is the root; a parent precedes its children.
    pub(super) nodes: Vec<StatsNode>,
    /// False if a limit left some values uncounted.
    pub(super) complete: bool,
    /// Rows the statistics skipped because they are not readable Jsonb.
    pub(super) invalid_rows: u64,
    row: u64,
}

impl SourceStats {
    pub(super) fn new(source_column_id: ColumnId, offset: usize) -> Self {
        Self {
            source_column_id,
            offset,
            nodes: vec![StatsNode::new(ROOT, StatsStep::Root, 0)],
            complete: true,
            invalid_rows: 0,
            row: 0,
        }
    }

    /// Counts the values of one row of Jsonb `bytes`, `weight` times.
    ///
    /// A row with object keys out of order, as some old writers stored, is
    /// counted in its canonical form. A row that is not Jsonb at all is
    /// skipped; a walk that fails midway may have counted part of the row,
    /// which only changes statistics, never stored data.
    pub(super) fn observe_row(&mut self, bytes: &[u8], weight: u64, policy: &VirtualLayoutPolicy) {
        self.row += 1;
        let mut visitor = StatsVisitor {
            stats: &mut *self,
            weight,
            policy,
        };
        if RawJsonb::new(bytes)
            .visit_leaves(ROOT, &mut visitor)
            .is_ok()
        {
            return;
        }
        let visited = canonicalize_noncanonical_jsonb(bytes).is_some_and(|canonical| {
            RawJsonb::new(&canonical)
                .visit_leaves(ROOT, &mut visitor)
                .is_ok()
        });
        if !visited {
            self.invalid_rows += weight;
        }
    }

    /// The steps from the root to `node`, for a deterministic order.
    pub(super) fn path(&self, mut node: u32) -> Vec<&StatsStep> {
        let mut steps = Vec::new();
        while node != ROOT {
            let current = &self.nodes[node as usize];
            steps.push(&current.step);
            node = current.parent;
        }
        steps.reverse();
        steps
    }

    fn child(&mut self, parent: u32, step: StatsStep, policy: &VirtualLayoutPolicy) -> u32 {
        if parent == UNTRACKED {
            return UNTRACKED;
        }
        let existing = match &step {
            StatsStep::Field(name) => self.nodes[parent as usize].fields.get(name).copied(),
            StatsStep::ListElement => self.nodes[parent as usize].element,
            StatsStep::Root => unreachable!("the root has no parent"),
        };
        if let Some(child) = existing {
            return child;
        }
        let depth = self.nodes[parent as usize].depth + 1;
        if depth > policy.max_depth || self.nodes.len() >= policy.max_path_statistics {
            self.complete = false;
            return UNTRACKED;
        }
        let child = self.nodes.len() as u32;
        match &step {
            StatsStep::Field(name) => {
                self.nodes[parent as usize]
                    .fields
                    .insert(name.clone(), child);
            }
            StatsStep::ListElement => self.nodes[parent as usize].element = Some(child),
            StatsStep::Root => unreachable!("the root has no parent"),
        }
        self.nodes.push(StatsNode::new(parent, step, depth));
        child
    }

    /// Counts a row at `node` and returns the node, or `None` if the node is
    /// not tracked.
    fn touch(&mut self, node: u32, weight: u64) -> Option<&mut StatsNode> {
        if node == UNTRACKED {
            return None;
        }
        let row = self.row;
        let node = &mut self.nodes[node as usize];
        if node.last_row != row {
            node.last_row = row;
            node.rows += weight;
        }
        Some(node)
    }
}

struct StatsVisitor<'s> {
    stats: &'s mut SourceStats,
    weight: u64,
    policy: &'s VirtualLayoutPolicy,
}

impl<'a> LeafVisitor<'a> for StatsVisitor<'_> {
    type Node = u32;

    fn object(&mut self, node: u32, _len: usize) -> ObjectVisit {
        match self.stats.touch(node, self.weight) {
            Some(stats) => {
                stats.objects += self.weight;
                ObjectVisit::Members
            }
            // Below an untracked path nothing is counted; the object is still
            // validated as a leaf.
            None => ObjectVisit::Leaf,
        }
    }

    fn member(&mut self, parent: u32, key: &'a str) -> u32 {
        if parent != UNTRACKED
            && let Some(child) = self.stats.nodes[parent as usize].fields.get(key)
        {
            return *child;
        }
        if key.len() > self.policy.max_key_bytes {
            self.stats.complete = false;
            return UNTRACKED;
        }
        self.stats
            .child(parent, StatsStep::Field(key.into()), self.policy)
    }

    fn array(&mut self, node: u32, _len: usize) -> ArrayVisit {
        match self.stats.touch(node, self.weight) {
            Some(stats) => {
                stats.lists += self.weight;
                ArrayVisit::Elements
            }
            None => ArrayVisit::Leaf,
        }
    }

    fn element(&mut self, parent: u32, _index: usize) -> u32 {
        self.stats
            .child(parent, StatsStep::ListElement, self.policy)
    }

    fn leaf(&mut self, node: u32, leaf: Leaf<'a>) {
        let weight = self.weight;
        let Some(stats) = self.stats.touch(node, weight) else {
            return;
        };
        let slot = match leaf.kind() {
            // Only empty containers are leaves of a tracked path.
            LeafKind::Object => {
                stats.objects += weight;
                return;
            }
            LeafKind::Array => {
                stats.lists += weight;
                return;
            }
            LeafKind::Null => ScalarSlot::Null,
            LeafKind::False | LeafKind::True => ScalarSlot::Boolean,
            LeafKind::String => ScalarSlot::String,
            LeafKind::Binary => ScalarSlot::Binary,
            LeafKind::Date => ScalarSlot::Date,
            LeafKind::Timestamp => ScalarSlot::Timestamp,
            LeafKind::TimestampNtz => ScalarSlot::TimestampNtz,
            LeafKind::Interval => ScalarSlot::Interval,
            LeafKind::Float64 => ScalarSlot::Float64,
            LeafKind::Int64 | LeafKind::UInt64 => match leaf.value() {
                Ok(LeafValue::Number(Number::Int64(value))) if value < 0 => {
                    ScalarSlot::NegativeInt64
                }
                Ok(LeafValue::Number(Number::Int64(_))) => ScalarSlot::NonNegativeInt64,
                Ok(LeafValue::Number(Number::UInt64(value))) if value <= i64::MAX as u64 => {
                    ScalarSlot::UInt64
                }
                Ok(LeafValue::Number(Number::UInt64(_))) => ScalarSlot::LargeUInt64,
                _ => ScalarSlot::Unknown,
            },
            // The stored width and scale are read without decoding. A value
            // out of the range of its stored width is still counted by it;
            // the writer shreds only values that decode as the typed kind.
            LeafKind::Decimal => match (leaf.decimal_bits(), leaf.decimal_scale()) {
                (Some(64), Some(scale)) => {
                    stats.decimal64.add(scale, weight, usize::MAX);
                    return;
                }
                (Some(128), Some(scale)) => {
                    stats.decimal128.add(scale, weight, usize::MAX);
                    return;
                }
                (Some(256), _) => ScalarSlot::Decimal256,
                _ => ScalarSlot::Unknown,
            },
            LeafKind::TimestampTz => match leaf.value() {
                Ok(LeafValue::Extension(ExtensionValue::TimestampTz(value))) => {
                    stats
                        .timestamp_tz
                        .add(value.offset, weight, MAX_TIMEZONE_OFFSETS);
                    return;
                }
                _ => ScalarSlot::Unknown,
            },
            _ => ScalarSlot::Unknown,
        };
        stats.scalars[slot as usize] += weight;
    }
}
