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

use std::cmp::Ordering;
use std::cmp::Reverse;

use ahash::AHashMap;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::BlockEntry;
use databend_common_expression::DataBlock;
use databend_common_expression::ScalarRef;
use databend_common_expression::TableSchemaRef;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2;
use jsonb::keypath::OwnedKeyPath;
use jsonb::keypath::OwnedKeyPaths;

use super::layout::SelectedShape;
use super::layout::build_layout;
use super::policy::VirtualLayoutPolicyV2;
use super::statistics::ROOT;
use super::statistics::ScalarSlot;
use super::statistics::SourceStats;
use super::statistics::StatsNode;
use super::statistics::StatsStep;
use crate::io::VirtualColumnLayoutPlanner;
use crate::io::write::virtual_column::extract_variant_fields;
use crate::io::write::virtual_column::fast_variant_column;

/// Plans the shredded layout of a segment from samples of its blocks.
///
/// Every path of the source Variant columns is a candidate, the fields of
/// objects inside arrays included (`a[*].b`). A path is shredded as one typed
/// kind when it appears in enough of the rows and enough of its values have
/// that kind. Paths are selected by the rows they appear in until the sidecar
/// reaches `max_leaves` Parquet leaves; the others stay in the residual
/// `value` leaf of their closest shredded ancestor.
///
/// The layout depends on the values observed, not on the order of the
/// blocks or of the rows.
pub struct VirtualColumnLayoutPlannerV2 {
    policy: VirtualLayoutPolicyV2,
    sources: Vec<SourceStats>,
    total_rows: u64,
}

impl VirtualColumnLayoutPlannerV2 {
    pub(crate) fn matches_fingerprint(layout: &VirtualLayoutV2) -> bool {
        layout.schema_fingerprint == super::layout::layout_fingerprint(layout)
    }

    /// `schema` is the schema of the blocks given to [`Self::add_block`]; its
    /// Variant columns are the sources.
    pub fn try_create(schema: TableSchemaRef, policy: VirtualLayoutPolicyV2) -> Result<Self> {
        let (fields, offsets) = extract_variant_fields(&schema);
        if fields.is_empty() {
            return Err(ErrorCode::VirtualColumnError(
                "No variant columns in table schema",
            ));
        }
        let sources = fields
            .iter()
            .zip(offsets)
            .map(|(field, offset)| SourceStats::new(field.column_id, offset))
            .collect();
        Ok(Self {
            policy,
            sources,
            total_rows: 0,
        })
    }

    pub fn total_rows(&self) -> u64 {
        self.total_rows
    }

    /// False if a limit left some values of a source uncounted, so that
    /// sparse paths may be missing from the layout.
    pub fn statistics_complete(&self) -> bool {
        self.sources.iter().all(|source| source.complete)
    }

    /// Rows skipped because their values are not readable Jsonb.
    pub fn invalid_rows(&self) -> u64 {
        self.sources.iter().map(|source| source.invalid_rows).sum()
    }

    pub fn add_block(&mut self, block: &DataBlock) -> Result<()> {
        let num_rows = block.num_rows();
        if num_rows == 0 {
            return Ok(());
        }
        self.total_rows += num_rows as u64;
        let policy = &self.policy;
        for source in &mut self.sources {
            let entry = block.get_by_offset(source.offset);
            if let Some((column, validity)) = fast_variant_column(entry) {
                for (row, bytes) in column.iter().enumerate() {
                    if validity.is_none_or(|validity| validity.get_bit(row)) {
                        source.observe_row(bytes, 1, policy);
                    }
                }
            } else if let BlockEntry::Const(scalar, _, len) = entry {
                // A constant column is walked once, for all its rows.
                if let ScalarRef::Variant(bytes) = scalar.as_ref() {
                    source.observe_row(bytes, *len as u64, policy);
                }
            } else {
                for row in 0..num_rows {
                    if let Some(ScalarRef::Variant(bytes)) = entry.index(row) {
                        source.observe_row(bytes, 1, policy);
                    }
                }
            }
        }
        Ok(())
    }

    /// Only rank sampled object leaves with persisted frequencies. The legacy
    /// path counter doesn't describe kinds, arrays, or root scalars. Scale into
    /// the sample's row domain so those candidates remain comparable.
    pub(crate) fn apply_path_counts(&mut self, paths: &VirtualColumnLayoutPlanner) {
        let Some((counts, rows)) = paths.complete_counts() else {
            return;
        };
        for source in &mut self.sources {
            let Some(counts) = counts.get(&source.source_column_id) else {
                continue;
            };
            for (path, &count) in counts {
                let Ok(path) = OwnedKeyPaths::from_canonical_path(path) else {
                    continue;
                };
                let node = path.paths.iter().try_fold(ROOT, |node, step| {
                    let OwnedKeyPath::Name(key) = step else {
                        return None;
                    };
                    source.nodes[node as usize]
                        .fields
                        .get(key.as_str())
                        .copied()
                });
                if let Some(node) = node.filter(|&id| id != ROOT) {
                    let stats = &mut source.nodes[node as usize];
                    if stats.lists == 0 && stats.objects == 0 && count <= rows {
                        stats.rows = ((count as u128 * self.total_rows as u128)
                            .div_ceil(rows as u128)) as u64;
                    }
                }
            }
        }
    }

    /// The layout of the selected paths, or `None` if no path is worth
    /// shredding.
    pub fn build(self) -> Result<Option<VirtualLayoutV2>> {
        if self.total_rows == 0 {
            return Ok(None);
        }
        let mut candidates = self.candidates();
        candidates.sort_by(|left, right| self.compare_candidates(left, right));

        let mut selected: Vec<AHashMap<u32, SelectedShape>> =
            vec![AHashMap::new(); self.sources.len()];
        let mut leaves = 0;
        for candidate in candidates {
            let stats = &self.sources[candidate.source];
            let shapes = &mut selected[candidate.source];
            let Some(ancestors) = new_ancestors_of(stats, shapes, candidate.node) else {
                continue;
            };
            // A value leaf for each new ancestor, and the value and typed
            // leaves of the path.
            let cost = ancestors.len() + 2;
            if leaves + cost > self.policy.max_leaves {
                continue;
            }
            leaves += cost;
            shapes.extend(ancestors);
            shapes.insert(candidate.node, SelectedShape::Scalar(candidate.kind));
        }

        let sources = self
            .sources
            .iter()
            .zip(&selected)
            .filter(|(_, shapes)| !shapes.is_empty())
            .collect::<Vec<_>>();
        if sources.is_empty() {
            return Ok(None);
        }
        let layout = build_layout(sources);
        layout.validate()?;
        debug_assert_eq!(layout.leaf_count as usize, leaves);
        Ok(Some(layout))
    }

    /// The paths that pass the coverage and kind share thresholds, each with
    /// the typed kind of most of its values.
    fn candidates(&self) -> Vec<Candidate> {
        let min_rows = self.total_rows * self.policy.min_row_coverage_bp;
        let mut candidates = Vec::new();
        for (source, stats) in self.sources.iter().enumerate() {
            for (node, node_stats) in stats.nodes.iter().enumerate() {
                if node_stats.rows * 10000 < min_rows {
                    continue;
                }
                let Some((kind, count)) = choose_kind(node_stats) else {
                    continue;
                };
                if count * 10000 < node_stats.non_null_values() * self.policy.min_kind_share_bp {
                    continue;
                }
                candidates.push(Candidate {
                    source,
                    node: node as u32,
                    kind,
                    count,
                    rows: node_stats.rows,
                });
            }
        }
        candidates
    }

    /// Most rows first, then most values of the kind, then by path.
    fn compare_candidates(&self, left: &Candidate, right: &Candidate) -> Ordering {
        (Reverse(left.rows), Reverse(left.count))
            .cmp(&(Reverse(right.rows), Reverse(right.count)))
            .then_with(|| {
                let left_source = &self.sources[left.source];
                let right_source = &self.sources[right.source];
                left_source
                    .source_column_id
                    .cmp(&right_source.source_column_id)
                    .then_with(|| {
                        let left_path = path_key(left_source, left.node);
                        let right_path = path_key(right_source, right.node);
                        left_path.cmp(&right_path)
                    })
            })
    }
}

struct Candidate {
    source: usize,
    node: u32,
    kind: VirtualTypedKindV2,
    count: u64,
    rows: u64,
}

/// An array element sorts before an object field.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum PathKey<'s> {
    ListElement,
    Field(&'s str),
}

fn path_key(stats: &SourceStats, node: u32) -> Vec<PathKey<'_>> {
    stats
        .path(node)
        .into_iter()
        .map(|step| match step {
            StatsStep::Field(name) => PathKey::Field(&**name),
            StatsStep::ListElement => PathKey::ListElement,
            StatsStep::Root => unreachable!("only the root has the root step"),
        })
        .collect()
}

/// The ancestors of `node` that are not shredded yet, each with the container
/// shape that `node` needs it to have. `None` if `node` is already shredded,
/// or if one of its ancestors is a scalar or has the other container shape.
fn new_ancestors_of(
    stats: &SourceStats,
    shapes: &AHashMap<u32, SelectedShape>,
    node: u32,
) -> Option<Vec<(u32, SelectedShape)>> {
    if shapes.contains_key(&node) {
        return None;
    }
    let mut ancestors = Vec::new();
    let mut child = node;
    while child != ROOT {
        let child_stats = &stats.nodes[child as usize];
        let shape = match child_stats.step {
            StatsStep::Field(_) => SelectedShape::Object,
            StatsStep::ListElement => SelectedShape::List,
            StatsStep::Root => unreachable!("only the root has the root step"),
        };
        let parent = child_stats.parent;
        match shapes.get(&parent) {
            // The ancestors of a shredded node are all shredded.
            Some(existing) if *existing == shape => break,
            Some(_) => return None,
            None => ancestors.push((parent, shape)),
        }
        child = parent;
    }
    Some(ancestors)
}

/// The typed kind that most scalar values of a path have, with their count.
///
/// Integers are counted by the three integer kinds, which overlap: `Integer`
/// takes negative Int64 and small UInt64 values, which is how JSON text is
/// parsed, `Int64` takes every Int64, and `UInt64` only small UInt64 values.
/// On a tie the narrower kind is chosen. Decimals are counted per stored
/// width and scale, and TimestampTz values per offset.
fn choose_kind(stats: &StatsNode) -> Option<(VirtualTypedKindV2, u64)> {
    let negative = stats.scalar(ScalarSlot::NegativeInt64);
    let non_negative = stats.scalar(ScalarSlot::NonNegativeInt64);
    let unsigned = stats.scalar(ScalarSlot::UInt64);

    // In order of preference on a tie.
    let mut kinds = vec![
        (VirtualTypedKindV2::UInt64, unsigned),
        (VirtualTypedKindV2::Int64, negative + non_negative),
        (VirtualTypedKindV2::Integer, negative + unsigned),
        (
            VirtualTypedKindV2::Boolean,
            stats.scalar(ScalarSlot::Boolean),
        ),
        (VirtualTypedKindV2::String, stats.scalar(ScalarSlot::String)),
        (VirtualTypedKindV2::Binary, stats.scalar(ScalarSlot::Binary)),
        (
            VirtualTypedKindV2::Float64,
            stats.scalar(ScalarSlot::Float64),
        ),
        (VirtualTypedKindV2::Date, stats.scalar(ScalarSlot::Date)),
        (
            VirtualTypedKindV2::Timestamp,
            stats.scalar(ScalarSlot::Timestamp),
        ),
        (
            VirtualTypedKindV2::TimestampNtz,
            stats.scalar(ScalarSlot::TimestampNtz),
        ),
    ];
    if let Some((scale, count)) = stats.decimal64.best() {
        kinds.push((VirtualTypedKindV2::Decimal64 { scale }, count));
    }
    if let Some((scale, count)) = stats.decimal128.best() {
        kinds.push((VirtualTypedKindV2::Decimal128 { scale }, count));
    }
    if let Some((offset, count)) = stats.timestamp_tz.best() {
        kinds.push((VirtualTypedKindV2::TimestampTz { offset }, count));
    }

    let mut best: Option<(VirtualTypedKindV2, u64)> = None;
    for (kind, count) in kinds {
        if count > best.as_ref().map_or(0, |(_, best)| *best) {
            best = Some((kind, count));
        }
    }
    best
}
