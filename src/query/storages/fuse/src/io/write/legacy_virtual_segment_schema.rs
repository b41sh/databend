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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::ColumnId;
use databend_storages_common_table_meta::meta::BlockMeta;
use databend_storages_common_table_meta::meta::LegacyBlockVirtualState;
use databend_storages_common_table_meta::meta::LegacyVirtualColumnMeta;
use databend_storages_common_table_meta::meta::LegacyVirtualColumnPathStatistics;
use databend_storages_common_table_meta::meta::LegacyVirtualSegmentColumnPath;
use databend_storages_common_table_meta::meta::LegacyVirtualSegmentPath;
use databend_storages_common_table_meta::meta::LegacyVirtualSegmentSchema;
use databend_storages_common_table_meta::meta::column_oriented_segment::VirtualBlockInput;

/// Collects virtual paths for one output segment.
///
/// Path indexes and direct column ids are deliberately assigned from scratch in
/// deterministic `(source_column_id, canonical_path)` order. Existing ids are
/// interpreted through their input schema, but are never reused.
#[derive(Default)]
pub struct LegacyVirtualSegmentSchemaBuilder {
    /// Paths grouped by source Variant column. `BTreeMap` makes schema and id
    /// assignment deterministic across block orderings.
    sources: BTreeMap<ColumnId, SourcePaths>,
}

#[derive(Default)]
struct SourcePaths {
    /// Canonical paths retained by metadata producers.
    paths: BTreeSet<String>,
}

impl LegacyVirtualSegmentSchemaBuilder {
    /// Registers paths actually referenced by one existing block by resolving
    /// the ids found in its direct metadata and path statistics through the old
    /// segment schema.
    pub fn add_existing_block(&mut self, block: &BlockMeta, schema: &LegacyVirtualSegmentSchema) {
        if let Some(meta) = &block.legacy_virtual_block_meta {
            for column_id in meta.virtual_column_metas.keys() {
                if let Some((source_column_id, path)) = schema.field_of_column_id(*column_id) {
                    let paths = &mut self.sources.entry(source_column_id).or_default().paths;
                    if !paths.contains(path.path.as_str()) {
                        paths.insert(path.path.clone());
                    }
                }
            }
        }
        if let Some(statistics) = &block.legacy_virtual_path_statistics {
            for (source_column_id, source) in statistics {
                let source_paths = self.sources.entry(*source_column_id).or_default();
                for (column_id, _) in &source.path_counts {
                    if let Some((path_source_column_id, path)) =
                        schema.field_of_column_id(*column_id)
                        && path_source_column_id == *source_column_id
                    {
                        if !source_paths.paths.contains(path.path.as_str()) {
                            source_paths.paths.insert(path.path.clone());
                        }
                    }
                }
            }
        }
    }

    /// Builds the deterministic output schema. `BTreeMap` iteration guarantees
    /// source ids and canonical paths are sorted; ids are assigned in that exact
    /// order, so path order and column-id order are identical and contiguous.
    pub fn build(self) -> Option<LegacyVirtualSegmentSchema> {
        let mut next_column_id = 0;
        // `BTreeMap` orders source ids and `BTreeSet<String>` orders canonical
        // paths lexicographically by their UTF-8 byte sequences.
        let column_paths = self
            .sources
            .into_iter()
            .map(
                |(source_column_id, source)| LegacyVirtualSegmentColumnPath {
                    source_column_id,
                    paths: source
                        .paths
                        .into_iter()
                        .map(|path| {
                            let column_id = next_column_id;
                            next_column_id += 1;
                            LegacyVirtualSegmentPath { path, column_id }
                        })
                        .collect(),
                },
            )
            .collect();
        let schema = LegacyVirtualSegmentSchema { column_paths };
        debug_assert!(
            schema
                .column_paths
                .windows(2)
                .all(|columns| { columns[0].source_column_id < columns[1].source_column_id })
        );
        debug_assert!(schema.column_paths.iter().all(|column| {
            column.paths.windows(2).all(|paths| {
                paths[0].path < paths[1].path && paths[0].column_id < paths[1].column_id
            })
        }));
        (!schema.is_empty()).then_some(schema)
    }
}

/// Builds one deterministic segment-local virtual schema and rewrites all block
/// metadata to use its newly assigned path indexes and direct column ids.
/// `virtual_inputs` must be aligned one-to-one with `blocks` and is consumed.
pub fn build_legacy_virtual_segment_schema(
    blocks: &mut [Arc<BlockMeta>],
    virtual_inputs: &mut [VirtualBlockInput],
) -> Result<Option<LegacyVirtualSegmentSchema>> {
    if blocks.len() != virtual_inputs.len() {
        return Err(ErrorCode::Internal(format!(
            "virtual metadata input count {} does not match block count {}",
            virtual_inputs.len(),
            blocks.len()
        )));
    }

    if virtual_inputs.iter().all(|input| match input {
        VirtualBlockInput::None | VirtualBlockInput::Draft(_) => true,
        VirtualBlockInput::Existing { schema, .. } => schema.is_none(),
    }) {
        virtual_inputs.fill(VirtualBlockInput::None);
        return Ok(None);
    }

    // 1. Consume each input descriptor and retain the existing segment schema
    // needed to decode old ids. New blocks have no legacy metadata.
    let input_schemas = virtual_inputs
        .iter_mut()
        .map(
            |input| match std::mem::replace(input, VirtualBlockInput::None) {
                VirtualBlockInput::None | VirtualBlockInput::Draft(_) => None,
                VirtualBlockInput::Existing { schema, .. } => schema,
            },
        )
        .collect::<Vec<_>>();

    // 2. Collect only paths referenced by surviving existing blocks. The
    // builder assigns fresh deterministic ids afterward.
    let mut builder = LegacyVirtualSegmentSchemaBuilder::default();
    for (block, schema) in blocks.iter().zip(&input_schemas) {
        if let Some(schema) = schema {
            builder.add_existing_block(block, schema);
        }
    }

    let output_schema = builder.build();
    let output_column_ids = output_schema.as_ref().map(build_output_column_id_map);

    // 3. Rewrite surviving existing blocks to use newly assigned segment-local
    // ids while preserving authoritative empty-path markers (`Some({})`).
    for (block, input_schema) in blocks.iter_mut().zip(input_schemas) {
        rewrite_existing_block(block, input_schema.as_deref(), output_column_ids.as_ref());
    }

    Ok(output_schema)
}

fn build_output_column_id_map(
    output_schema: &LegacyVirtualSegmentSchema,
) -> HashMap<(ColumnId, String), ColumnId> {
    output_schema
        .column_paths
        .iter()
        .flat_map(|source| {
            source
                .paths
                .iter()
                .map(move |path| ((source.source_column_id, path.path.clone()), path.column_id))
        })
        .collect()
}

fn rewrite_existing_block(
    block: &mut Arc<BlockMeta>,
    input_schema: Option<&LegacyVirtualSegmentSchema>,
    output_column_ids: Option<&HashMap<(ColumnId, String), ColumnId>>,
) {
    // Uninspected (`S0`) and authoritative 0-path (`S1`) blocks reference no
    // segment-local ids and survive regardless of input/output segment schemas.
    match block.legacy_virtual_state() {
        LegacyBlockVirtualState::Uninspected | LegacyBlockVirtualState::EmptyPaths => return,
        LegacyBlockVirtualState::PathStatsOnly(_) | LegacyBlockVirtualState::Sidecar { .. } => {}
    }

    let (Some(input_schema), Some(output_column_ids)) = (input_schema, output_column_ids) else {
        // Without both original and output segment schemas, persisted ids cannot
        // be mapped to canonical paths or reassigned safely. Drop id-based
        // metadata and force footer-based sidecar reads.
        let block = Arc::make_mut(block);
        block.legacy_virtual_path_statistics = None;
        if let Some(meta) = &mut block.legacy_virtual_block_meta {
            meta.virtual_column_metas.clear();
            meta.virtual_columns_complete = false;
        }
        return;
    };

    let block = Arc::make_mut(block);
    if let Some(old_statistics) = std::mem::take(&mut block.legacy_virtual_path_statistics) {
        let mut new_statistics = HashMap::with_capacity(old_statistics.len());
        for (source_column_id, source) in old_statistics {
            let mut path_statistics_complete = source.path_statistics_complete;
            let mut path_counts = Vec::with_capacity(source.path_counts.len());
            for (old_column_id, value_count) in source.path_counts {
                let Some((path_source_column_id, path)) =
                    input_schema.field_of_column_id(old_column_id)
                else {
                    path_statistics_complete = false;
                    continue;
                };
                if path_source_column_id != source_column_id {
                    path_statistics_complete = false;
                    continue;
                }
                let Some(new_column_id) = output_column_ids
                    .get(&(source_column_id, path.path.clone()))
                    .copied()
                else {
                    path_statistics_complete = false;
                    continue;
                };
                path_counts.push((new_column_id, value_count));
            }
            path_counts.sort_by_key(|(column_id, _)| *column_id);
            if !path_counts.is_empty() || !path_statistics_complete {
                new_statistics.insert(source_column_id, LegacyVirtualColumnPathStatistics {
                    path_statistics_complete,
                    path_counts,
                });
            }
        }
        block.legacy_virtual_path_statistics =
            (!new_statistics.is_empty()).then_some(new_statistics);
    }

    let Some(meta) = block.legacy_virtual_block_meta.as_mut() else {
        return;
    };
    let old_columns = std::mem::take(&mut meta.virtual_column_metas);
    let mut new_columns = HashMap::<ColumnId, LegacyVirtualColumnMeta>::new();
    for (old_column_id, column_meta) in old_columns {
        let path = input_schema
            .field_of_column_id(old_column_id)
            .map(|(source_column_id, path)| (source_column_id, path.path.clone()));
        let Some(new_column_id) = path.and_then(|key| output_column_ids.get(&key).copied()) else {
            meta.virtual_columns_complete = false;
            continue;
        };
        new_columns.insert(new_column_id, column_meta);
    }
    meta.virtual_column_metas = new_columns;
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use databend_common_expression::VIRTUAL_COLUMN_ID_START;
    use databend_storages_common_table_meta::meta::Compression;
    use databend_storages_common_table_meta::meta::LegacyVirtualBlockMeta;
    use databend_storages_common_table_meta::meta::LegacyVirtualColumnPathStatistics;
    use databend_storages_common_table_meta::meta::LegacyVirtualColumnPhysicalType;
    use databend_storages_common_table_meta::meta::LegacyVirtualSegmentColumnPath;
    use databend_storages_common_table_meta::meta::LegacyVirtualSegmentPath;
    use databend_storages_common_table_meta::meta::LegacyVirtualSegmentSchema;

    use super::*;

    fn dummy_column_meta() -> LegacyVirtualColumnMeta {
        LegacyVirtualColumnMeta {
            offset: 0,
            len: 8,
            num_values: 1,
            data_type: LegacyVirtualColumnPhysicalType::String.encode().0,
            extended_physical_type: None,
            column_stat: None,
        }
    }

    fn dummy_column_meta_with_offset(offset: u64) -> LegacyVirtualColumnMeta {
        LegacyVirtualColumnMeta {
            offset,
            ..dummy_column_meta()
        }
    }

    fn empty_block() -> Arc<BlockMeta> {
        let mut block = block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::new(),
            virtual_column_size: 0,
            virtual_location: (String::new(), 0),
            virtual_columns_complete: true,
        });
        Arc::make_mut(&mut block).legacy_virtual_block_meta = None;
        block
    }

    fn block_with_virtual(meta: LegacyVirtualBlockMeta) -> Arc<BlockMeta> {
        Arc::new(BlockMeta {
            row_count: 1,
            block_size: 1,
            file_size: 1,
            col_stats: HashMap::new(),
            col_metas: HashMap::new(),
            cluster_stats: None,
            partition_stats: None,
            location: (String::new(), 0),
            bloom_filter_index_location: None,
            bloom_filter_index_size: 0,
            inverted_index_size: None,
            inverted_index_metas: None,
            ngram_filter_index_size: None,
            vector_index_size: None,
            vector_index_location: None,
            vector_index_metas: None,
            spatial_index_size: None,
            spatial_index_location: None,
            spatial_stats: None,
            vector_stats: None,
            packed_vector_stats: None,
            legacy_virtual_path_statistics: None,
            virtual_block_meta: None,
            virtual_layout_empty: false,
            column_groups: Vec::new(),
            legacy_virtual_block_meta: Some(meta),
            compression: Compression::Lz4,
            create_on: None,
        })
    }

    fn schema_from_paths(
        source_column_id: ColumnId,
        paths: Vec<LegacyVirtualSegmentPath>,
    ) -> LegacyVirtualSegmentSchema {
        LegacyVirtualSegmentSchema {
            column_paths: vec![LegacyVirtualSegmentColumnPath {
                source_column_id,
                paths,
            }],
        }
    }

    fn path_stats(
        source_column_id: ColumnId,
        counts: &[(u32, u32)],
    ) -> HashMap<ColumnId, LegacyVirtualColumnPathStatistics> {
        HashMap::from([(source_column_id, LegacyVirtualColumnPathStatistics {
            path_statistics_complete: true,
            path_counts: counts.to_vec(),
        })])
    }

    #[test]
    fn insert_stats_only_assigns_local_indexes_without_column_ids() {
        let schema = schema_from_paths(1, vec![
            LegacyVirtualSegmentPath {
                path: "user.name".to_string(),
                column_id: 0,
            },
            LegacyVirtualSegmentPath {
                path: "user.email".to_string(),
                column_id: 1,
            },
        ]);
        let mut block = block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::new(),
            virtual_column_size: 0,
            virtual_location: (String::new(), 0),
            virtual_columns_complete: true,
        });
        Arc::make_mut(&mut block).legacy_virtual_path_statistics =
            Some(path_stats(1, &[(0, 10), (1, 4)]));
        let mut blocks = vec![block];
        let input = vec![Some(schema)];
        let output = build_legacy_virtual_segment_schema(
            &mut blocks,
            &mut input
                .into_iter()
                .map(|schema| VirtualBlockInput::Existing {
                    schema: schema.map(Arc::new),
                    layouts: None,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(output.column_paths.len(), 1);
        assert_eq!(output.column_paths[0].paths[0].path, "user.email");
        assert_eq!(output.column_paths[0].paths[0].column_id, 0);
        assert_eq!(output.column_paths[0].paths[1].path, "user.name");
        let meta = blocks[0].legacy_virtual_block_meta.as_ref().unwrap();
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts[0].0,
            0
        );
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts[0].1,
            4
        );
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts[1].0,
            1
        );
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts[1].1,
            10
        );
        assert!(meta.virtual_column_metas.is_empty());
    }

    #[test]
    fn delete_remaining_block_drops_deleted_paths_and_keeps_direct_column() {
        let remaining_schema = schema_from_paths(1, vec![
            LegacyVirtualSegmentPath {
                path: "user.city".to_string(),
                column_id: VIRTUAL_COLUMN_ID_START + 7,
            },
            LegacyVirtualSegmentPath {
                path: "user.name".to_string(),
                column_id: VIRTUAL_COLUMN_ID_START + 8,
            },
        ]);
        let mut blocks = vec![block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::from([(
                VIRTUAL_COLUMN_ID_START + 8,
                dummy_column_meta(),
            )]),
            virtual_column_size: 8,
            virtual_location: ("vb".to_string(), 0),
            virtual_columns_complete: true,
        })];
        Arc::make_mut(&mut blocks[0]).legacy_virtual_path_statistics =
            Some(path_stats(1, &[(VIRTUAL_COLUMN_ID_START + 7, 2)]));
        let input = vec![Some(remaining_schema)];
        let output = build_legacy_virtual_segment_schema(
            &mut blocks,
            &mut input
                .into_iter()
                .map(|schema| VirtualBlockInput::Existing {
                    schema: schema.map(Arc::new),
                    layouts: None,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(output.column_paths[0].paths.len(), 2);
        assert_eq!(output.column_paths[0].paths[0].path, "user.city");
        assert_eq!(output.column_paths[0].paths[0].column_id, 0);
        assert_eq!(output.column_paths[0].paths[1].path, "user.name");
        assert_eq!(output.column_paths[0].paths[1].column_id, 1);
        let meta = blocks[0].legacy_virtual_block_meta.as_ref().unwrap();
        assert!(meta.virtual_column_metas.contains_key(&1));
        assert!(
            !meta
                .virtual_column_metas
                .contains_key(&(VIRTUAL_COLUMN_ID_START + 8))
        );
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts,
            vec![(0, 2)]
        );
    }

    #[test]
    fn update_mixes_remaining_old_schema_with_replaced_temp_schema() {
        let remaining_schema = schema_from_paths(1, vec![
            LegacyVirtualSegmentPath {
                path: "user.age".to_string(),
                column_id: VIRTUAL_COLUMN_ID_START + 9,
            },
            LegacyVirtualSegmentPath {
                path: "user.name".to_string(),
                column_id: VIRTUAL_COLUMN_ID_START + 10,
            },
        ]);
        let replaced_schema = schema_from_paths(1, vec![LegacyVirtualSegmentPath {
            path: "user.email".to_string(),
            column_id: 0,
        }]);
        let remaining = block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::from([(
                VIRTUAL_COLUMN_ID_START + 10,
                dummy_column_meta(),
            )]),
            virtual_column_size: 8,
            virtual_location: ("old".to_string(), 0),
            virtual_columns_complete: true,
        });
        let replaced = block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::new(),
            virtual_column_size: 0,
            virtual_location: (String::new(), 0),
            virtual_columns_complete: true,
        });
        let mut blocks = vec![remaining, replaced];
        Arc::make_mut(&mut blocks[0]).legacy_virtual_path_statistics =
            Some(path_stats(1, &[(VIRTUAL_COLUMN_ID_START + 9, 3)]));
        Arc::make_mut(&mut blocks[1]).legacy_virtual_path_statistics =
            Some(path_stats(1, &[(0, 7)]));
        let input = vec![Some(remaining_schema), Some(replaced_schema)];
        let output = build_legacy_virtual_segment_schema(
            &mut blocks,
            &mut input
                .into_iter()
                .map(|schema| VirtualBlockInput::Existing {
                    schema: schema.map(Arc::new),
                    layouts: None,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();

        let paths = output.column_paths[0]
            .paths
            .iter()
            .map(|path| (path.path.as_str(), path.column_id))
            .collect::<Vec<_>>();
        assert_eq!(paths, vec![
            ("user.age", 0),
            ("user.email", 1),
            ("user.name", 2)
        ]);

        let remaining_meta = blocks[0].legacy_virtual_block_meta.as_ref().unwrap();
        assert!(remaining_meta.virtual_column_metas.contains_key(&2));
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts,
            vec![(0, 3)]
        );

        let replaced_meta = blocks[1].legacy_virtual_block_meta.as_ref().unwrap();
        assert!(replaced_meta.virtual_column_metas.is_empty());
        assert_eq!(
            blocks[1].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts[0].0,
            1
        );
        assert_eq!(
            blocks[1].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts[0].1,
            7
        );
    }

    #[test]
    fn recluster_direct_columns_are_dense_and_local() {
        let schema = schema_from_paths(1, vec![LegacyVirtualSegmentPath {
            path: "user.name".to_string(),
            column_id: VIRTUAL_COLUMN_ID_START + 3,
        }]);
        let mut blocks = vec![block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::from([(
                VIRTUAL_COLUMN_ID_START + 3,
                dummy_column_meta(),
            )]),
            virtual_column_size: 16,
            virtual_location: ("new".to_string(), 0),
            virtual_columns_complete: true,
        })];
        Arc::make_mut(&mut blocks[0]).legacy_virtual_path_statistics =
            Some(path_stats(1, &[(0, 12)]));
        let input = vec![Some(schema)];
        let output = build_legacy_virtual_segment_schema(
            &mut blocks,
            &mut input
                .into_iter()
                .map(|schema| VirtualBlockInput::Existing {
                    schema: schema.map(Arc::new),
                    layouts: None,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(output.column_paths[0].paths[0].column_id, 0);
        let meta = blocks[0].legacy_virtual_block_meta.as_ref().unwrap();
        assert!(meta.virtual_column_metas.contains_key(&0));
        assert_eq!(
            blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1].path_counts,
            Vec::<(ColumnId, u32)>::new()
        );
        assert!(
            !blocks[0].legacy_virtual_path_statistics.as_ref().unwrap()[&1]
                .path_statistics_complete
        );
    }

    #[test]
    fn conflicting_existing_column_ids_are_reassigned_by_path() {
        let old_id = VIRTUAL_COLUMN_ID_START + 5;
        let schemas = [
            schema_from_paths(1, vec![LegacyVirtualSegmentPath {
                path: "b".to_string(),
                column_id: old_id,
            }]),
            schema_from_paths(1, vec![LegacyVirtualSegmentPath {
                path: "a".to_string(),
                column_id: old_id,
            }]),
        ];
        let mut blocks = vec![
            block_with_virtual(LegacyVirtualBlockMeta {
                virtual_column_metas: HashMap::from([(old_id, dummy_column_meta_with_offset(22))]),
                virtual_column_size: 8,
                virtual_location: ("b".to_string(), 0),
                virtual_columns_complete: true,
            }),
            block_with_virtual(LegacyVirtualBlockMeta {
                virtual_column_metas: HashMap::from([(old_id, dummy_column_meta_with_offset(11))]),
                virtual_column_size: 8,
                virtual_location: ("a".to_string(), 0),
                virtual_columns_complete: true,
            }),
        ];
        let mut inputs = schemas
            .into_iter()
            .map(|schema| VirtualBlockInput::Existing {
                schema: Some(Arc::new(schema)),
                layouts: None,
            })
            .collect::<Vec<_>>();

        let output = build_legacy_virtual_segment_schema(&mut blocks, &mut inputs)
            .unwrap()
            .unwrap();

        assert_eq!(
            output.column_paths[0]
                .paths
                .iter()
                .map(|path| (path.path.as_str(), path.column_id))
                .collect::<Vec<_>>(),
            vec![("a", 0), ("b", 1)]
        );
        assert_eq!(
            blocks[0]
                .legacy_virtual_block_meta
                .as_ref()
                .unwrap()
                .virtual_column_metas[&1]
                .offset,
            22
        );
        assert_eq!(
            blocks[1]
                .legacy_virtual_block_meta
                .as_ref()
                .unwrap()
                .virtual_column_metas[&0]
                .offset,
            11
        );
    }

    #[test]
    fn empty_and_misaligned_inputs_are_handled() {
        let mut blocks = vec![empty_block()];
        let err = build_legacy_virtual_segment_schema(&mut blocks, &mut []).unwrap_err();
        assert!(err.message().contains("does not match block count"));

        let mut inputs = vec![VirtualBlockInput::None];
        assert!(
            build_legacy_virtual_segment_schema(&mut blocks, &mut inputs)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn authoritative_empty_paths_survive_rewrites() {
        let mut empty_paths = empty_block();
        Arc::make_mut(&mut empty_paths).legacy_virtual_path_statistics = Some(HashMap::new());
        let mut unknown_ids = empty_block();
        Arc::make_mut(&mut unknown_ids).legacy_virtual_path_statistics =
            Some(path_stats(1, &[(999, 3)]));
        let schema = Arc::new(schema_from_paths(1, vec![LegacyVirtualSegmentPath {
            path: "k".to_string(),
            column_id: 0,
        }]));

        // 1. No path is left: statistics with stale ids are dropped.
        let mut blocks = vec![empty_paths.clone(), unknown_ids];
        let mut inputs = vec![
            VirtualBlockInput::Existing {
                schema: None,
                layouts: None,
            },
            VirtualBlockInput::Existing {
                schema: Some(schema.clone()),
                layouts: None,
            },
        ];
        assert!(
            build_legacy_virtual_segment_schema(&mut blocks, &mut inputs)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            blocks[0].legacy_virtual_state(),
            LegacyBlockVirtualState::EmptyPaths
        );
        assert!(blocks[1].legacy_virtual_path_statistics.is_none());

        // 2. Next to a block with paths, whether or not its own segment had a schema.
        let sidecar = block_with_virtual(LegacyVirtualBlockMeta {
            virtual_column_metas: HashMap::from([(0, dummy_column_meta())]),
            virtual_column_size: 64,
            virtual_location: ("1/_vb_v2/k.parquet".to_string(), 0),
            virtual_columns_complete: true,
        });
        let mut blocks = vec![sidecar, empty_paths.clone(), empty_paths];
        let mut inputs = vec![
            VirtualBlockInput::Existing {
                schema: Some(schema.clone()),
                layouts: None,
            },
            VirtualBlockInput::Existing {
                schema: None,
                layouts: None,
            },
            VirtualBlockInput::Existing {
                schema: Some(schema),
                layouts: None,
            },
        ];
        let output = build_legacy_virtual_segment_schema(&mut blocks, &mut inputs)
            .unwrap()
            .unwrap();
        assert_eq!(output.column_paths[0].paths[0].path, "k");
        assert!(blocks[0].legacy_virtual_block_meta.is_some());
        for block in &blocks[1..] {
            assert_eq!(
                block.legacy_virtual_state(),
                LegacyBlockVirtualState::EmptyPaths
            );
        }
    }
}
