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
use std::time::Instant;

use databend_common_catalog::plan::VirtualColumnLayout;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::DataBlock;
use databend_common_expression::TableSchemaRef;
use databend_common_metrics::storage::metrics_inc_block_virtual_column_write_bytes;
use databend_common_metrics::storage::metrics_inc_block_virtual_column_write_milliseconds;
use databend_common_metrics::storage::metrics_inc_block_virtual_column_write_nums;
use databend_storages_common_table_meta::meta::TableMetaTimestamps;
use databend_storages_common_table_meta::meta::VirtualBlockMeta;
use opendal::Operator;

use crate::io::TableMetaLocationGenerator;
use crate::io::VirtualSidecar;
use crate::io::VirtualWritePlan;
use crate::io::WriteSettings;
use crate::io::write_data;

/// Shreds a decoded Variant `DataBlock` into a `_vb_v3` sidecar of the
/// layout planned for its segment. `plan` caches the write plan of the last
/// layout: the blocks of a segment share one.
pub(crate) fn build_virtual_column_sidecar(
    plan: &mut Option<VirtualWritePlan>,
    source_schema: &TableSchemaRef,
    segment_layouts: &HashMap<usize, Arc<VirtualColumnLayout>>,
    segment_idx: usize,
    write_settings: &WriteSettings,
    location_generator: &TableMetaLocationGenerator,
    table_meta_timestamps: Option<TableMetaTimestamps>,
    block: DataBlock,
) -> Result<VirtualSidecar> {
    let layout = segment_layouts
        .get(&segment_idx)
        .and_then(|layout| layout.shredded.clone())
        .ok_or_else(|| {
            ErrorCode::Internal(format!(
                "No shredded virtual column layout planned for segment {segment_idx}"
            ))
        })?;
    let plan = match &*plan {
        Some(cached) if cached.matches(&layout) => cached,
        _ => plan.insert(VirtualWritePlan::try_create(source_schema, layout)?),
    };
    let mut builder = plan.builder();
    builder.add_block(&block)?;
    // Only buffers referenced by long byte views remain pinned while encoding.
    drop(block);
    builder.finalize(write_settings, location_generator, table_meta_timestamps)
}

/// Writes a serialized `_vb_v3` sidecar to object storage, records write
/// metrics, and returns the metadata to attach to its block.
#[async_backtrace::framed]
pub(crate) async fn write_virtual_column_sidecar(
    operator: &Operator,
    state: VirtualSidecar,
) -> Result<VirtualBlockMeta> {
    let start = Instant::now();
    write_data(state.data, operator, &state.meta.location.0).await?;
    metrics_inc_block_virtual_column_write_nums(1);
    metrics_inc_block_virtual_column_write_bytes(state.meta.file_size);
    metrics_inc_block_virtual_column_write_milliseconds(start.elapsed().as_millis() as u64);
    Ok(state.meta)
}

#[cfg(test)]
mod tests {
    use databend_common_expression::FromData;
    use databend_common_expression::TableDataType;
    use databend_common_expression::TableField;
    use databend_common_expression::TableSchema;
    use databend_common_expression::types::VariantType;
    use opendal::services::Memory;

    use super::*;
    use crate::io::VirtualColumnLayoutPlanner;
    use crate::io::VirtualLayoutPolicy;

    #[tokio::test(flavor = "multi_thread")]
    async fn test_build_and_write_virtual_column_sidecar() -> Result<()> {
        let schema = Arc::new(TableSchema::new(vec![TableField::new(
            "v",
            TableDataType::Variant,
        )]));
        let jb = |s: &str| s.parse::<jsonb::OwnedJsonb>().unwrap().to_vec();
        let block = DataBlock::new_from_columns(vec![VariantType::from_data(vec![
            jb(r#"{"a":1,"b":"x"}"#),
            jb(r#"{"a":2}"#),
        ])]);
        let mut planner =
            VirtualColumnLayoutPlanner::try_create(schema.clone(), VirtualLayoutPolicy::default())?;
        planner.add_block(&block)?;
        let layout = Arc::new(planner.build()?.unwrap());
        let layouts = HashMap::from([(
            0usize,
            Arc::new(VirtualColumnLayout {
                direct_paths: Vec::new(),
                shredded: Some(layout.clone()),
            }),
        )]);
        let generator = TableMetaLocationGenerator::new("1/200".to_string());
        let mut plan = None;
        let mut build = |segment_idx| {
            build_virtual_column_sidecar(
                &mut plan,
                &schema,
                &layouts,
                segment_idx,
                &WriteSettings::default(),
                &generator,
                None,
                block.clone(),
            )
        };

        let operator = Operator::new(Memory::default())?.finish();
        let meta = write_virtual_column_sidecar(&operator, build(0)?).await?;
        assert_eq!(meta.layout_fingerprint, layout.schema_fingerprint);
        // The sidecar of a clone is written under the prefix of the clone.
        assert!(meta.location.0.starts_with("1/200/_vb_v3/"));
        let stored = operator.read(&meta.location.0).await?;
        assert_eq!(stored.len() as u64, meta.file_size);

        // A segment without a planned layout.
        assert!(build(1).is_err());
        Ok(())
    }
}
