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

use std::collections::HashMap;
use std::sync::Arc;

use databend_common_catalog::plan::LegacyVirtualColumnPath;
use databend_common_catalog::plan::VirtualColumnLayout;
use databend_common_expression::ColumnId;
use databend_storages_common_table_meta::meta::BlockMeta;
use databend_storages_common_table_meta::meta::DraftLegacyVirtualColumnPathStatistics;
use databend_storages_common_table_meta::meta::LegacyBlockVirtualState;
use databend_storages_common_table_meta::meta::LegacyVirtualSegmentSchema;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualSegmentLayouts;
use log::debug;

use crate::DEFAULT_VIRTUAL_COLUMN_MAX_DIRECT_COLUMNS;
use crate::DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS;
use crate::MAX_VIRTUAL_COLUMN_DIRECT_COLUMNS;

#[derive(Clone, Copy, Debug)]
pub struct LegacyVirtualColumnLayoutPolicy {
    pub max_direct_columns: usize,
    pub max_path_statistics: usize,
}

impl Default for LegacyVirtualColumnLayoutPolicy {
    fn default() -> Self {
        Self {
            max_direct_columns: DEFAULT_VIRTUAL_COLUMN_MAX_DIRECT_COLUMNS,
            max_path_statistics: DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS,
        }
    }
}

/// Incrementally builds a deterministic best-effort layout from the bounded
/// path statistics retained by all segments in one rewrite task.
pub struct LegacyVirtualColumnLayoutPlanner {
    policy: LegacyVirtualColumnLayoutPolicy,
    /// Counts grouped by source column. A path String is allocated only on its
    /// first observation, rather than once per contributing block.
    counts: HashMap<ColumnId, HashMap<String, u64>>,
    total_rows: u64,
    statistics_complete: bool,
    /// The shredded layouts of the blocks added, in the order they were
    /// first seen, with the rows of the blocks written with each.
    shredded: Vec<(Arc<VirtualLayout>, u64)>,
}

impl LegacyVirtualColumnLayoutPlanner {
    pub fn create(policy: LegacyVirtualColumnLayoutPolicy) -> Self {
        Self {
            policy,
            counts: HashMap::new(),
            total_rows: 0,
            statistics_complete: true,
            shredded: Vec::new(),
        }
    }

    /// Adds the shredded sidecars of blocks of one segment, whose layouts
    /// are `layouts`. A block without a sidecar of a known layout adds none.
    pub fn add_shredded_layouts<'a>(
        &mut self,
        layouts: Option<&VirtualSegmentLayouts>,
        blocks: impl IntoIterator<Item = &'a BlockMeta>,
    ) {
        let Some(layouts) = layouts else {
            return;
        };
        for block in blocks {
            let Some(meta) = &block.virtual_block_meta else {
                continue;
            };
            let Some(layout) = layouts
                .layout(meta.layout_index)
                .filter(|layout| layout.schema_fingerprint == meta.layout_fingerprint)
            else {
                continue;
            };
            match self
                .shredded
                .iter_mut()
                .find(|(seen, _)| seen.schema_fingerprint == layout.schema_fingerprint)
            {
                Some((_, rows)) => *rows += block.row_count,
                None => self
                    .shredded
                    .push((Arc::new(layout.clone()), block.row_count)),
            }
        }
    }

    /// The shredded planner can rank sampled scalar kinds with segment-wide object path counts.
    /// Missing and truncated summaries must not turn into zero-frequency paths.
    pub(super) fn complete_counts(
        &self,
    ) -> Option<(&HashMap<ColumnId, HashMap<String, u64>>, u64)> {
        (self.statistics_complete && self.total_rows != 0 && !self.counts.is_empty())
            .then_some((&self.counts, self.total_rows))
    }

    #[inline]
    pub fn has_observed_paths(&self) -> bool {
        !self.counts.is_empty()
    }

    fn add_count(&mut self, source_column_id: ColumnId, path: &str, count: u64) {
        let source_counts = self.counts.entry(source_column_id).or_default();
        if let Some(value) = source_counts.get_mut(path) {
            *value += count;
        } else {
            source_counts.insert(path.to_owned(), count);
        }
    }

    pub fn add_draft_statistics(
        &mut self,
        statistics: &HashMap<ColumnId, DraftLegacyVirtualColumnPathStatistics>,
        row_count: u64,
    ) {
        self.total_rows += row_count;
        for (source_column_id, source) in statistics {
            self.statistics_complete &= source.path_statistics_complete;
            for (path, value_count) in &source.path_counts {
                self.add_count(*source_column_id, path, *value_count as u64);
            }
        }
    }

    /// Adds one block only when its persisted metadata completely represents all
    /// observed paths. Returns false without mutating the planner when source
    /// Variant data must be scanned instead.
    pub fn add_block_if_complete(
        &mut self,
        virtual_schema: Option<&LegacyVirtualSegmentSchema>,
        block: &BlockMeta,
    ) -> bool {
        match block.legacy_virtual_state() {
            LegacyBlockVirtualState::EmptyPaths => {
                self.total_rows += block.row_count;
                return true;
            }
            LegacyBlockVirtualState::Uninspected => return false,
            LegacyBlockVirtualState::PathStatsOnly(_) | LegacyBlockVirtualState::Sidecar { .. } => {
            }
        }
        let Some(virtual_schema) = virtual_schema else {
            return false;
        };
        if !Self::has_complete_block_metadata(virtual_schema, block) {
            return false;
        }
        self.add_blocks(Some(virtual_schema), std::iter::once(block));
        true
    }

    fn has_complete_block_metadata(
        virtual_schema: &LegacyVirtualSegmentSchema,
        block: &BlockMeta,
    ) -> bool {
        let direct_ids_valid = block
            .legacy_virtual_block_meta
            .as_ref()
            .is_some_and(|meta| {
                meta.virtual_column_metas
                    .keys()
                    .all(|column_id| virtual_schema.field_of_column_id(*column_id).is_some())
            });
        let path_statistics_complete =
            block
                .legacy_virtual_path_statistics
                .as_ref()
                .is_some_and(|stats| {
                    !stats.is_empty()
                        && stats.iter().all(|(source_column_id, source)| {
                            source.path_statistics_complete
                                && source.path_counts.iter().all(|(column_id, _)| {
                                    virtual_schema.field_of_column_id(*column_id).is_some_and(
                                        |(path_source_column_id, _)| {
                                            path_source_column_id == *source_column_id
                                        },
                                    )
                                })
                        })
                });

        match &block.legacy_virtual_block_meta {
            Some(meta) if meta.virtual_columns_complete => direct_ids_valid,
            Some(_) => direct_ids_valid && path_statistics_complete,
            None => path_statistics_complete,
        }
    }

    /// Adds blocks that share one segment-local virtual schema. Missing or
    /// truncated metadata makes planning approximate, but retained counts remain
    /// valid heavy-hitter evidence and still participate in layout selection.
    pub fn add_blocks<'a>(
        &mut self,
        virtual_schema: Option<&LegacyVirtualSegmentSchema>,
        blocks: impl IntoIterator<Item = &'a BlockMeta>,
    ) {
        let blocks = blocks.into_iter();
        let Some(virtual_schema) = virtual_schema else {
            for block in blocks {
                self.total_rows += block.row_count;
                if !matches!(
                    block.legacy_virtual_state(),
                    LegacyBlockVirtualState::EmptyPaths
                ) {
                    self.statistics_complete = false;
                }
            }
            return;
        };
        // Build the direct-id lookup once for all blocks sharing this schema.
        let column_id_to_path = virtual_schema
            .column_paths
            .iter()
            .flat_map(|source| {
                source.paths.iter().map(move |path| {
                    (
                        path.column_id,
                        (source.source_column_id, path.path.as_str()),
                    )
                })
            })
            .collect::<HashMap<_, _>>();

        for block in blocks {
            self.total_rows += block.row_count;
            if matches!(
                block.legacy_virtual_state(),
                LegacyBlockVirtualState::Uninspected
            ) || block.legacy_virtual_block_meta.as_ref().is_some_and(|m| {
                !m.virtual_columns_complete && block.legacy_virtual_path_statistics.is_none()
            }) {
                self.statistics_complete = false;
            }

            if let Some(virtual_meta) = &block.legacy_virtual_block_meta {
                for (column_id, meta) in &virtual_meta.virtual_column_metas {
                    let Some((source_column_id, path)) = column_id_to_path.get(column_id).copied()
                    else {
                        self.statistics_complete = false;
                        continue;
                    };
                    let value_count = meta
                        .column_stat
                        .as_ref()
                        .map(|stat| meta.num_values.saturating_sub(stat.null_count))
                        .unwrap_or(meta.num_values);
                    self.add_count(source_column_id, path, value_count);
                }
            }

            // Direct paths represented by `virtual_column_metas` are not stored
            // again in `legacy_virtual_path_statistics`; these sources are disjoint.
            if let Some(statistics) = &block.legacy_virtual_path_statistics {
                for (source_column_id, source) in statistics {
                    self.statistics_complete &= source.path_statistics_complete;
                    for (column_id, value_count) in &source.path_counts {
                        let Some((path_source_column_id, path)) =
                            virtual_schema.field_of_column_id(*column_id)
                        else {
                            self.statistics_complete = false;
                            continue;
                        };
                        if path_source_column_id != *source_column_id {
                            self.statistics_complete = false;
                            continue;
                        }
                        self.add_count(*source_column_id, &path.path, *value_count as u64);
                    }
                }
            }
        }
    }

    pub fn build(self) -> Option<VirtualColumnLayout> {
        // The layout with the most rows; the first one seen breaks a tie.
        let shredded = self
            .shredded
            .iter()
            .rev()
            .max_by_key(|(_, rows)| *rows)
            .map(|(layout, _)| layout.clone());
        let direct_paths = self.direct_paths();
        if direct_paths.is_empty() && shredded.is_none() {
            return None;
        }
        Some(VirtualColumnLayout {
            direct_paths,
            shredded,
        })
    }

    fn direct_paths(self) -> Vec<LegacyVirtualColumnPath> {
        if self.total_rows == 0 || self.counts.is_empty() {
            debug!(
                "virtual column layout not planned: total_rows={}, statistics_complete={}",
                self.total_rows, self.statistics_complete
            );
            return Vec::new();
        }

        let observed_path_count = self.counts.values().map(HashMap::len).sum::<usize>();
        let max_direct_paths = if self.policy.max_direct_columns == 0 {
            MAX_VIRTUAL_COLUMN_DIRECT_COLUMNS
        } else {
            self.policy
                .max_direct_columns
                .min(MAX_VIRTUAL_COLUMN_DIRECT_COLUMNS)
        };
        let mut direct_paths = Vec::new();
        for (source_column_id, counts) in self.counts {
            let mut paths = counts.into_iter().collect::<Vec<_>>();
            paths.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
            direct_paths.extend(paths.into_iter().take(max_direct_paths).map(|(path, _)| {
                LegacyVirtualColumnPath {
                    source_column_id,
                    path,
                }
            }));
        }
        direct_paths.sort();

        if direct_paths.is_empty() {
            debug!(
                "virtual column layout not planned: no direct paths selected from {} observed paths",
                observed_path_count
            );
        }
        direct_paths
    }
}

#[cfg(test)]
mod tests {
    use databend_storages_common_table_meta::meta::Compression;
    use databend_storages_common_table_meta::meta::LegacyVirtualBlockMeta;
    use databend_storages_common_table_meta::meta::LegacyVirtualColumnMeta;
    use databend_storages_common_table_meta::meta::LegacyVirtualColumnPathStatistics;
    use databend_storages_common_table_meta::meta::LegacyVirtualSegmentColumnPath;
    use databend_storages_common_table_meta::meta::LegacyVirtualSegmentPath;

    use super::*;

    fn path(source_column_id: u32, name: &str) -> LegacyVirtualColumnPath {
        LegacyVirtualColumnPath {
            source_column_id,
            path: name.to_string(),
        }
    }

    fn planner_with(
        total_rows: u64,
        counts: Vec<(LegacyVirtualColumnPath, u64)>,
    ) -> LegacyVirtualColumnLayoutPlanner {
        let mut grouped = HashMap::<ColumnId, HashMap<String, u64>>::new();
        for (path, count) in counts {
            grouped
                .entry(path.source_column_id)
                .or_default()
                .insert(path.path, count);
        }
        LegacyVirtualColumnLayoutPlanner {
            policy: LegacyVirtualColumnLayoutPolicy::default(),
            counts: grouped,
            total_rows,
            statistics_complete: true,
            shredded: Vec::new(),
        }
    }

    fn segment_schema() -> LegacyVirtualSegmentSchema {
        LegacyVirtualSegmentSchema {
            column_paths: vec![LegacyVirtualSegmentColumnPath {
                source_column_id: 1,
                paths: vec![
                    LegacyVirtualSegmentPath {
                        path: "a".to_string(),
                        column_id: 0,
                    },
                    LegacyVirtualSegmentPath {
                        path: "b".to_string(),
                        column_id: 1,
                    },
                ],
            }],
        }
    }

    fn direct_meta(complete: bool) -> LegacyVirtualBlockMeta {
        LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::from([(0, LegacyVirtualColumnMeta {
                offset: 0,
                len: 1,
                num_values: 10,
                data_type: 0,
                extended_physical_type: None,
                column_stat: None,
            })]),
            virtual_column_size: 1,
            virtual_location: ("virtual.parquet".to_string(), 0),
            virtual_columns_complete: complete,
        }
    }

    fn block(
        legacy_virtual_block_meta: Option<LegacyVirtualBlockMeta>,
        legacy_virtual_path_statistics: Option<
            HashMap<ColumnId, LegacyVirtualColumnPathStatistics>,
        >,
    ) -> BlockMeta {
        let mut block = BlockMeta::new(
            10,
            1,
            1,
            HashMap::new(),
            HashMap::new(),
            None,
            ("block.parquet".to_string(), 0),
            None,
            0,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            legacy_virtual_block_meta,
            Compression::Lz4,
            None,
        );
        block.legacy_virtual_path_statistics = legacy_virtual_path_statistics;
        block
    }

    fn path_statistics(complete: bool) -> HashMap<ColumnId, LegacyVirtualColumnPathStatistics> {
        HashMap::from([(1, LegacyVirtualColumnPathStatistics {
            path_counts: vec![(1, 5)],
            path_statistics_complete: complete,
        })])
    }

    #[test]
    fn complete_block_metadata_skips_source_scan() {
        let schema = segment_schema();

        let mut direct_planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
        assert!(
            direct_planner
                .add_block_if_complete(Some(&schema), &block(Some(direct_meta(true)), None),)
        );
        let direct_layout = direct_planner.build().unwrap();
        assert!(direct_layout.contains(1, "a"));

        let mut shared_planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
        assert!(shared_planner.add_block_if_complete(
            Some(&schema),
            &block(Some(direct_meta(false)), Some(path_statistics(true))),
        ));
        let shared_layout = shared_planner.build().unwrap();
        assert!(shared_layout.contains(1, "a"));
        assert!(shared_layout.contains(1, "b"));

        let mut stats_only_planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
        assert!(
            stats_only_planner
                .add_block_if_complete(Some(&schema), &block(None, Some(path_statistics(true))),)
        );
        assert!(stats_only_planner.build().unwrap().contains(1, "b"));

        // Authoritative 0-path (`S1`) blocks are complete with or without a segment schema.
        let s1 = block(None, Some(HashMap::new()));
        let mut empty_planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
        assert!(empty_planner.add_block_if_complete(None, &s1));
        assert!(empty_planner.add_block_if_complete(Some(&schema), &s1));
        assert_eq!(empty_planner.total_rows, 20);
        assert!(empty_planner.statistics_complete);
        assert!(empty_planner.build().is_none());

        let mut mixed_planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
        mixed_planner.add_blocks(None, std::iter::once(&s1));
        assert!(mixed_planner.statistics_complete);
    }

    #[test]
    fn incomplete_block_metadata_requires_source_scan_without_mutation() {
        let schema = segment_schema();
        let mut wrong_direct_id = direct_meta(true);
        wrong_direct_id.virtual_column_metas = HashMap::from([(99, LegacyVirtualColumnMeta {
            offset: 0,
            len: 1,
            num_values: 10,
            data_type: 0,
            extended_physical_type: None,
            column_stat: None,
        })]);
        let wrong_path_id = HashMap::from([(1, LegacyVirtualColumnPathStatistics {
            path_counts: vec![(99, 5)],
            path_statistics_complete: true,
        })]);
        for block in [
            block(Some(direct_meta(false)), None),
            block(Some(direct_meta(false)), Some(HashMap::new())),
            block(Some(direct_meta(false)), Some(path_statistics(false))),
            block(None, Some(path_statistics(false))),
            block(Some(wrong_direct_id), None),
            block(None, Some(wrong_path_id)),
        ] {
            let mut planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
            assert!(!planner.add_block_if_complete(Some(&schema), &block));
            assert_eq!(planner.total_rows, 0);
            assert!(planner.counts.is_empty());
        }

        let mut planner = LegacyVirtualColumnLayoutPlanner::create(Default::default());
        assert!(!planner.add_block_if_complete(None, &block(Some(direct_meta(true)), None),));
        assert_eq!(planner.total_rows, 0);
        assert!(planner.counts.is_empty());
    }

    #[test]
    fn high_presence_small_table_extracts_direct_paths() {
        let layout = planner_with(6, vec![
            (path(1, "a"), 4),
            (path(1, "b"), 4),
            (path(1, "c"), 4),
        ])
        .build()
        .expect("observed paths should be extracted");
        assert_eq!(layout.direct_paths.len(), 3);
        assert!(layout.contains(1, "a"));
        assert!(layout.contains(1, "b"));
        assert!(layout.contains(1, "c"));
    }

    #[test]
    fn top_k_keeps_hottest_paths_per_source() {
        let mut planner = planner_with(1000, vec![
            (path(1, "hot"), 80),
            (path(1, "warm"), 40),
            (path(1, "rare"), 10),
        ]);
        planner.policy.max_direct_columns = 2;
        let layout = planner.build().expect("top-k paths should be extracted");
        assert_eq!(layout.direct_paths.len(), 2);
        assert!(layout.contains(1, "hot"));
        assert!(layout.contains(1, "warm"));
        assert!(!layout.contains(1, "rare"));
    }

    #[test]
    fn incomplete_retained_statistics_still_build_layout() {
        let mut planner = planner_with(100, vec![(path(1, "hot"), 80)]);
        planner.statistics_complete = false;
        let layout = planner.build().expect("retained heavy hitter is usable");
        assert!(layout.contains(1, "hot"));
    }
}
