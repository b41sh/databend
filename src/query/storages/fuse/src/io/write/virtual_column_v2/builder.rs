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

use arrow_array::RecordBatch;
use arrow_buffer::BooleanBufferBuilder;
use arrow_schema::SchemaRef;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::BlockEntry;
use databend_common_expression::DataBlock;
use databend_common_expression::ScalarRef;
use databend_common_expression::TableSchemaRef;
use databend_storages_common_table_meta::meta::TableMetaTimestamps;
use databend_storages_common_table_meta::meta::VirtualBlockMetaV2;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualLeafMetasV2;
use log::info;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_writer::ArrowWriterOptions;
use parquet::file::metadata::ParquetMetaData;
use parquet::file::properties::EnabledStatistics;
use parquet::file::properties::WriterProperties;

use super::columns::NodeColumns;
use super::columns::finish_node;
use super::columns::finish_nulls;
use super::layout::layout_fingerprint;
use super::leaf_meta::LeafCounts;
use super::leaf_meta::leaf_metas;
use super::schema::node_children;
use super::schema::sidecar_schema;
use super::shredder::ShredPlan;
use super::shredder::WalkState;
use super::shredder::append_typed_missing;
use crate::io::TableMetaLocationGenerator;
use crate::io::WriteSettings;
use crate::io::write::virtual_column::extract_variant_fields;
use crate::io::write::virtual_column::fast_variant_column;

/// A serialized shredded sidecar and its block metadata.
#[derive(Debug, Clone)]
pub struct VirtualColumnStateV2 {
    pub data: opendal::Buffer,
    /// Its `layout_index` is 0 until the segment that owns the block sets
    /// the index of the layout in its layout table.
    pub meta: VirtualBlockMetaV2,
}

/// The root of one source in the sidecar, and where the source is in the
/// blocks given to the builder.
struct SourceRoot {
    root: u32,
    offset: usize,
    /// False for a SQL NULL row.
    validity: BooleanBufferBuilder,
}

/// Writes the rows of a block as a shredded Parquet Variant sidecar of a
/// segment layout.
///
/// Shredding and Parquet encoding are CPU work: call it from a synchronous
/// processor, not on the IO runtime.
pub struct VirtualColumnBuilderV2 {
    layout: Arc<VirtualLayoutV2>,
    schema: SchemaRef,
    plan: ShredPlan,
    columns: Vec<NodeColumns>,
    sources: Vec<SourceRoot>,
    walk: WalkState,
    rows: u64,
    /// Rows kept whole in the root `value`, because they could not be walked.
    fallback_rows: u64,
}

impl VirtualColumnBuilderV2 {
    /// `schema` is the schema of the blocks given to [`Self::add_block`]; it
    /// must have every source of `layout`.
    pub fn try_create(schema: TableSchemaRef, layout: Arc<VirtualLayoutV2>) -> Result<Self> {
        layout.validate()?;
        if layout.schema_fingerprint != layout_fingerprint(&layout) {
            return Err(ErrorCode::StorageOther(
                "Invalid virtual column layout: the fingerprint does not match",
            ));
        }
        let (fields, offsets) = extract_variant_fields(&schema);
        let sources = layout
            .sources
            .iter()
            .map(|source| {
                let index = fields
                    .iter()
                    .position(|field| field.column_id == source.source_column_id)
                    .ok_or_else(|| {
                        ErrorCode::VirtualColumnError(format!(
                            "Virtual column source {} is not a variant column of the table",
                            source.source_column_id
                        ))
                    })?;
                Ok(SourceRoot {
                    root: source.root_node,
                    offset: offsets[index],
                    validity: BooleanBufferBuilder::new(0),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let schema = sidecar_schema(&layout)?;
        let plan = ShredPlan::new(&layout, node_children(&layout))?;
        let columns = layout
            .nodes
            .iter()
            .map(|node| NodeColumns::new(&node.shape))
            .collect();
        Ok(Self {
            layout,
            schema,
            plan,
            columns,
            sources,
            walk: WalkState::default(),
            rows: 0,
            fallback_rows: 0,
        })
    }

    pub fn add_block(&mut self, block: &DataBlock) -> Result<()> {
        let num_rows = block.num_rows();
        let Self {
            plan,
            columns,
            sources,
            walk,
            fallback_rows,
            ..
        } = self;
        let mut rows = SourceRows {
            plan,
            columns,
            walk,
            fallback_rows,
        };
        for source in sources.iter_mut() {
            let entry = block.get_by_offset(source.offset);
            if let Some((column, validity)) = fast_variant_column(entry) {
                for (row, doc) in column.iter().enumerate() {
                    let doc = validity
                        .is_none_or(|validity| validity.get_bit(row))
                        .then_some(doc);
                    rows.add(source, doc, 1)?;
                }
            } else if let BlockEntry::Const(scalar, _, len) = entry {
                // A constant row is walked once.
                match scalar.as_ref() {
                    ScalarRef::Variant(doc) => rows.add(source, Some(doc), *len)?,
                    ScalarRef::Null => rows.add(source, None, *len)?,
                    _ => return Err(not_variant()),
                }
            } else {
                for row in 0..num_rows {
                    match entry.index(row) {
                        Some(ScalarRef::Variant(doc)) => rows.add(source, Some(doc), 1)?,
                        Some(ScalarRef::Null) => rows.add(source, None, 1)?,
                        _ => return Err(not_variant()),
                    }
                }
            }
        }
        self.rows += num_rows as u64;
        Ok(())
    }

    /// Writes the sidecar of the rows added so far.
    pub fn finalize(
        self,
        write_settings: &WriteSettings,
        location_generator: &TableMetaLocationGenerator,
        table_meta_timestamps: Option<TableMetaTimestamps>,
    ) -> Result<VirtualColumnStateV2> {
        if self.rows == 0 {
            return Err(ErrorCode::Internal(
                "Cannot write a virtual column sidecar without rows",
            ));
        }
        let Self {
            layout,
            schema,
            plan,
            mut columns,
            sources,
            walk,
            rows,
            fallback_rows,
            ..
        } = self;

        // Counted before the arrays take the buffers.
        let counts = leaf_counts(&layout, &columns);
        let arrays = sources
            .into_iter()
            .zip(schema.fields().iter())
            .map(|(mut source, field)| {
                let nulls = finish_nulls(&mut source.validity);
                finish_node(
                    &mut columns,
                    &plan.children,
                    source.root,
                    field.data_type(),
                    nulls,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        drop(columns);
        let batch = RecordBatch::try_new(schema.clone(), arrays)?;
        let (payload, file_meta) = write_parquet(schema, &batch, write_settings)?;
        drop(batch);

        let leaves = leaf_metas(&file_meta, counts)?;
        let location =
            location_generator.gen_table_virtual_variant_block_location(table_meta_timestamps);
        let file_size = payload.len() as u64;
        print_sidecar_schema(
            &location,
            rows,
            fallback_rows,
            file_size,
            &layout,
            &file_meta,
            &leaves,
        );
        info!(
            "Generated shredded virtual column sidecar {}: rows={}, unshredded_rows={}, leaves={}, bytes={}",
            location, rows, fallback_rows, layout.leaf_count, file_size
        );
        Ok(VirtualColumnStateV2 {
            data: opendal::Buffer::from(payload),
            meta: VirtualBlockMetaV2 {
                layout_index: 0,
                location: (location, 0),
                file_size,
                compression: write_settings.table_compression.into(),
                row_count: rows,
                leaves,
                authoritative_sources: Vec::new(),
                unshredded_rows: Some(fallback_rows),
                residual_key_hashes: Some(walk.seen_residual_keys.finish()),
            },
        })
    }
}

/// The columns that rows of every source are added to.
struct SourceRows<'s> {
    plan: &'s ShredPlan,
    columns: &'s mut [NodeColumns],
    walk: &'s mut WalkState,
    fallback_rows: &'s mut u64,
}

impl SourceRows<'_> {
    /// Adds `doc` to the columns of `source` `repeat` times; `None` is a SQL
    /// NULL row.
    fn add(&mut self, source: &mut SourceRoot, doc: Option<&[u8]>, repeat: usize) -> Result<()> {
        let Some(doc) = doc else {
            for _ in 0..repeat {
                source.validity.append(false);
                self.columns[source.root as usize].value.push_null();
                append_typed_missing(self.plan, self.columns, source.root);
            }
            return Ok(());
        };
        if !self.walk.walk(self.plan, source.root, doc) {
            *self.fallback_rows += repeat as u64;
        }
        for _ in 0..repeat {
            source.validity.append(true);
            self.walk.apply(self.plan, self.columns, doc)?;
        }
        Ok(())
    }
}

/// The non-null values of each leaf, and the min and max of the typed leaves
/// whose `value` leaf holds nothing but JSON nulls, which are then exact for
/// the values of the path that are not null.
fn leaf_counts(layout: &VirtualLayoutV2, columns: &[NodeColumns]) -> LeafCounts {
    let mut non_null = vec![0; layout.leaf_count as usize];
    let mut typed_stats = Vec::new();
    let mut json_null_only = Vec::new();
    for (node, columns) in layout.nodes.iter().zip(columns) {
        let residual = columns.value.non_null();
        non_null[node.value_leaf as usize] = residual;
        if let Some(leaf) = node.typed_value_leaf {
            non_null[leaf as usize] = columns.typed_non_null().unwrap_or(0);
            if columns.residual_non_json_null == 0 {
                if let Some((min, max)) = columns.typed_min_max() {
                    typed_stats.push((leaf, min, max, residual > 0));
                } else if residual > 0 {
                    // Strings and all-null batches may have no min/max.
                    json_null_only.push(leaf);
                }
            }
        }
    }
    typed_stats.sort_by_key(|(leaf, ..)| *leaf);
    json_null_only.sort_unstable();
    LeafCounts {
        non_null,
        typed_stats,
        json_null_only,
    }
}

/// Writes `batch` as a Parquet file of one row group, without statistics or
/// the Arrow schema, which the layout determines.
fn write_parquet(
    schema: SchemaRef,
    batch: &RecordBatch,
    write_settings: &WriteSettings,
) -> Result<(Vec<u8>, ParquetMetaData)> {
    let mut properties = WriterProperties::builder()
        .set_compression(write_settings.table_compression.into())
        .set_max_row_group_row_count(Some(usize::MAX))
        .set_statistics_enabled(EnabledStatistics::None)
        .set_bloom_filter_enabled(false)
        .set_dictionary_enabled(write_settings.enable_parquet_dictionary);
    if let Some(rows) = write_settings.data_page_rows {
        properties = properties.set_data_page_row_count_limit(rows);
    }
    if let Some(bytes) = write_settings.data_page_bytes {
        properties = properties.set_data_page_size_limit(bytes);
    }
    let options = ArrowWriterOptions::new()
        .with_properties(properties.build())
        .with_skip_arrow_metadata(true);
    let mut payload = Vec::new();
    let mut writer = ArrowWriter::try_new_with_options(&mut payload, schema, options)?;
    writer.write(batch)?;
    let file_meta = writer.close()?;
    Ok((payload, file_meta))
}

// Temporary VC_DIAG: prints the physical Parquet schema of a sidecar and the
// type and size of every leaf column chunk.
fn print_sidecar_schema(
    location: &str,
    rows: u64,
    fallback_rows: u64,
    file_size: u64,
    layout: &VirtualLayoutV2,
    file_meta: &ParquetMetaData,
    leaves: &VirtualLeafMetasV2,
) {
    use std::fmt::Write as _;

    let mut schema = Vec::new();
    parquet::schema::printer::print_schema(&mut schema, file_meta.file_metadata().schema());
    // The layout node, leaf kind and node shape of every leaf ordinal.
    let mut owners = vec![None; layout.leaf_count as usize];
    for (id, node) in layout.nodes.iter().enumerate() {
        owners[node.value_leaf as usize] = Some((id, "value", &node.shape));
        if let Some(leaf) = node.typed_value_leaf {
            owners[leaf as usize] = Some((id, "typed_value", &node.shape));
        }
    }
    let mut lines = String::new();
    let (mut value_bytes, mut typed_value_bytes) = (0, 0);
    let (mut compressed_total, mut uncompressed_total) = (0, 0);
    for (ordinal, column) in file_meta.row_group(0).columns().iter().enumerate() {
        let descr = column.column_descr();
        let (node, kind, shape) = match owners.get(ordinal).copied().flatten() {
            Some((node, kind, shape)) => (Some(node), kind, Some(shape)),
            None => (None, "unknown", None),
        };
        let compressed = column.compressed_size();
        let uncompressed = column.uncompressed_size();
        compressed_total += compressed;
        uncompressed_total += uncompressed;
        match kind {
            "value" => value_bytes += compressed,
            _ => typed_value_bytes += compressed,
        }
        let _ = writeln!(
            lines,
            "  leaf={ordinal} path={} node={node:?} kind={kind} shape={shape:?} physical={:?} logical={:?} max_def={} max_rep={} num_values={} non_null={} compressed={compressed} uncompressed={uncompressed} encodings={:?}",
            column.column_path().string(),
            column.column_type(),
            descr.logical_type_ref(),
            descr.max_def_level(),
            descr.max_rep_level(),
            column.num_values(),
            leaves
                .non_null_counts
                .get(ordinal)
                .copied()
                .unwrap_or_default(),
            column.encodings().collect::<Vec<_>>(),
        );
    }
    // println!(
    //    "[VC_DIAG] v2_sidecar_schema location={location} rows={rows} unshredded_rows={fallback_rows} nodes={} leaves={} file_size={file_size} compressed_total={compressed_total} uncompressed_total={uncompressed_total} value_compressed={value_bytes} typed_value_compressed={typed_value_bytes} footer_and_other={}\n{}{lines}",
    //    layout.nodes.len(),
    //    layout.leaf_count,
    //    file_size as i64 - compressed_total,
    //    String::from_utf8_lossy(&schema),
    //);
}

fn not_variant() -> ErrorCode {
    ErrorCode::VirtualColumnError("A virtual column source is not a variant column")
}
