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

//! The Arrow schema of a shredded sidecar, derived from its layout and from
//! the leaves that its block omits.
//!
//! Each source is a nullable root group named by its column id; a SQL NULL
//! row is a null root. Every node is a group of a nullable `value` leaf of
//! residual Jsonb bytes and a nullable `typed_value`: a struct of required
//! field groups for an object, a list of required `element` groups for a
//! list, or a leaf of the typed kind for a scalar. A `value` leaf without a
//! value in the block is left out. The depth-first order of the leaves is the
//! leaf order of the layout.
//!
//! The file is read by Databend only: the residual `value` leaves are Jsonb,
//! not Variant binary, so the schema has no Variant logical type.

use std::sync::Arc;

use arrow_schema::DataType;
use arrow_schema::Field;
use arrow_schema::Fields;
use arrow_schema::Schema;
use arrow_schema::SchemaRef;
use arrow_schema::TimeUnit;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualPathStep;
use databend_storages_common_table_meta::meta::VirtualTypedKind;

pub(crate) const VALUE: &str = "value";
pub(crate) const TYPED_VALUE: &str = "typed_value";
pub(crate) const ELEMENT: &str = "element";
const UTC: &str = "UTC";

/// The children of each node, in the order of the layout.
pub(super) fn node_children(layout: &VirtualLayout) -> Vec<Vec<u32>> {
    let mut children = vec![Vec::new(); layout.nodes.len()];
    for (id, node) in layout.nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            children[parent as usize].push(id as u32);
        }
    }
    children
}

/// The Arrow schema of a sidecar of `layout`, which must be valid. `columns`
/// are the Parquet columns of its leaves, `None` for those it omits.
pub(super) fn sidecar_schema(
    layout: &VirtualLayout,
    children: &[Vec<u32>],
    columns: &[Option<usize>],
) -> Result<SchemaRef> {
    let fields = layout
        .sources
        .iter()
        .map(|source| {
            let group = node_group_type(layout, children, columns, source.root_node)?;
            Ok(Field::new(source.source_column_id.to_string(), group, true))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Arc::new(Schema::new(fields)))
}

/// The struct of the `value`, unless it is omitted, and `typed_value` of `node`.
fn node_group_type(
    layout: &VirtualLayout,
    children: &[Vec<u32>],
    columns: &[Option<usize>],
    node: u32,
) -> Result<DataType> {
    let mut fields = Vec::with_capacity(2);
    if columns[layout.nodes[node as usize].value_leaf as usize].is_some() {
        fields.push(Field::new(VALUE, DataType::LargeBinary, true));
    }
    let typed = match &layout.nodes[node as usize].shape {
        VirtualNodeShape::Scalar(kind) => typed_data_type(kind),
        VirtualNodeShape::Object => {
            let fields = children[node as usize]
                .iter()
                .map(|child| {
                    let name = layout
                        .field_name(&layout.nodes[*child as usize].step)
                        .ok_or_else(|| invalid_layout("an object child is not a field"))?;
                    let group = node_group_type(layout, children, columns, *child)?;
                    Ok(Field::new(name, group, false))
                })
                .collect::<Result<Vec<_>>>()?;
            DataType::Struct(Fields::from(fields))
        }
        VirtualNodeShape::List => {
            let &[element] = children[node as usize].as_slice() else {
                return Err(invalid_layout("a list must have one element node"));
            };
            if layout.nodes[element as usize].step != VirtualPathStep::ListElement {
                return Err(invalid_layout("a list child is not its element"));
            }
            let group = node_group_type(layout, children, columns, element)?;
            DataType::List(Arc::new(Field::new(ELEMENT, group, false)))
        }
    };
    fields.push(Field::new(TYPED_VALUE, typed, true));
    Ok(DataType::Struct(Fields::from(fields)))
}

/// The Arrow type of a `typed_value` leaf. Every integer kind is INT64; the
/// layout tells how its values are decoded.
pub(crate) fn typed_data_type(kind: &VirtualTypedKind) -> DataType {
    match kind {
        VirtualTypedKind::Boolean => DataType::Boolean,
        VirtualTypedKind::String => DataType::LargeUtf8,
        VirtualTypedKind::Binary => DataType::LargeBinary,
        VirtualTypedKind::Integer | VirtualTypedKind::Int64 | VirtualTypedKind::UInt64 => {
            DataType::Int64
        }
        VirtualTypedKind::Float64 => DataType::Float64,
        VirtualTypedKind::Decimal64 { scale } => DataType::Decimal64(18, *scale as i8),
        VirtualTypedKind::Decimal128 { scale } => DataType::Decimal128(38, *scale as i8),
        VirtualTypedKind::Date => DataType::Date32,
        // TimestampTz values are stored in UTC; the layout holds their offset.
        VirtualTypedKind::Timestamp | VirtualTypedKind::TimestampTz { .. } => {
            DataType::Timestamp(TimeUnit::Microsecond, Some(UTC.into()))
        }
        VirtualTypedKind::TimestampNtz => DataType::Timestamp(TimeUnit::Microsecond, None),
    }
}

fn invalid_layout(message: &str) -> ErrorCode {
    ErrorCode::StorageOther(format!("Invalid virtual column layout: {message}"))
}
