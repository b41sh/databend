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

use arrow_buffer::BooleanBufferBuilder;
use arrow_schema::SchemaRef;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::BlockEntry;
use databend_common_expression::DataBlock;
use databend_common_expression::ScalarRef;
use databend_common_expression::TableSchemaRef;
use databend_storages_common_blocks::parquet_string_encoding;
use databend_storages_common_blocks::parquet_writer_defaults;
use databend_storages_common_table_meta::meta::TableMetaTimestamps;
use databend_storages_common_table_meta::meta::VirtualBlockMeta;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualTypedKind;
use log::info;
use parquet::arrow::ArrowSchemaConverter;
use parquet::arrow::arrow_writer::ByteArrayEncoder;
use parquet::arrow::arrow_writer::compute_leaves;
use parquet::arrow::arrow_writer::write_byte_array_column;
use parquet::arrow::arrow_writer::write_leaf_column;
use parquet::basic::Encoding;
use parquet::basic::Type as PhysicalType;
use parquet::column::writer::GenericColumnWriter;
use parquet::column::writer::get_column_writer;
use parquet::file::properties::WriterVersion;
use parquet::file::writer::SerializedFileWriter;

use super::columns::NodeColumns;
use super::columns::TypedColumns;
use super::columns::drain_leaves;
use super::columns::finish_nulls;
use super::leaf_meta::LeafCounts;
use super::leaf_meta::leaf_metas;
use super::schema::sidecar_schema;
use super::shredder::ShredPlan;
use super::shredder::WalkState;
use super::shredder::append_typed_missing;
use crate::io::TableMetaLocationGenerator;
use crate::io::WriteSettings;
use crate::io::write::variant_source::extract_variant_fields;
use crate::io::write::variant_source::fast_variant_column;

/// A serialized shredded sidecar and its block metadata.
#[derive(Debug, Clone)]
pub struct VirtualSidecar {
    pub data: opendal::Buffer,
    /// Its `layout_index` is 0 until the segment that owns the block sets
    /// the index of the layout in its layout table.
    pub meta: VirtualBlockMeta,
}

/// The root of one source in the sidecar, and where the source is in the
/// blocks given to the builder.
struct SourceRoot {
    root: u32,
    offset: usize,
    /// False for a SQL NULL row.
    validity: BooleanBufferBuilder,
}

/// A processor caches this plan, never a block's columns or pinned JSONB.
pub(crate) struct VirtualWritePlan {
    layout: Arc<VirtualLayout>,
    plan: Arc<ShredPlan>,
    offsets: Vec<usize>,
}

/// Writes the rows of a block as a shredded Parquet Variant sidecar of a
/// segment layout.
///
/// Shredding and Parquet encoding are CPU work: call it from a synchronous
/// processor, not on the IO runtime.
pub struct VirtualColumnBuilder {
    layout: Arc<VirtualLayout>,
    plan: Arc<ShredPlan>,
    columns: Vec<NodeColumns>,
    sources: Vec<SourceRoot>,
    walk: WalkState,
    rows: u64,
    /// Rows kept whole in the root `value`, because they could not be walked.
    fallback_rows: u64,
}

impl VirtualWritePlan {
    pub(crate) fn try_create(schema: &TableSchemaRef, layout: Arc<VirtualLayout>) -> Result<Self> {
        layout.validate()?;
        let (fields, offsets) = extract_variant_fields(schema);
        let offsets = layout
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
                Ok(offsets[index])
            })
            .collect::<Result<Vec<_>>>()?;
        let plan = Arc::new(ShredPlan::new(&layout, layout.children())?);
        Ok(Self {
            layout,
            plan,
            offsets,
        })
    }

    pub(crate) fn layout(&self) -> &Arc<VirtualLayout> {
        &self.layout
    }

    pub(crate) fn matches(&self, layout: &Arc<VirtualLayout>) -> bool {
        Arc::ptr_eq(&self.layout, layout) || self.layout.as_ref() == layout.as_ref()
    }

    pub(crate) fn builder(&self) -> VirtualColumnBuilder {
        VirtualColumnBuilder {
            layout: self.layout.clone(),
            plan: self.plan.clone(),
            columns: self
                .layout
                .nodes
                .iter()
                .map(|node| NodeColumns::new(&node.shape))
                .collect(),
            sources: self
                .layout
                .sources
                .iter()
                .zip(&self.offsets)
                .map(|(s, &offset)| SourceRoot {
                    root: s.root_node,
                    offset,
                    validity: BooleanBufferBuilder::new(0),
                })
                .collect(),
            walk: WalkState::default(),
            rows: 0,
            fallback_rows: 0,
        }
    }
}

impl VirtualColumnBuilder {
    pub fn try_create(schema: TableSchemaRef, layout: Arc<VirtualLayout>) -> Result<Self> {
        Ok(VirtualWritePlan::try_create(&schema, layout)?.builder())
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
                let buffer: arrow_buffer::Buffer = column.data().clone().into();
                let offsets = column.offsets().as_slice();
                for (row, doc) in column.iter().enumerate() {
                    let doc = validity
                        .is_none_or(|validity| validity.get_bit(row))
                        .then_some(doc);
                    rows.add(source, doc, 1, Some((&buffer, offsets[row] as usize)))?;
                }
            } else if let BlockEntry::Const(scalar, _, len) = entry {
                // A constant row is walked once.
                match scalar.as_ref() {
                    ScalarRef::Variant(doc) => rows.add(source, Some(doc), *len, None)?,
                    ScalarRef::Null => rows.add(source, None, *len, None)?,
                    _ => return Err(not_variant()),
                }
            } else {
                for row in 0..num_rows {
                    match entry.index(row) {
                        Some(ScalarRef::Variant(doc)) => rows.add(source, Some(doc), 1, None)?,
                        Some(ScalarRef::Null) => rows.add(source, None, 1, None)?,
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
    ) -> Result<VirtualSidecar> {
        if self.rows == 0 {
            return Err(ErrorCode::Internal(
                "Cannot write a virtual column sidecar without rows",
            ));
        }
        let Self {
            layout,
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
        let schema = sidecar_schema(&layout, &plan.children, &counts.columns)?;
        let list_max_lens = list_max_lens(&columns);
        let mut payload = Vec::new();
        let mut writer = parquet_writer(
            &mut payload,
            &schema,
            &layout,
            &columns,
            &counts,
            write_settings,
        )?;
        let mut group = writer.next_row_group()?;
        for (mut source, field) in sources.into_iter().zip(schema.fields()) {
            drain_leaves(
                &mut columns,
                &plan.children,
                source.root,
                field,
                finish_nulls(&mut source.validity),
                &mut |field, array| {
                    let leaves = compute_leaves(&field, &array)?;
                    let [leaf] = leaves.as_slice() else {
                        return Err(ErrorCode::Internal("Expected one projected Variant leaf"));
                    };
                    group
                        .next_column_with_factory(|desc, props, pages, close| {
                            // Match ArrowWriter's specialized encoder for strings and binary.
                            if desc.physical_type() == PhysicalType::BYTE_ARRAY {
                                let mut writer = GenericColumnWriter::<ByteArrayEncoder>::new(
                                    desc, props, pages,
                                );
                                write_byte_array_column(&mut writer, leaf)?;
                                close(writer.close()?)
                            } else {
                                let mut writer = get_column_writer(desc, props, pages);
                                write_leaf_column(&mut writer, leaf)?;
                                close(writer.close()?)
                            }
                        })?
                        .ok_or_else(|| {
                            ErrorCode::Internal("More Variant leaves than Parquet columns")
                        })?;
                    Ok(())
                },
            )?;
        }
        group.close()?;
        let file_meta = writer.close()?;

        let leaves = leaf_metas(&file_meta, counts)?;
        let location =
            location_generator.gen_table_virtual_variant_block_location(table_meta_timestamps);
        let file_size = payload.len() as u64;
        info!(
            "Generated shredded virtual column sidecar {}: rows={}, unshredded_rows={}, leaves={}, bytes={}",
            location,
            rows,
            fallback_rows,
            leaves.len(),
            file_size
        );
        Ok(VirtualSidecar {
            data: opendal::Buffer::from(payload),
            meta: VirtualBlockMeta {
                layout_index: 0,
                layout_fingerprint: layout.schema_fingerprint,
                location: (location, 0),
                file_size,
                compression: write_settings.table_compression.into(),
                row_count: rows,
                leaves,
                authoritative_sources: Vec::new(),
                unshredded_rows: Some(fallback_rows),
                residual_key_hashes: Some(walk.seen_residual_keys.finish()),
                list_max_lens: Some(list_max_lens),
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
    fn add(
        &mut self,
        source: &mut SourceRoot,
        doc: Option<&[u8]>,
        repeat: usize,
        buffer: super::leaf_tape::RowBuffer<'_>,
    ) -> Result<()> {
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
            self.walk.apply(self.plan, self.columns, doc, buffer)?;
        }
        Ok(())
    }
}

/// The non-null values of each leaf, and the min and max of the typed leaves
/// whose `value` leaf holds nothing but JSON nulls, which are then exact for
/// the values of the path that are not null. A `value` leaf without a value
/// gets no Parquet column. A typed leaf always does, so that every group of
/// the schema has a leaf.
fn leaf_counts(layout: &VirtualLayout, columns: &[NodeColumns]) -> LeafCounts {
    let mut non_null = vec![0; layout.leaf_count as usize];
    let mut omitted = vec![false; layout.leaf_count as usize];
    let mut typed_stats = Vec::new();
    let mut json_null_only = Vec::new();
    for (node, columns) in layout.nodes.iter().zip(columns) {
        let residual = columns.value.non_null();
        non_null[node.value_leaf as usize] = residual;
        omitted[node.value_leaf as usize] = residual == 0;
        if let Some(leaf) = node.typed_value_leaf {
            non_null[leaf as usize] = columns.typed_non_null().unwrap_or(0);
            if columns.residual_non_json_null == 0 {
                if let Some((min, max)) = columns.typed_min_max() {
                    typed_stats.push((leaf, min, max, residual > 0));
                } else if residual > 0 {
                    // All-null batches and unsupported bounds may have no min/max.
                    json_null_only.push(leaf);
                }
            }
        }
    }
    typed_stats.sort_by_key(|(leaf, ..)| *leaf);
    json_null_only.sort_unstable();
    let mut written = 0..;
    let columns = omitted
        .into_iter()
        .map(|omitted| if omitted { None } else { written.next() })
        .collect();
    LeafCounts {
        non_null,
        columns,
        typed_stats,
        json_null_only,
    }
}

/// The length of the longest array of each list node, by node. Call before
/// the arrays take the offsets.
fn list_max_lens(columns: &[NodeColumns]) -> Vec<(u32, u32)> {
    columns
        .iter()
        .enumerate()
        .filter_map(|(node, columns)| {
            let TypedColumns::List { offsets, .. } = &columns.typed else {
                return None;
            };
            let max_len = offsets
                .windows(2)
                .map(|pair| (pair[1] - pair[0]) as u32)
                .max()
                .unwrap_or(0);
            Some((node as u32, max_len))
        })
        .collect()
}

/// Use the physical descriptor rather than parsing JSON keys as dotted paths.
fn parquet_writer<'a>(
    payload: &'a mut Vec<u8>,
    schema: &SchemaRef,
    layout: &VirtualLayout,
    columns: &[NodeColumns],
    counts: &LeafCounts,
    settings: &WriteSettings,
) -> Result<SerializedFileWriter<&'a mut Vec<u8>>> {
    let descriptor = ArrowSchemaConverter::new().convert(schema)?;
    let mut props = parquet_writer_defaults(
        settings.table_compression,
        settings.enable_parquet_dictionary,
        settings.data_page_rows,
        settings.data_page_bytes,
    )
    // The shredded layout version is independent of the Parquet page version.
    .set_writer_version(WriterVersion::PARQUET_1_0);
    for (node, column) in layout.nodes.iter().zip(columns) {
        if settings.enable_parquet_dictionary
            && column.value.high_cardinality()
            && let Some(value) = counts.columns[node.value_leaf as usize]
        {
            let path = descriptor.column(value).path().clone();
            props = props.set_column_dictionary_enabled(path, false);
        }
        let (Some(leaf), VirtualNodeShape::Scalar(kind), TypedColumns::Scalar(values)) =
            (node.typed_value_leaf, &node.shape, &column.typed)
        else {
            continue;
        };
        let Some(typed) = counts.columns[leaf as usize] else {
            continue;
        };
        let path = descriptor.column(typed).path().clone();
        if matches!(kind, VirtualTypedKind::String) {
            props =
                parquet_string_encoding(props, path.clone(), settings.string_dictionary_page_size);
        }
        if settings.enable_parquet_dictionary && values.high_cardinality() {
            props = props.set_column_dictionary_enabled(path.clone(), false);
            // A span of at most 31 bits bounds the packed delta width to
            // 32 bits even for unsorted rows. Leave wide random IDs plain.
            if counts.has_narrow_integer_range(leaf) {
                props = props.set_column_encoding(path, Encoding::DELTA_BINARY_PACKED);
            }
        }
    }
    Ok(SerializedFileWriter::new(
        payload,
        descriptor.root_schema_ptr(),
        Arc::new(props.build()),
    )?)
}

fn not_variant() -> ErrorCode {
    ErrorCode::VirtualColumnError("A virtual column source is not a variant column")
}
