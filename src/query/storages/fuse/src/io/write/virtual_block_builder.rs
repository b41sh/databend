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

use std::sync::Arc;

use databend_common_catalog::plan::VirtualColumnLayout;
use databend_common_catalog::table::Table;
use databend_common_exception::Result;
use databend_common_expression::DataBlock;
use databend_common_expression::TableSchemaRef;
use databend_common_sql::executor::physical_plans::MutationKind;
use databend_storages_common_table_meta::meta::DraftVirtualBlockMeta;
use databend_storages_common_table_meta::meta::Location;
use databend_storages_common_table_meta::meta::TableMetaTimestamps;
use databend_storages_common_table_meta::meta::VirtualLayout;
use parking_lot::Mutex;

use super::JsonPathStatisticsBuilder;
use super::LegacyVirtualColumnBuilder;
use super::VirtualColumnBuilder;
use super::VirtualColumnFormat;
use super::VirtualColumnLayoutPlanner;
use super::VirtualColumnState;
use super::VirtualLayoutPolicy;
use super::WriteSettings;
use crate::FuseTable;
use crate::io::TableMetaLocationGenerator;
use crate::operations::virtual_column_source_fields;

/// A maintenance writer owns one output block, not a whole segment. A legacy
/// path layout cannot describe list elements or the dominant scalar kinds.
///
/// The shredded layout is planned from the first output block that has
/// something to shred and shared by the builders cloned from this one, so
/// that the blocks one task writes into a segment share an entry of its
/// layout table, as the blocks of a refreshed segment do. Any layout shreds
/// any value without loss: what it does not describe stays in the residual
/// values, until `REFRESH VIRTUAL COLUMN ... OVERWRITE` plans a new one.
#[derive(Clone)]
pub enum VirtualBlockBuilder {
    Legacy(Box<LegacyVirtualColumnBuilder>),
    Variant {
        schema: TableSchemaRef,
        offsets: Vec<usize>,
        policy: VirtualLayoutPolicy,
        batches: Vec<DataBlock>,
        layout: Arc<Mutex<Option<Arc<VirtualLayout>>>>,
    },
}

impl VirtualBlockBuilder {
    pub(crate) fn for_block_write(
        table: &FuseTable,
        schema: TableSchemaRef,
        kind: MutationKind,
    ) -> (Option<Self>, Option<JsonPathStatisticsBuilder>) {
        // Column-oriented segments cannot persist virtual block metadata.
        if !table.enable_virtual_column()
            || (table.virtual_column_format() == VirtualColumnFormat::Variant
                && table.is_column_oriented())
        {
            return (None, None);
        }
        let policy = table.legacy_virtual_column_layout_policy();
        match (table.virtual_column_format(), kind) {
            (
                VirtualColumnFormat::Legacy,
                MutationKind::Recluster | MutationKind::Compact | MutationKind::Refresh,
            ) => (
                LegacyVirtualColumnBuilder::try_create(schema, policy)
                    .ok()
                    .map(|b| Self::Legacy(Box::new(b))),
                None,
            ),
            (VirtualColumnFormat::Variant, MutationKind::Compact | MutationKind::Recluster) => {
                let (schema, offsets) = virtual_column_source_fields(&schema);
                let builder = (!offsets.is_empty()).then(|| Self::Variant {
                    schema,
                    offsets,
                    policy: table.virtual_layout_policy(),
                    batches: Vec::new(),
                    layout: Arc::default(),
                });
                (builder, None)
            }
            _ => (
                None,
                JsonPathStatisticsBuilder::try_create(schema, policy).ok(),
            ),
        }
    }

    /// Applies the layout planned for a rewrite task from the blocks it
    /// rewrites. A shredded builder writes the output blocks of the task with
    /// the shredded layout of most of their rows, if it still fits the table:
    /// a rewrite keeps the data, so the layout fits it as well as it did. With
    /// no such layout, the first output block plans one.
    pub(crate) fn with_adaptive_layout(self, layout: Arc<VirtualColumnLayout>) -> Self {
        match self {
            // A layout that only carries a shredded layout plans no legacy path.
            Self::Legacy(builder) if layout.direct_paths.is_empty() => Self::Legacy(builder),
            Self::Legacy(builder) => Self::Legacy(Box::new(builder.with_adaptive_layout(layout))),
            Self::Variant {
                schema,
                offsets,
                policy,
                batches,
                layout: planned,
            } => {
                let hinted = layout.shredded.as_ref().filter(|shredded| {
                    shredded.leaf_count as usize <= policy.max_leaves
                        && shredded.validate().is_ok()
                        && shredded.sources.iter().all(|source| {
                            schema
                                .fields()
                                .iter()
                                .any(|field| field.column_id() == source.source_column_id)
                        })
                });
                Self::Variant {
                    schema,
                    offsets,
                    policy,
                    batches,
                    // Not shared with the blocks of other tasks.
                    layout: match hinted {
                        Some(shredded) => Arc::new(Mutex::new(Some(shredded.clone()))),
                        None => planned,
                    },
                }
            }
        }
    }

    pub(super) fn add_block(&mut self, block: &DataBlock) -> Result<()> {
        match self {
            Self::Legacy(builder) => builder.add_block(block),
            Self::Variant {
                offsets, batches, ..
            } => {
                // Pin only the Variant buffers until this output block closes.
                let entries = offsets
                    .iter()
                    .map(|&i| block.get_by_offset(i).clone())
                    .collect();
                batches.push(DataBlock::new(entries, block.num_rows()));
                Ok(())
            }
        }
    }

    pub(super) fn finalize_for_table(
        self,
        settings: &WriteSettings,
        location: &Location,
        generator: &TableMetaLocationGenerator,
        timestamps: Option<TableMetaTimestamps>,
    ) -> Result<Option<VirtualColumnState>> {
        let (schema, policy, batches, shared) = match self {
            Self::Legacy(mut builder) => {
                return builder
                    .finalize_for_table(settings, location, generator, timestamps)
                    .map(Some);
            }
            Self::Variant {
                schema,
                policy,
                batches,
                layout,
                ..
            } => (schema, policy, batches, layout),
        };
        let planned = shared.lock().clone();
        let layout = match planned {
            Some(layout) => layout,
            None => {
                // Planned without the lock: writers of other blocks may plan
                // at the same time, and the first one to finish is kept.
                let mut planner = VirtualColumnLayoutPlanner::try_create(schema.clone(), policy)?;
                for batch in &batches {
                    planner.add_block(batch)?;
                }
                let Some(layout) = planner.build()? else {
                    return Ok(None);
                };
                shared
                    .lock()
                    .get_or_insert_with(|| Arc::new(layout))
                    .clone()
            }
        };
        let mut builder = VirtualColumnBuilder::try_create(schema, layout.clone())?;
        for batch in batches {
            builder.add_block(&batch)?;
        }
        let state = builder.finalize(settings, generator, timestamps)?;
        Ok(Some(VirtualColumnState {
            data: state.data,
            draft_virtual_block_meta: DraftVirtualBlockMeta {
                shredded: Some(Box::new((state.meta, layout))),
                virtual_columns: None,
                path_statistics: None,
            },
        }))
    }
}
