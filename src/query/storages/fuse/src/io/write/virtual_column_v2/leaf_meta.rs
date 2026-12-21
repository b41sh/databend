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

//! The leaf metadata of a written sidecar.

use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Scalar;
use databend_storages_common_table_meta::meta::VirtualLeafMetasV2;
use databend_storages_common_table_meta::meta::VirtualTypedLeafStatsV2;
use parquet::file::metadata::ParquetMetaData;

/// What the shredder counted for each leaf of a sidecar.
pub(super) struct LeafCounts {
    /// Values that are not null, indexed by leaf ordinal. Parquet statistics
    /// are not written, so null counts come from these.
    pub(super) non_null: Vec<u64>,
    /// Min and max of the `typed_value` leaves whose `value` leaf is all
    /// null, sorted by leaf.
    pub(super) typed_stats: Vec<(u32, Scalar, Scalar)>,
}

/// The leaf metadata of a sidecar of a single row group, whose columns are
/// the leaves of its layout in order.
pub(super) fn leaf_metas(file_meta: &ParquetMetaData, counts: LeafCounts) -> Result<VirtualLeafMetasV2> {
    let [row_group] = file_meta.row_groups() else {
        return Err(ErrorCode::ParquetFileInvalid(format!(
            "A virtual column sidecar must have one row group, but has {}",
            file_meta.row_groups().len()
        )));
    };
    let columns = row_group.columns();
    if columns.len() != counts.non_null.len() {
        return Err(ErrorCode::ParquetFileInvalid(format!(
            "A virtual column sidecar has {} columns, but its layout has {} leaves",
            columns.len(),
            counts.non_null.len()
        )));
    }

    let mut starts = Vec::with_capacity(columns.len());
    let mut lens = Vec::with_capacity(columns.len());
    let mut num_values = Vec::with_capacity(columns.len());
    let mut null_counts = Vec::with_capacity(columns.len());
    for (column, non_null) in columns.iter().zip(&counts.non_null) {
        let (start, len) = column.byte_range();
        let values = column.num_values() as u64;
        // A leaf below a list has a value for each empty or null list too,
        // which the shredder does not count.
        let nulls = values.checked_sub(*non_null).ok_or_else(|| {
            ErrorCode::ParquetFileInvalid(format!(
                "A virtual column leaf has {values} values, fewer than the {non_null} written"
            ))
        })?;
        starts.push(start);
        lens.push(len);
        num_values.push(values);
        null_counts.push(nulls);
    }

    let contiguous = starts
        .iter()
        .zip(&lens)
        .zip(starts.iter().skip(1))
        .all(|((start, len), next)| start + len == *next);
    Ok(VirtualLeafMetasV2 {
        first_offset: starts.first().copied().unwrap_or(0),
        offsets: (!contiguous).then_some(starts),
        lens,
        num_values,
        null_counts,
        typed_stats: counts
            .typed_stats
            .into_iter()
            .map(|(leaf, min, max)| VirtualTypedLeafStatsV2 { leaf, min, max })
            .collect(),
    })
}
