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

use arrow_array::ArrayRef;
use arrow_array::builder::ArrayBuilder;
use arrow_array::builder::BinaryViewBuilder;
use arrow_buffer::Buffer;
use arrow_buffer::bit_util::get_bit;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Scalar;
use jsonb::LeafKind;
use jsonb::LeafSpan;

use crate::statistics::trim_column_min_max;

/// A row in a pinned Variant buffer. Constant and non-contiguous entries
/// have no stable buffer and are copied into the view builder instead.
pub(super) type RowBuffer<'a> = Option<(&'a Buffer, usize)>;

/// The Arrow view itself is the tape cell: short payloads fit inline, long
/// ones reference the source until this leaf is drained by the Parquet writer.
#[derive(Debug, Default)]
pub(super) struct LeafTape {
    views: BinaryViewBuilder,
    // Batches are visited in order. The builder owns the registered buffer,
    // so its address cannot be recycled while these views are live.
    last: Option<(usize, usize, u32)>,
}

impl LeafTape {
    pub(super) fn push_null(&mut self) {
        self.views.append_null();
    }

    pub(super) fn push(&mut self, span: LeafSpan, doc: &[u8], source: RowBuffer<'_>) -> Result<()> {
        let skip = usize::from(span.kind() == LeafKind::Binary);
        let start = span.payload_offset() + skip;
        let end = span.payload_offset() + span.payload_len();
        let bytes = doc
            .get(start..end)
            .ok_or_else(|| ErrorCode::BadBytes("Invalid Jsonb leaf"))?;
        if let Some((buffer, base)) = source
            && bytes.len() > 12
            && buffer.len() < u32::MAX as usize
        {
            let addr = buffer.as_ptr() as usize;
            let id = match self.last {
                Some((ptr, len, id)) if ptr == addr && len == buffer.len() => id,
                _ => {
                    let id = self.views.append_block(buffer.clone());
                    self.last = Some((addr, buffer.len(), id));
                    id
                }
            };
            self.views
                .try_append_view(id, (base + start) as u32, bytes.len() as u32)?;
        } else {
            self.views.try_append_value(bytes)?;
        }
        Ok(())
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &[u8]> {
        let validity = self.views.validity_slice();
        (0..self.views.len())
            .filter(move |&i| validity.is_none_or(|bits| get_bit(bits, i)))
            .map(|i| self.views.get_value(i))
    }

    pub(super) fn string_bounds(&self) -> Option<(Scalar, Scalar)> {
        let mut values = self.values();
        let first = values.next()?;
        let (lo, hi) = values.fold((first, first), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let string = |v: &[u8]| {
            std::str::from_utf8(v)
                .ok()
                .map(|s| Scalar::String(s.to_owned()))
        };
        let (min, max) = trim_column_min_max(string(lo)?, string(hi)?, None);
        (!max.is_null()).then_some((min, max))
    }

    pub(super) fn finish(&mut self, string: bool) -> Result<ArrayRef> {
        self.last = None;
        let array = self.views.finish();
        if string {
            Ok(Arc::new(array.to_string_view()?))
        } else {
            Ok(Arc::new(array))
        }
    }
}
