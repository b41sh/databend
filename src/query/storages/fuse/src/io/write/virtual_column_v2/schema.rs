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

//! The Arrow schema of a shredded sidecar, derived from its layout alone.
//!
//! Each source is a nullable root group named by its column id; a SQL NULL
//! row is a null root. Every node is a group of a nullable `value` leaf of
//! residual Jsonb bytes and a nullable `typed_value`: a struct of required
//! field groups for an object, a list of required `element` groups for a
//! list, or a leaf of the typed kind for a scalar. The depth-first order of
//! the leaves is the leaf order of the layout.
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
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualPathStepV2;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2;

pub(super) const VALUE: &str = "value";
pub(super) const TYPED_VALUE: &str = "typed_value";
pub(super) const ELEMENT: &str = "element";
const UTC: &str = "UTC";

/// The children of each node, in the order of the layout.
pub(super) fn node_children(layout: &VirtualLayoutV2) -> Vec<Vec<u32>> {
    let mut children = vec![Vec::new(); layout.nodes.len()];
    for (id, node) in layout.nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            children[parent as usize].push(id as u32);
        }
    }
    children
}

/// The Arrow schema of the sidecar of `layout`, which must be valid.
pub(super) fn sidecar_schema(layout: &VirtualLayoutV2) -> Result<SchemaRef> {
    let children = node_children(layout);
    let fields = layout
        .sources
        .iter()
        .map(|source| {
            let group = node_group_type(layout, &children, source.root_node)?;
            Ok(Field::new(source.source_column_id.to_string(), group, true))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Arc::new(Schema::new(fields)))
}

/// The struct of the `value` and `typed_value` of `node`.
pub(super) fn node_group_type(
    layout: &VirtualLayoutV2,
    children: &[Vec<u32>],
    node: u32,
) -> Result<DataType> {
    let mut fields = vec![Field::new(VALUE, DataType::LargeBinary, true)];
    let typed = match &layout.nodes[node as usize].shape {
        VirtualNodeShapeV2::Scalar(kind) => typed_data_type(kind),
        VirtualNodeShapeV2::Object => {
            let fields = children[node as usize]
                .iter()
                .map(|child| {
                    let name = layout
                        .field_name(&layout.nodes[*child as usize].step)
                        .ok_or_else(|| invalid_layout("an object child is not a field"))?;
                    let group = node_group_type(layout, children, *child)?;
                    Ok(Field::new(name, group, false))
                })
                .collect::<Result<Vec<_>>>()?;
            DataType::Struct(Fields::from(fields))
        }
        VirtualNodeShapeV2::List => {
            let &[element] = children[node as usize].as_slice() else {
                return Err(invalid_layout("a list must have one element node"));
            };
            if layout.nodes[element as usize].step != VirtualPathStepV2::ListElement {
                return Err(invalid_layout("a list child is not its element"));
            }
            let group = node_group_type(layout, children, element)?;
            DataType::List(Arc::new(Field::new(ELEMENT, group, false)))
        }
    };
    fields.push(Field::new(TYPED_VALUE, typed, true));
    Ok(DataType::Struct(Fields::from(fields)))
}

/// The Arrow type of a `typed_value` leaf. Every integer kind is INT64; the
/// layout tells how its values are decoded.
pub(super) fn typed_data_type(kind: &VirtualTypedKindV2) -> DataType {
    match kind {
        VirtualTypedKindV2::Boolean => DataType::Boolean,
        VirtualTypedKindV2::String => DataType::LargeUtf8,
        VirtualTypedKindV2::Binary => DataType::LargeBinary,
        VirtualTypedKindV2::Integer | VirtualTypedKindV2::Int64 | VirtualTypedKindV2::UInt64 => {
            DataType::Int64
        }
        VirtualTypedKindV2::Float64 => DataType::Float64,
        VirtualTypedKindV2::Decimal64 { scale } => DataType::Decimal64(18, *scale as i8),
        VirtualTypedKindV2::Decimal128 { scale } => DataType::Decimal128(38, *scale as i8),
        VirtualTypedKindV2::Date => DataType::Date32,
        // TimestampTz values are stored in UTC; the layout holds their offset.
        VirtualTypedKindV2::Timestamp | VirtualTypedKindV2::TimestampTz { .. } => {
            DataType::Timestamp(TimeUnit::Microsecond, Some(UTC.into()))
        }
        VirtualTypedKindV2::TimestampNtz => DataType::Timestamp(TimeUnit::Microsecond, None),
    }
}

fn invalid_layout(message: &str) -> ErrorCode {
    ErrorCode::StorageOther(format!("Invalid virtual column layout: {message}"))
}
