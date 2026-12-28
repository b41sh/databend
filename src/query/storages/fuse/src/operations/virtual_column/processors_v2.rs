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

//! Stages 2 and 3 of `REFRESH VIRTUAL COLUMN` for shredded Parquet Variant
//! sidecars (`virtual_column_format = 'variant'`). Stage 1 is the shared
//! `VirtualColumnRefreshSource`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use databend_common_base::base::Progress;
use databend_common_catalog::table_context::TableContext;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::BlockMetaInfo;
use databend_common_expression::BlockMetaInfoDowncast;
use databend_common_expression::DataBlock;
use databend_common_expression::TableSchemaRef;
use databend_common_expression::local_block_meta_serde;
use databend_common_metrics::storage::metrics_inc_block_virtual_column_write_bytes;
use databend_common_metrics::storage::metrics_inc_block_virtual_column_write_milliseconds;
use databend_common_metrics::storage::metrics_inc_block_virtual_column_write_nums;
use databend_common_pipeline_transforms::processors::AsyncTransform;
use databend_common_pipeline_transforms::processors::BlockMetaTransform;
use databend_common_pipeline_transforms::processors::UnknownMode;
use databend_storages_common_table_meta::meta::TableMetaTimestamps;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use opendal::Operator;

use super::processors::VirtualColumnRefreshInput;
use super::processors::decode_refresh_input;
use super::processors::log_sidecar_progress;
use crate::FuseStorageFormat;
use crate::io::BlockReader;
use crate::io::TableMetaLocationGenerator;
use crate::io::VirtualColumnStateV2;
use crate::io::VirtualWritePlanV2;
use crate::io::WriteSettings;
use crate::io::write_data;
use crate::operations::BlockMetaIndex;
use crate::operations::MutationLogEntry;
use crate::operations::MutationLogs;

pub struct BuiltVirtualColumnSidecarV2 {
    pub index: BlockMetaIndex,
    /// The location of the source block when its sidecar was built.
    pub block_location: String,
    pub state: VirtualColumnStateV2,
}

local_block_meta_serde!(BuiltVirtualColumnSidecarV2);
#[typetag::serde(name = "built_virtual_column_sidecar_v2")]
impl BlockMetaInfo for BuiltVirtualColumnSidecarV2 {}
impl std::fmt::Debug for BuiltVirtualColumnSidecarV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BuiltVirtualColumnSidecarV2")
    }
}

/// Stage 2 (Sync CPU): decodes a source block and shreds it into a sidecar of
/// the layout planned for its segment.
pub struct BuildVirtualColumnV2Transform {
    scan_progress: Arc<Progress>,
    block_reader: Arc<BlockReader>,
    storage_format: FuseStorageFormat,
    /// The schema of the decoded source blocks: the Variant source columns.
    source_schema: TableSchemaRef,
    template: Option<VirtualWritePlanV2>,
    write_settings: WriteSettings,
    segment_layouts: Arc<HashMap<usize, Arc<VirtualLayoutV2>>>,
    location_generator: TableMetaLocationGenerator,
    table_meta_timestamps: Option<TableMetaTimestamps>,
}

impl BuildVirtualColumnV2Transform {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        ctx: Arc<dyn TableContext>,
        block_reader: Arc<BlockReader>,
        storage_format: FuseStorageFormat,
        source_schema: TableSchemaRef,
        write_settings: WriteSettings,
        segment_layouts: Arc<HashMap<usize, Arc<VirtualLayoutV2>>>,
        location_generator: TableMetaLocationGenerator,
        table_meta_timestamps: Option<TableMetaTimestamps>,
    ) -> Self {
        Self {
            scan_progress: ctx.get_scan_progress(),
            block_reader,
            storage_format,
            source_schema,
            template: None,
            write_settings,
            segment_layouts,
            location_generator,
            table_meta_timestamps,
        }
    }
}

impl BlockMetaTransform<VirtualColumnRefreshInput> for BuildVirtualColumnV2Transform {
    const UNKNOWN_MODE: UnknownMode = UnknownMode::Pass;
    const NAME: &'static str = "BuildVirtualColumnV2Transform";

    fn transform(&mut self, input: VirtualColumnRefreshInput) -> Result<Vec<DataBlock>> {
        let (index, block_meta, block) = decode_refresh_input(
            &self.block_reader,
            &self.storage_format,
            &self.scan_progress,
            input,
        )?;
        let layout = self
            .segment_layouts
            .get(&index.segment_idx)
            .ok_or_else(|| {
                ErrorCode::Internal(format!(
                    "No shredded virtual column layout planned for segment {}",
                    index.segment_idx
                ))
            })?
            .clone();

        let plan = match &self.template {
            Some(plan) if plan.matches(&layout) => plan,
            _ => self
                .template
                .insert(VirtualWritePlanV2::try_create(&self.source_schema, layout)?),
        };
        let mut builder = plan.builder();
        builder.add_block(&block)?;
        // Only buffers referenced by long byte views remain pinned while encoding.
        drop(block);
        let state = builder.finalize(
            &self.write_settings,
            &self.location_generator,
            self.table_meta_timestamps,
        )?;
        Ok(vec![DataBlock::empty_with_meta(Box::new(
            BuiltVirtualColumnSidecarV2 {
                index,
                block_location: block_meta.location.0.clone(),
                state,
            },
        ))])
    }
}

/// Stage 3 (Async I/O): uploads shredded sidecars and emits `MutationLogs`
/// that attach them to their blocks.
pub struct WriteVirtualColumnV2Transform {
    operator: Operator,
    processed: Arc<AtomicUsize>,
    total_blocks: usize,
}

impl WriteVirtualColumnV2Transform {
    pub fn create(operator: Operator, processed: Arc<AtomicUsize>, total_blocks: usize) -> Self {
        Self {
            operator,
            processed,
            total_blocks,
        }
    }
}

#[async_trait::async_trait]
impl AsyncTransform for WriteVirtualColumnV2Transform {
    const NAME: &'static str = "WriteVirtualColumnV2Transform";

    async fn transform(&mut self, block: DataBlock) -> Result<DataBlock> {
        let built = block
            .get_owned_meta()
            .and_then(BuiltVirtualColumnSidecarV2::downcast_from)
            .ok_or_else(|| ErrorCode::Internal("Missing BuiltVirtualColumnSidecarV2 meta"))?;
        let BuiltVirtualColumnSidecarV2 {
            index,
            block_location,
            state,
        } = built;

        let start = Instant::now();
        let file_size = state.meta.file_size;
        write_data(state.data, &self.operator, &state.meta.location.0).await?;
        metrics_inc_block_virtual_column_write_nums(1);
        metrics_inc_block_virtual_column_write_bytes(file_size);
        metrics_inc_block_virtual_column_write_milliseconds(start.elapsed().as_millis() as u64);
        log_sidecar_progress(&self.processed, self.total_blocks);

        Ok(DataBlock::from(MutationLogs {
            entries: vec![MutationLogEntry::AttachVirtualBlockV2 {
                index,
                block_location,
                virtual_block_meta: Box::new(state.meta),
            }],
            ..Default::default()
        }))
    }
}
