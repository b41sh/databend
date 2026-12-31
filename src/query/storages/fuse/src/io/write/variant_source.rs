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

//! Access to the values of the source `Variant` columns, for the shredded and the legacy
//! virtual columns.

use databend_common_column::bitmap::Bitmap;
use databend_common_expression::BlockEntry;
use databend_common_expression::Column;
use databend_common_expression::ComputedExpr;
use databend_common_expression::TableDataType;
use databend_common_expression::TableField;
use databend_common_expression::TableSchemaRef;
use databend_common_expression::types::BinaryColumn;

pub(crate) fn is_virtual_column_source_field(field: &TableField) -> bool {
    field.data_type().remove_nullable() == TableDataType::Variant
        && !matches!(field.computed_expr(), Some(ComputedExpr::Virtual(_)))
}

pub(crate) fn extract_variant_fields(schema: &TableSchemaRef) -> (Vec<TableField>, Vec<usize>) {
    let mut fields = Vec::new();
    let mut offsets = Vec::new();
    for (i, field) in schema.fields().iter().enumerate() {
        if is_virtual_column_source_field(field) {
            fields.push(field.clone());
            offsets.push(i);
        }
    }
    (fields, offsets)
}

#[inline]
pub(super) fn fast_variant_column(entry: &BlockEntry) -> Option<(&BinaryColumn, Option<&Bitmap>)> {
    match entry {
        BlockEntry::Column(Column::Variant(bin)) => Some((bin, None)),
        BlockEntry::Column(Column::Nullable(inner)) => match inner.column() {
            Column::Variant(bin) => Some((bin, Some(inner.validity()))),
            _ => None,
        },
        _ => None,
    }
}

/// Canonicalizes non-canonical but readable JSONB bytes (such as objects or
/// nested array elements with unsorted or duplicate keys) via `jsonb::from_slice`.
/// Returns `None` when the input is genuinely unreadable/corrupt JSONB.
pub(super) fn canonicalize_noncanonical_jsonb(row_bytes: &[u8]) -> Option<Vec<u8>> {
    jsonb::from_slice(row_bytes)
        .ok()
        .and_then(|v| v.to_vec().ok())
}
