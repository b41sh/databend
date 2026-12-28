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

//! Reads shredded Parquet Variant sidecars.
//!
//! Only the leaves a query plan names are read, by merged range reads of the
//! sidecar. They are decoded with the Parquet schema of the nodes they belong
//! to, which gives every leaf the levels it was written with. Resolve object
//! fields once per batch. Only list offsets and residual lookups depend on the row:
//!
//! - an object field or an array element is looked up in the shredded child
//!   first;
//! - if the child has no value, the rest of the path is looked up in the Jsonb
//!   `value` of the node, which holds a value that does not match the node
//!   whole, or the fields of an object that are not shredded; a `value` leaf
//!   the plan does not read cannot hold the path;
//! - a node a path ends at is rebuilt from its typed value and its residual
//!   fields, or is its `value`.
//!
//! The deepest node with a value answers: a shredded child has a value only
//! if all its ancestors matched their shapes, in which case their `value`
//! leaves cannot hold the path.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use arrow_array::Array;
use arrow_array::ArrayRef;
use arrow_array::LargeBinaryArray;
use arrow_array::ListArray;
use arrow_array::RecordBatch;
use arrow_array::StructArray;
use arrow_array::cast::AsArray;
use arrow_array::types::Date32Type;
use arrow_array::types::Decimal64Type;
use arrow_array::types::Decimal128Type;
use arrow_array::types::Float64Type;
use arrow_array::types::Int64Type;
use arrow_array::types::TimestampMicrosecondType;
use arrow_buffer::NullBuffer;
use arrow_schema::DataType as ArrowDataType;
use arrow_schema::Field;
use arrow_schema::Fields;
use arrow_schema::Schema;
use databend_common_base::runtime::profile::Profile;
use databend_common_base::runtime::profile::ProfileStatisticsName;
use databend_common_catalog::plan::VirtualColumnField;
use databend_common_column::bitmap::Bitmap;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Column;
use databend_common_expression::ColumnId;
use databend_common_expression::DataBlock;
use databend_common_expression::FunctionContext;
use databend_common_expression::Scalar;
use databend_common_expression::Value;
use databend_common_expression::types::DataType;
use databend_common_expression::types::MutableBitmap;
use databend_common_expression::types::binary::BinaryColumnBuilder;
use databend_common_metrics::storage::metrics_virtual_column_v2_decode;
use databend_common_metrics::storage::metrics_virtual_column_v2_read;
use databend_storages_common_cache::CacheKind;
use databend_storages_common_cache::DiskCachedStorage;
use databend_storages_common_cache::kinds::column;
use databend_storages_common_io::ReadSettings;
use databend_storages_common_pruner::VirtualBlockReadPlanV2;
use databend_storages_common_pruner::VirtualReadNodeV2;
use databend_storages_common_pruner::VirtualReadStepV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2;
use jsonb::RawJsonb;
use jsonb::keypath::KeyPath;
use jsonb::keypath::OwnedKeyPaths;
use log::warn;
use parquet::arrow::ArrowSchemaConverter;
use parquet::arrow::FieldLevels;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::ParquetRecordBatchReader;
use parquet::arrow::arrow_reader::RowSelection;
use parquet::arrow::parquet_to_arrow_field_levels;
use parquet::basic::Compression as ParquetCompression;
use parquet::schema::types::SchemaDescPtr;

use super::VirtualColumnReader;
use super::VirtualParquetSchemaCache;
use super::plan_eval::cast_to_target_type;
use super::typed_scalar_v2::read_typed_scalar;
use crate::BlockReadResult;
use crate::io::read::block::parquet::RowGroupImplBuilder;
use crate::io::write::VIRTUAL_V2_ELEMENT;
use crate::io::write::VIRTUAL_V2_TYPED_VALUE;
use crate::io::write::VIRTUAL_V2_VALUE;
use crate::io::write::virtual_v2_typed_data_type;

impl VirtualColumnReader {
    /// Reads the leaves of `plan` with merged range reads. `None` if the read
    /// fails; the caller then reads the source columns.
    pub(super) async fn read_v2_by_merge_io(
        &self,
        read_settings: &ReadSettings,
        plan: &VirtualBlockReadPlanV2,
    ) -> Option<BlockReadResult> {
        let ranges: Vec<(ColumnId, Range<u64>)> = plan
            .leaves
            .iter()
            .enumerate()
            .map(|(leaf, range)| (leaf as ColumnId, range.clone()))
            .collect();
        // Leaf column chunks are units of the disk cache, as legacy sidecar slots are.
        let started = Instant::now();
        let units = DiskCachedStorage::new(self.dal.clone())
            .read_units(
                CacheKind::of::<column::Data>(),
                &plan.location,
                &ranges,
                self.policy.disk,
                read_settings,
            )
            .await;
        match units {
            Ok(units) => {
                let read_us = started.elapsed().as_micros() as u64;
                let mut selected = 0;
                let mut missed = 0;
                for (id, range) in &ranges {
                    let bytes = range.end - range.start;
                    selected += bytes;
                    if !units.cached.contains_key(id) {
                        missed += bytes;
                        Profile::record_usize_profile(
                            ProfileStatisticsName::ScanBytesFromRemote,
                            bytes as usize,
                        );
                    }
                }
                metrics_virtual_column_v2_read(selected, missed, read_us);
                Some(BlockReadResult::from(units))
            }
            Err(error) => {
                warn!(
                    "failed to read shredded virtual sidecar, fallback to source columns: location={}, leaf_count={}, error={}",
                    plan.location,
                    ranges.len(),
                    error
                );
                None
            }
        }
    }
}

/// The read nodes of a sidecar, decoded.
pub(super) struct DecodedSidecarV2 {
    /// By the index of their root in the plan.
    roots: HashMap<u32, DecodedRoot>,
    num_rows: usize,
}

struct DecodedRoot {
    /// Null for a SQL NULL row.
    nulls: Option<NullBuffer>,
    node: DecodedNode,
}

struct DecodedNode {
    /// `None` if the `value` leaf was not read.
    value: Option<LargeBinaryArray>,
    typed: DecodedTyped,
}

enum DecodedTyped {
    /// Not read.
    None,
    Scalar(VirtualTypedKindV2, ArrayRef),
    /// The fields read, in byte order of their names.
    Object {
        nulls: Option<NullBuffer>,
        fields: Vec<(String, DecodedNode)>,
    },
    List {
        array: ListArray,
        element: Box<DecodedNode>,
    },
}

/// Only the ordered projection determines the schema. Ranges, compression,
/// row selection and field IDs remain specific to each block.
pub(super) struct ProjectedSchemaV2 {
    pub(super) nodes: Vec<VirtualReadNodeV2>,
    children: Vec<Vec<u32>>,
    roots: Vec<u32>,
    arrow: Arc<Schema>,
    parquet: SchemaDescPtr,
    levels: FieldLevels,
}

impl ProjectedSchemaV2 {
    pub(super) fn try_new(plan: &VirtualBlockReadPlanV2) -> Result<Self> {
        let children = plan_children(&plan.nodes);
        let mut roots = Vec::new();
        let mut fields = Vec::new();
        for (index, node) in plan.nodes.iter().enumerate() {
            if node.parent.is_some() {
                continue;
            }
            let VirtualReadStepV2::Source(id) = node.step else {
                return Err(invalid_plan("a root is not a source"));
            };
            roots.push(index as u32);
            let ty = group_type(plan, &children, index as u32)?;
            fields.push(Field::new(id.to_string(), ty, true));
        }
        let arrow = Arc::new(Schema::new(fields));
        let parquet = Arc::new(ArrowSchemaConverter::new().convert(&arrow)?);
        let levels =
            parquet_to_arrow_field_levels(&parquet, ProjectionMask::all(), Some(arrow.fields()))?;
        Ok(Self {
            nodes: plan.nodes.clone(),
            children,
            roots,
            arrow,
            parquet,
            levels,
        })
    }
}

/// Decodes the leaves of `plan` in `data`, keeping the rows of `selection`.
pub(super) fn decode_sidecar_v2(
    plan: &VirtualBlockReadPlanV2,
    data: &BlockReadResult,
    num_rows: usize,
    selection: Option<RowSelection>,
    // A stage's projected leaf ordinals refer to chunks of the original merged read.
    chunk_ids: Option<&[ColumnId]>,
    cache: Option<&mut VirtualParquetSchemaCache>,
) -> Result<DecodedSidecarV2> {
    // No leaf is read when no queried path can have a value in the block.
    if plan.nodes.is_empty() {
        return Ok(DecodedSidecarV2 {
            roots: HashMap::new(),
            num_rows: selection.as_ref().map_or(num_rows, RowSelection::row_count),
        });
    }
    let schema = match cache {
        Some(cache) => cache.projected_v2(plan)?,
        None => Arc::new(ProjectedSchemaV2::try_new(plan)?),
    };
    if schema.parquet.num_columns() != plan.leaves.len() {
        return Err(invalid_plan("the leaves differ from the nodes"));
    }

    let column_chunks = data.columns_chunks()?;
    let mut row_group = RowGroupImplBuilder::new(
        num_rows,
        &schema.parquet,
        ParquetCompression::from(plan.compression),
    );
    for leaf in 0..plan.leaves.len() {
        let chunk_id = chunk_ids.map_or(leaf as ColumnId, |ids| ids[leaf]);
        let chunk = column_chunks
            .get(&chunk_id)
            .and_then(|item| item.as_raw_data())
            .ok_or_else(|| invalid_plan("a leaf was not read"))?;
        row_group.add_column_chunk(leaf, chunk.clone());
    }
    let row_group = row_group.build();
    let out_rows = selection.as_ref().map_or(num_rows, RowSelection::row_count);
    let started = Instant::now();
    let mut reader = ParquetRecordBatchReader::try_new_with_row_groups(
        &schema.levels,
        &row_group,
        out_rows.max(1),
        selection,
    )?;
    let batch = match reader.next() {
        Some(batch) => batch?,
        None => RecordBatch::new_empty(schema.arrow.clone()),
    };
    if reader.next().is_some() {
        return Err(ErrorCode::Internal(
            "a shredded virtual sidecar decoded into more than one batch",
        ));
    }

    metrics_virtual_column_v2_decode(
        batch.num_rows() as u64,
        started.elapsed().as_micros() as u64,
    );

    let mut decoded = HashMap::with_capacity(schema.roots.len());
    for (index, column) in schema.roots.iter().zip(batch.columns()) {
        let group = column
            .as_struct_opt()
            .ok_or_else(|| invalid_plan("a root is not a struct"))?;
        decoded.insert(*index, DecodedRoot {
            nulls: group.nulls().cloned(),
            node: decode_node(plan, &schema.children, *index, group)?,
        });
    }
    Ok(DecodedSidecarV2 {
        roots: decoded,
        num_rows: batch.num_rows(),
    })
}

fn plan_children(nodes: &[VirtualReadNodeV2]) -> Vec<Vec<u32>> {
    let mut children = vec![Vec::new(); nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            children[parent as usize].push(index as u32);
        }
    }
    children
}

/// The struct of the read `value` and `typed_value` of a node, as the
/// sidecar schema has it: nullable leaves and typed values, required object
/// fields and list elements.
fn group_type(
    plan: &VirtualBlockReadPlanV2,
    children: &[Vec<u32>],
    index: u32,
) -> Result<ArrowDataType> {
    let node = &plan.nodes[index as usize];
    let mut fields = Vec::with_capacity(2);
    if node.read_value {
        fields.push(Field::new(
            VIRTUAL_V2_VALUE,
            ArrowDataType::LargeBinary,
            true,
        ));
    }
    let node_children = &children[index as usize];
    let typed = match &node.shape {
        // Keep the on-disk STRING annotation, but decode directly into the
        // view representation used by Databend's StringColumn.
        VirtualNodeShapeV2::Scalar(VirtualTypedKindV2::String) if node.read_typed => {
            Some(ArrowDataType::Utf8View)
        }
        VirtualNodeShapeV2::Scalar(kind) if node.read_typed => {
            Some(virtual_v2_typed_data_type(kind))
        }
        VirtualNodeShapeV2::Object if !node_children.is_empty() => {
            let fields = node_children
                .iter()
                .map(|child| {
                    let VirtualReadStepV2::Field(name) = &plan.nodes[*child as usize].step else {
                        return Err(invalid_plan("an object child is not a field"));
                    };
                    Ok(Field::new(name, group_type(plan, children, *child)?, false))
                })
                .collect::<Result<Vec<_>>>()?;
            Some(ArrowDataType::Struct(Fields::from(fields)))
        }
        VirtualNodeShapeV2::List if !node_children.is_empty() => {
            let &[element] = node_children.as_slice() else {
                return Err(invalid_plan("a list must have one element node"));
            };
            let element = Field::new(
                VIRTUAL_V2_ELEMENT,
                group_type(plan, children, element)?,
                false,
            );
            Some(ArrowDataType::List(Arc::new(element)))
        }
        _ => None,
    };
    if let Some(typed) = typed {
        fields.push(Field::new(VIRTUAL_V2_TYPED_VALUE, typed, true));
    }
    if fields.is_empty() {
        return Err(invalid_plan("a node reads no leaf"));
    }
    Ok(ArrowDataType::Struct(Fields::from(fields)))
}

fn decode_node(
    plan: &VirtualBlockReadPlanV2,
    children: &[Vec<u32>],
    index: u32,
    group: &StructArray,
) -> Result<DecodedNode> {
    let value = match plan.nodes[index as usize].read_value {
        true => Some(
            group
                .column_by_name(VIRTUAL_V2_VALUE)
                .and_then(|value| value.as_binary_opt::<i64>())
                .ok_or_else(|| invalid_plan("a node has no value"))?
                .clone(),
        ),
        false => None,
    };
    let Some(typed) = group.column_by_name(VIRTUAL_V2_TYPED_VALUE) else {
        return Ok(DecodedNode {
            value,
            typed: DecodedTyped::None,
        });
    };
    let typed = match &plan.nodes[index as usize].shape {
        VirtualNodeShapeV2::Scalar(kind) => DecodedTyped::Scalar(kind.clone(), typed.clone()),
        VirtualNodeShapeV2::Object => {
            let object = typed
                .as_struct_opt()
                .ok_or_else(|| invalid_plan("an object is not a struct"))?;
            let fields = children[index as usize]
                .iter()
                .map(|child| {
                    let VirtualReadStepV2::Field(name) = &plan.nodes[*child as usize].step else {
                        return Err(invalid_plan("an object child is not a field"));
                    };
                    let group = object
                        .column_by_name(name)
                        .and_then(|group| group.as_struct_opt())
                        .ok_or_else(|| invalid_plan("an object field was not decoded"))?;
                    Ok((name.clone(), decode_node(plan, children, *child, group)?))
                })
                .collect::<Result<Vec<_>>>()?;
            DecodedTyped::Object {
                nulls: object.nulls().cloned(),
                fields,
            }
        }
        VirtualNodeShapeV2::List => {
            let array = typed
                .as_list_opt::<i32>()
                .ok_or_else(|| invalid_plan("a list is not a list"))?
                .clone();
            let element = *children[index as usize]
                .first()
                .ok_or_else(|| invalid_plan("a list has no element"))?;
            let group = array
                .values()
                .as_struct_opt()
                .ok_or_else(|| invalid_plan("a list element is not a struct"))?;
            let element = decode_node(plan, children, element, group)?;
            DecodedTyped::List {
                array,
                element: Box::new(element),
            }
        }
    };
    Ok(DecodedNode { value, typed })
}

impl DecodedSidecarV2 {
    pub(super) fn append_field(
        &self,
        block: &mut DataBlock,
        field: &VirtualColumnField,
        root: Option<u32>,
        ctx: &FunctionContext,
    ) -> Result<()> {
        let target = DataType::from(field.data_type.as_ref());
        let (value, ty) = match root {
            Some(root) => {
                let column = self.eval_path(root, &field.key_paths, &target)?;
                let ty = column.data_type();
                cast_to_target_type(
                    Value::Column(column),
                    ty,
                    &target,
                    field.is_try,
                    ctx,
                    self.num_rows,
                )?
            }
            None => (Value::Scalar(Scalar::Null), target.wrap_nullable()),
        };
        block.add_value(value, ty);
        Ok(())
    }

    pub(super) fn num_rows(&self) -> usize {
        self.num_rows
    }

    /// Return a nullable typed column when its cast is equivalent to casting
    /// the original Variant. Missing paths are SQL NULL.
    pub(super) fn eval_path(
        &self,
        root: u32,
        key_paths: &OwnedKeyPaths,
        target_type: &DataType,
    ) -> Result<Column> {
        let root = self
            .roots
            .get(&root)
            .ok_or_else(|| invalid_plan("a source root was not decoded"))?;
        let steps = key_paths.as_key_paths().paths;
        let path = ResolvedPath::new(&root.node, &steps);
        if path.lookups.is_empty()
            && let Some(node) = path.target
            && let DecodedTyped::Scalar(kind, array) = &node.typed
            && node.residual().is_none()
            && let Some(column) = read_typed_scalar(kind, array, target_type.remove_nullable_ref())?
        {
            // Definition levels cover missing object fields; also preserve SQL NULL roots.
            return Ok(column.wrap_nullable(root.nulls.clone().map(Bitmap::from_null_buffer)));
        }
        let mut builder = BinaryColumnBuilder::with_capacity(self.num_rows, 0);
        let mut validity = MutableBitmap::with_capacity(self.num_rows);
        let mut value = Vec::new();
        for row in 0..self.num_rows {
            value.clear();
            let found = is_valid(root.nulls.as_ref(), row)
                && path.get(row, &path.lookups, &steps, &mut value)?;
            if found {
                builder.put_slice(&value);
            }
            builder.commit_row();
            validity.push(found);
        }
        Ok(Column::Variant(builder.build()).wrap_nullable(Some(validity.into())))
    }
}

impl DecodedNode {
    fn residual(&self) -> Option<&LargeBinaryArray> {
        self.value.as_ref().filter(|v| v.null_count() < v.len())
    }
}

struct ResolvedPath<'a> {
    target: Option<&'a DecodedNode>,
    lookups: Vec<Lookup<'a>>,
}

enum Lookup<'a> {
    Residual(&'a LargeBinaryArray, usize),
    Index(&'a ListArray, i32),
}

impl<'a> ResolvedPath<'a> {
    fn new(root: &'a DecodedNode, steps: &[KeyPath<'_>]) -> Self {
        let mut target = Some(root);
        let mut lookups = Vec::new();
        for (depth, step) in steps.iter().enumerate() {
            let Some(node) = target else { break };
            // Record the fallback before changing row coordinates at a list.
            if let Some(value) = node.residual() {
                lookups.push(Lookup::Residual(value, depth));
            }
            target = match (&node.typed, step) {
                (DecodedTyped::Object { fields, .. }, step) => {
                    // Jsonb looks up an object index by its decimal field name.
                    let key: &str = match step {
                        KeyPath::Name(name) | KeyPath::QuotedName(name) => name.as_ref(),
                        KeyPath::Index(i) => &i.to_string(),
                    };
                    fields
                        .iter()
                        .find(|(name, _)| name.as_str() == key)
                        .map(|(_, child)| child)
                }
                (DecodedTyped::List { array, element }, KeyPath::Index(index)) => {
                    lookups.push(Lookup::Index(array, *index));
                    Some(element.as_ref())
                }
                _ => None,
            };
        }
        Self { target, lookups }
    }

    fn get(
        &self,
        row: usize,
        lookups: &[Lookup<'_>],
        steps: &[KeyPath<'_>],
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        match lookups.split_first() {
            None => match self.target {
                Some(node) => materialize(node, row, out),
                None => Ok(false),
            },
            Some((Lookup::Residual(value, depth), rest)) => {
                if self.get(row, rest, steps, out)? {
                    return Ok(true);
                }
                if value.is_null(row) {
                    return Ok(false);
                }
                RawJsonb::new(value.value(row))
                    .get_by_keypath_to(steps[*depth..].iter(), out)
                    .map_err(jsonb_error)
            }
            Some((Lookup::Index(array, index), rest)) => {
                if array.is_null(row) {
                    return Ok(false);
                }
                let offsets = array.value_offsets();
                let (start, end) = (offsets[row] as i64, offsets[row + 1] as i64);
                let index = i64::from(*index);
                let position = if index < 0 {
                    end + index
                } else {
                    start + index
                };
                if !(start..end).contains(&position) {
                    return Ok(false);
                }
                self.get(position as usize, rest, steps, out)
            }
        }
    }
}

/// Appends the whole Jsonb value of `node` at `row` to `out`; false if there
/// is none. The subtree of the node must have been read.
fn materialize(node: &DecodedNode, row: usize, out: &mut Vec<u8>) -> Result<bool> {
    match &node.typed {
        DecodedTyped::Scalar(kind, array) if array.is_valid(row) => {
            write_scalar(kind, array, row, out)?;
            return Ok(true);
        }
        DecodedTyped::Object { nulls, fields } if is_valid(nulls.as_ref(), row) => {
            let residual = node
                .value
                .as_ref()
                .filter(|value| value.is_valid(row))
                .map(|value| value.value(row));
            write_object(fields, residual, row, out)?;
            return Ok(true);
        }
        DecodedTyped::List { array, element } if array.is_valid(row) => {
            let offsets = array.value_offsets();
            let (start, end) = (offsets[row] as usize, offsets[row + 1] as usize);
            write_list(element, start..end, out)?;
            return Ok(true);
        }
        _ => {}
    }
    let Some(value) = node.value.as_ref().filter(|value| value.is_valid(row)) else {
        return Ok(false);
    };
    out.extend_from_slice(value.value(row));
    Ok(true)
}

/// Writes an object from its shredded fields and the Jsonb object of its
/// fields that are not shredded, merged in the byte order of the keys.
fn write_object(
    fields: &[(String, DecodedNode)],
    residual: Option<&[u8]>,
    row: usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut data = Vec::new();
    let mut members: Vec<(&str, Range<usize>)> = Vec::with_capacity(fields.len());
    for (name, child) in fields {
        let start = data.len();
        if materialize(child, row, &mut data)? {
            members.push((name.as_str(), start..data.len()));
        }
    }
    let mut residual_keys = Vec::new();
    if let Some(residual) = residual {
        let mut start = data.len();
        RawJsonb::new(residual)
            .object_each_to(&mut data, |key, end| {
                residual_keys.push((key.to_string(), start..end));
                start = end;
            })
            .map_err(jsonb_error)?
            .ok_or_else(|| {
                ErrorCode::BadBytes("The residual of a shredded object is not an object")
            })?;
    }
    let mut merged: Vec<(&str, Range<usize>)> =
        Vec::with_capacity(members.len() + residual_keys.len());
    let (mut shredded, mut unshredded) = (
        members.into_iter().peekable(),
        residual_keys.iter().peekable(),
    );
    loop {
        let take_unshredded = match (shredded.peek(), unshredded.peek()) {
            (Some((left, _)), Some((right, _))) => left.as_bytes() > right.as_bytes(),
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => break,
        };
        let next = if take_unshredded {
            unshredded
                .next()
                .map(|(key, range)| (key.as_str(), range.clone()))
        } else {
            shredded.next()
        };
        merged.extend(next);
    }
    jsonb::write_jsonb_to(out, |writer| {
        writer.object(merged.len(), |object| {
            for (key, _) in &merged {
                object.key(key)?;
            }
            for (_, range) in &merged {
                object.value(|value| value.raw(RawJsonb::new(&data[range.clone()])))?;
            }
            Ok(())
        })
    })
    .map_err(jsonb_error)
}

/// Writes an array of the elements of `element` at `positions`. An element
/// always has a value: Jsonb null is stored as a residual value.
fn write_list(element: &DecodedNode, positions: Range<usize>, out: &mut Vec<u8>) -> Result<()> {
    let mut data = Vec::new();
    let mut values = Vec::with_capacity(positions.len());
    for position in positions {
        let start = data.len();
        if !materialize(element, position, &mut data)? {
            return Err(ErrorCode::BadBytes(
                "An element of a shredded array has no value",
            ));
        }
        values.push(start..data.len());
    }
    jsonb::write_jsonb_to(out, |writer| {
        writer.array(values.len(), |index, value| {
            value.raw(RawJsonb::new(&data[values[index].clone()]))
        })
    })
    .map_err(jsonb_error)
}

/// Writes the typed value of `kind` at `row` as the Jsonb value it was
/// shredded from.
fn write_scalar(
    kind: &VirtualTypedKindV2,
    array: &ArrayRef,
    row: usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mismatch = || invalid_plan("a typed value differs from its kind");
    let int64 = || {
        array
            .as_primitive_opt::<Int64Type>()
            .map(|array| array.value(row))
            .ok_or_else(mismatch)
    };
    let micros = || {
        array
            .as_primitive_opt::<TimestampMicrosecondType>()
            .map(|array| array.value(row))
            .ok_or_else(mismatch)
    };
    let written = match kind {
        VirtualTypedKindV2::Boolean => {
            let value = array.as_boolean_opt().ok_or_else(mismatch)?.value(row);
            jsonb::write_jsonb_to(out, |writer| writer.boolean(value))
        }
        VirtualTypedKindV2::String => {
            let value = array.as_string_view_opt().ok_or_else(mismatch)?.value(row);
            jsonb::write_jsonb_to(out, |writer| writer.string(value))
        }
        VirtualTypedKindV2::Binary => {
            let value = array
                .as_binary_opt::<i64>()
                .ok_or_else(mismatch)?
                .value(row);
            jsonb::write_jsonb_to(out, |writer| writer.binary(value))
        }
        // A non-negative integer was a UInt64, as the Jsonb encoder writes zero.
        VirtualTypedKindV2::Integer => {
            let value = int64()?;
            if value < 0 {
                jsonb::write_jsonb_to(out, |writer| writer.int64(value))
            } else {
                jsonb::write_jsonb_to(out, |writer| writer.uint64(value as u64))
            }
        }
        VirtualTypedKindV2::Int64 => {
            let value = int64()?;
            jsonb::write_jsonb_to(out, |writer| writer.int64(value))
        }
        VirtualTypedKindV2::UInt64 => {
            let value = int64()?;
            jsonb::write_jsonb_to(out, |writer| writer.uint64(value as u64))
        }
        VirtualTypedKindV2::Float64 => {
            let value = array
                .as_primitive_opt::<Float64Type>()
                .ok_or_else(mismatch)?
                .value(row);
            jsonb::write_jsonb_to(out, |writer| writer.float64(value))
        }
        VirtualTypedKindV2::Decimal64 { scale } => {
            let value = array
                .as_primitive_opt::<Decimal64Type>()
                .ok_or_else(mismatch)?
                .value(row);
            jsonb::write_jsonb_to(out, |writer| writer.decimal64(*scale, value))
        }
        VirtualTypedKindV2::Decimal128 { scale } => {
            let value = array
                .as_primitive_opt::<Decimal128Type>()
                .ok_or_else(mismatch)?
                .value(row);
            jsonb::write_jsonb_to(out, |writer| writer.decimal128(*scale, value))
        }
        VirtualTypedKindV2::Date => {
            let value = array
                .as_primitive_opt::<Date32Type>()
                .ok_or_else(mismatch)?
                .value(row);
            jsonb::write_jsonb_to(out, |writer| writer.date(value))
        }
        VirtualTypedKindV2::Timestamp => {
            let value = micros()?;
            jsonb::write_jsonb_to(out, |writer| writer.timestamp(value))
        }
        VirtualTypedKindV2::TimestampNtz => {
            let value = micros()?;
            jsonb::write_jsonb_to(out, |writer| writer.timestamp_ntz(value))
        }
        VirtualTypedKindV2::TimestampTz { offset } => {
            let value = micros()?;
            jsonb::write_jsonb_to(out, |writer| writer.timestamp_tz(value, *offset))
        }
    };
    written.map_err(jsonb_error)
}

fn is_valid(nulls: Option<&NullBuffer>, row: usize) -> bool {
    nulls.is_none_or(|nulls| nulls.is_valid(row))
}

fn jsonb_error(err: jsonb::Error) -> ErrorCode {
    ErrorCode::BadBytes(format!(
        "Invalid Jsonb in a shredded virtual sidecar: {err}"
    ))
}

fn invalid_plan(message: &str) -> ErrorCode {
    ErrorCode::Internal(format!(
        "Invalid shredded virtual column read plan: {message}"
    ))
}
