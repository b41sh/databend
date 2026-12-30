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

//! How the shredded sidecars of virtual columns are shown to users.

use std::collections::HashMap;

use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Column;
use databend_common_expression::ColumnId;
use databend_common_expression::FromData;
use databend_common_expression::FunctionContext;
use databend_common_expression::Scalar;
use databend_common_expression::TableDataType;
use databend_common_expression::infer_schema_type;
use databend_common_expression::types::DecimalDataType;
use databend_common_expression::types::DecimalSize;
use databend_common_expression::types::NumberDataType;
use databend_common_expression::types::NumberScalar;
use databend_common_expression::types::VariantType;
use databend_common_storage::read_metadata_async;
use databend_storages_common_table_meta::meta::VirtualBlockMeta;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualLayoutNode;
use databend_storages_common_table_meta::meta::VirtualLeafMetas;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualPathStep;
use databend_storages_common_table_meta::meta::VirtualTypedKind;
use jsonb::keypath::OwnedKeyPath;
use jsonb::keypath::OwnedKeyPaths;
use opendal::Operator;

use crate::table_functions::fuse_block_statistics::build_variant;
use crate::table_functions::fuse_virtual_column_parquet_meta::VirtualColumnEntry;

/// The source column of each node of `layout` and the canonical path of the
/// node in it, by node. The path of a source root is empty, and `[*]` stands
/// for every element of an array.
pub fn virtual_node_paths(layout: &VirtualLayout) -> Vec<(ColumnId, String)> {
    let roots = layout
        .sources
        .iter()
        .map(|source| (source.root_node, source.source_column_id))
        .collect::<HashMap<_, _>>();
    let mut paths: Vec<(ColumnId, String)> = Vec::with_capacity(layout.nodes.len());
    for (id, node) in layout.nodes.iter().enumerate() {
        // A parent precedes its children.
        let (source, mut path) = match node.parent {
            Some(parent) => paths[parent as usize].clone(),
            None => (
                roots.get(&(id as u32)).copied().unwrap_or_default(),
                String::new(),
            ),
        };
        match (&node.step, layout.field_name(&node.step)) {
            (VirtualPathStep::ListElement, _) => path.push_str("[*]"),
            (_, Some(name)) => {
                if !path.is_empty() {
                    path.push('.');
                }
                let field = OwnedKeyPaths {
                    paths: vec![OwnedKeyPath::Name(name.to_string())],
                };
                path.push_str(&field.to_canonical_path());
            }
            _ => {}
        }
        paths.push((source, path));
    }
    paths
}

/// The SQL type of the values in the typed leaf of `kind`.
pub fn virtual_kind_data_type(kind: &VirtualTypedKind) -> TableDataType {
    match kind {
        VirtualTypedKind::Boolean => TableDataType::Boolean,
        VirtualTypedKind::String => TableDataType::String,
        VirtualTypedKind::Binary => TableDataType::Binary,
        VirtualTypedKind::Integer | VirtualTypedKind::Int64 => {
            TableDataType::Number(NumberDataType::Int64)
        }
        VirtualTypedKind::UInt64 => TableDataType::Number(NumberDataType::UInt64),
        VirtualTypedKind::Float64 => TableDataType::Number(NumberDataType::Float64),
        VirtualTypedKind::Decimal64 { scale } => TableDataType::Decimal(
            DecimalDataType::Decimal64(DecimalSize::new_unchecked(18, *scale)),
        ),
        VirtualTypedKind::Decimal128 { scale } => TableDataType::Decimal(
            DecimalDataType::Decimal128(DecimalSize::new_unchecked(38, *scale)),
        ),
        VirtualTypedKind::Date => TableDataType::Date,
        VirtualTypedKind::Timestamp => TableDataType::Timestamp,
        VirtualTypedKind::TimestampNtz => TableDataType::TimestampNtz,
        VirtualTypedKind::TimestampTz { .. } => TableDataType::TimestampTz,
    }
}

/// Whether the block keeps values of `node` as Jsonb in its `value` leaf that
/// are not the JSON nulls of a typed path.
pub fn has_residual_values(leaves: &VirtualLeafMetas, node: &VirtualLayoutNode) -> bool {
    leaves.non_null_count(node.value_leaf) > 0
        && !node
            .typed_value_leaf
            .is_some_and(|leaf| leaves.residual_is_json_null(leaf))
}

/// Names the nodes of a layout after the columns of a table.
pub(super) struct NodeNames<'a> {
    pub(super) source_column_names: &'a HashMap<ColumnId, String>,
    /// Leave out the source columns without a name.
    pub(super) listed_only: bool,
}

impl NodeNames<'_> {
    /// The nodes to show, each with its source column and full name.
    fn nodes<'l>(
        &self,
        layout: &'l VirtualLayout,
    ) -> impl Iterator<Item = (u32, &'l VirtualLayoutNode, ColumnId, String)> {
        (0..)
            .zip(&layout.nodes)
            .zip(virtual_node_paths(layout))
            .filter(|(_, (source, _))| {
                !self.listed_only || self.source_column_names.contains_key(source)
            })
            .map(|((id, node), (source, path))| {
                let source_name = self.source_name(source);
                let name = if path.is_empty() {
                    source_name
                } else {
                    format!("{source_name}.{path}")
                };
                (id, node, source, name)
            })
    }

    fn source_name(&self, source: ColumnId) -> String {
        self.source_column_names
            .get(&source)
            .cloned()
            .unwrap_or_else(|| source.to_string())
    }
}

fn shape_name(shape: &VirtualNodeShape) -> String {
    match shape {
        VirtualNodeShape::Object => "Object".to_string(),
        VirtualNodeShape::List => "Array".to_string(),
        VirtualNodeShape::Scalar(kind) => virtual_kind_data_type(kind).to_string(),
    }
}

/// The typed paths of the layout at `layout_index` of a segment, one Variant
/// object each.
pub(super) fn layout_columns(
    layout_index: usize,
    layout: &VirtualLayout,
    names: &NodeNames<'_>,
    func_ctx: &FunctionContext,
) -> Vec<Vec<u8>> {
    let data_type = object_type([
        (
            "layout_index",
            TableDataType::Number(NumberDataType::UInt64),
        ),
        ("path", TableDataType::String),
        ("data_type", TableDataType::String),
    ]);
    names
        .nodes(layout)
        .filter(|(_, node, ..)| matches!(node.shape, VirtualNodeShape::Scalar(_)))
        .map(|(_, node, _, name)| {
            let entry = Scalar::Tuple(vec![
                uint64(layout_index as u64),
                Scalar::String(name),
                Scalar::String(shape_name(&node.shape)),
            ]);
            build_variant(entry, &data_type, func_ctx)
        })
        .collect()
}

/// What a block stores for each node of its layout, as a Variant array. The
/// `residual_` fields are of the `value` leaf, and null if the block has none.
/// Fails if the sidecar does not match `layout`, so that queries ignore it.
pub(super) fn block_columns(
    meta: &VirtualBlockMeta,
    block_row_count: u64,
    layout: &VirtualLayout,
    names: &NodeNames<'_>,
    func_ctx: &FunctionContext,
) -> Result<Vec<u8>> {
    let ranges = meta.validated_ranges(layout, block_row_count)?;
    let nullable_uint64 = || TableDataType::Number(NumberDataType::UInt64).wrap_nullable();
    let data_type = object_type([
        ("node_id", TableDataType::Number(NumberDataType::UInt32)),
        ("path", TableDataType::String),
        ("data_type", TableDataType::String),
        ("offset", nullable_uint64()),
        ("len", nullable_uint64()),
        ("non_null_count", nullable_uint64()),
        ("residual_offset", nullable_uint64()),
        ("residual_len", nullable_uint64()),
        ("residual_non_null_count", nullable_uint64()),
        ("min", TableDataType::Variant.wrap_nullable()),
        ("max", TableDataType::Variant.wrap_nullable()),
    ]);
    let leaf_fields = |leaf: Option<u32>| {
        let written = leaf.and_then(|leaf| meta.leaves.written_index(leaf));
        match written {
            Some(index) => [
                uint64(ranges[index].start),
                uint64(ranges[index].end - ranges[index].start),
                uint64(meta.leaves.non_null_counts[index]),
            ],
            None => [Scalar::Null, Scalar::Null, Scalar::Null],
        }
    };
    let bound = |scalar: &Scalar| match infer_schema_type(&scalar.as_ref().infer_data_type()) {
        Ok(data_type) => Scalar::Variant(build_variant(scalar.clone(), &data_type, func_ctx)),
        Err(_) => Scalar::Null,
    };
    let entries = names
        .nodes(layout)
        .map(|(id, node, _, name)| {
            let stats = node
                .typed_value_leaf
                .and_then(|leaf| meta.leaves.typed_stats(leaf));
            let mut entry = vec![
                Scalar::Number(NumberScalar::UInt32(id)),
                Scalar::String(name),
                Scalar::String(shape_name(&node.shape)),
            ];
            entry.extend(leaf_fields(node.typed_value_leaf));
            entry.extend(leaf_fields(Some(node.value_leaf)));
            entry.push(stats.map_or(Scalar::Null, |stats| bound(&stats.min)));
            entry.push(stats.map_or(Scalar::Null, |stats| bound(&stats.max)));
            build_variant(Scalar::Tuple(entry), &data_type, func_ctx)
        })
        .collect();
    Ok(variant_array(entries, func_ctx))
}

/// The Parquet columns in the footer of a sidecar: `direct` for the typed
/// leaves, and `residual` for the `value` leaves that hold Jsonb.
pub(super) async fn sidecar_file_entries(
    operator: &Operator,
    meta: &VirtualBlockMeta,
    block_row_count: u64,
    layout: &VirtualLayout,
    names: &NodeNames<'_>,
) -> Result<Vec<VirtualColumnEntry>> {
    meta.validate_layout(layout, block_row_count)?;
    let footer = read_metadata_async(&meta.location.0, operator, Some(meta.file_size)).await?;
    let columns = match footer.row_groups() {
        [row_group] if row_group.columns().len() == meta.leaves.len() => row_group.columns(),
        _ => {
            return Err(ErrorCode::ParquetFileInvalid(
                "the columns of the sidecar differ from its block metadata",
            ));
        }
    };
    let mut entries = Vec::with_capacity(columns.len());
    for (_, node, source, name) in names.nodes(layout) {
        let residual = (
            "residual",
            Some(node.value_leaf),
            TableDataType::Variant.to_string(),
        );
        let typed = ("direct", node.typed_value_leaf, shape_name(&node.shape));
        for (storage_kind, leaf, column_type) in [residual, typed] {
            let Some(index) = leaf.and_then(|leaf| meta.leaves.written_index(leaf)) else {
                continue;
            };
            let (offset, len) = columns[index].byte_range();
            entries.push(VirtualColumnEntry {
                source_column_id: source,
                source_column_name: names.source_name(source),
                storage_kind,
                shared_paths: None,
                column_name: name.clone(),
                column_type,
                column_id: Some(index as u32),
                offset: Some(offset),
                len: Some(len),
                num_values: columns[index].num_values() as u64,
            });
        }
    }
    Ok(entries)
}

/// The Variant array of `entries`, which are Variant values.
pub(super) fn variant_array(entries: Vec<Vec<u8>>, func_ctx: &FunctionContext) -> Vec<u8> {
    let entries: Column = VariantType::from_data(entries);
    build_variant(
        Scalar::Array(entries),
        &TableDataType::Array(Box::new(TableDataType::Variant)),
        func_ctx,
    )
}

fn object_type<const N: usize>(fields: [(&str, TableDataType); N]) -> TableDataType {
    let (fields_name, fields_type) = fields
        .into_iter()
        .map(|(name, data_type)| (name.to_string(), data_type))
        .unzip();
    TableDataType::Tuple {
        fields_name,
        fields_type,
    }
}

fn uint64(value: u64) -> Scalar {
    Scalar::Number(NumberScalar::UInt64(value))
}
