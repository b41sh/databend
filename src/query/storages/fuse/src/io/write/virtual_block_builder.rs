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
use databend_storages_common_table_meta::meta::TableMetaTimestamps;
use databend_storages_common_table_meta::meta::VirtualLayout;
use parking_lot::Mutex;

use super::JsonPathStatisticsBuilder;
use super::VirtualColumnBuilder;
use super::VirtualColumnLayoutPlanner;
use super::VirtualColumnState;
use super::VirtualLayoutPolicy;
use super::WriteSettings;
use crate::FuseTable;
use crate::io::TableMetaLocationGenerator;
use crate::operations::virtual_column_source_fields;

/// Builds the shredded sidecars of the blocks that a compaction or a recluster
/// writes. A maintenance writer owns one output block, not a whole segment.
///
/// The layout is planned from the first output block that has something to
/// shred and shared by the builders cloned from this one, so that the blocks
/// one task writes into a segment share an entry of its layout table, as the
/// blocks of a refreshed segment do. Any layout shreds any value without loss:
/// what it does not describe stays in the residual values, until
/// `REFRESH VIRTUAL COLUMN ... OVERWRITE` plans a new one.
#[derive(Clone)]
pub struct VirtualBlockBuilder {
    schema: TableSchemaRef,
    offsets: Vec<usize>,
    policy: VirtualLayoutPolicy,
    batches: Vec<DataBlock>,
    layout: Arc<Mutex<Option<Arc<VirtualLayout>>>>,
}

impl VirtualBlockBuilder {
    pub(crate) fn for_block_write(
        table: &FuseTable,
        schema: TableSchemaRef,
        kind: MutationKind,
    ) -> (Option<Self>, Option<JsonPathStatisticsBuilder>) {
        // Column-oriented segments cannot persist virtual block metadata.
        if !table.enable_virtual_column() || table.is_column_oriented() {
            return (None, None);
        }
        if !matches!(kind, MutationKind::Compact | MutationKind::Recluster) {
            let policy = table.legacy_virtual_column_layout_policy();
            return (
                None,
                JsonPathStatisticsBuilder::try_create(schema, policy).ok(),
            );
        }
        let (schema, offsets) = virtual_column_source_fields(&schema);
        let builder = (!offsets.is_empty()).then(|| Self {
            schema,
            offsets,
            policy: table.virtual_layout_policy(),
            batches: Vec::new(),
            layout: Arc::default(),
        });
        (builder, None)
    }

    /// Applies the layout planned for a rewrite task from the blocks it
    /// rewrites: the output blocks are written with the shredded layout of
    /// most of their rows, if it still fits the table. A rewrite keeps the
    /// data, so the layout fits it as well as it did. With no such layout, the
    /// first output block plans one.
    pub(crate) fn with_adaptive_layout(mut self, layout: Arc<VirtualColumnLayout>) -> Self {
        let hinted = layout.shredded.as_ref().filter(|shredded| {
            self.policy.allows(shredded)
                && shredded.validate().is_ok()
                && shredded.sources.iter().all(|source| {
                    self.schema
                        .fields()
                        .iter()
                        .any(|field| field.column_id() == source.source_column_id)
                })
        });
        if let Some(shredded) = hinted {
            // Not shared with the blocks of other tasks.
            self.layout = Arc::new(Mutex::new(Some(shredded.clone())));
        }
        self
    }

    pub(super) fn add_block(&mut self, block: &DataBlock) -> Result<()> {
        // Pin only the Variant buffers until this output block closes.
        let entries = self
            .offsets
            .iter()
            .map(|&i| block.get_by_offset(i).clone())
            .collect();
        self.batches.push(DataBlock::new(entries, block.num_rows()));
        Ok(())
    }

    pub(super) fn finalize_for_table(
        self,
        settings: &WriteSettings,
        generator: &TableMetaLocationGenerator,
        timestamps: Option<TableMetaTimestamps>,
    ) -> Result<Option<VirtualColumnState>> {
        let planned = self.layout.lock().clone();
        let layout = match planned {
            Some(layout) => layout,
            None => {
                // Planned without the lock: writers of other blocks may plan
                // at the same time, and the first one to finish is kept.
                let mut planner =
                    VirtualColumnLayoutPlanner::try_create(self.schema.clone(), self.policy)?;
                for batch in &self.batches {
                    planner.add_block(batch)?;
                }
                let Some(layout) = planner.build()? else {
                    return Ok(None);
                };
                self.layout
                    .lock()
                    .get_or_insert_with(|| Arc::new(layout))
                    .clone()
            }
        };
        let mut builder = VirtualColumnBuilder::try_create(self.schema, layout.clone())?;
        for batch in self.batches {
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
