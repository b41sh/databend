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
use databend_common_expression::types::NumberScalar;
use databend_storages_common_table_meta::meta::VirtualLeafMetas;
use databend_storages_common_table_meta::meta::VirtualTypedLeafStats;
use parquet::file::metadata::ParquetMetaData;

/// What the shredder counted for each leaf of a sidecar.
pub(super) struct LeafCounts {
    /// Values that are not null, indexed by leaf ordinal. Parquet statistics
    /// are not written, so the counts come from the shredder.
    pub(super) non_null: Vec<u64>,
    /// The Parquet column of each leaf, indexed by leaf ordinal; `None` for a
    /// `value` leaf without a value, which is not written.
    pub(super) columns: Vec<Option<usize>>,
    /// Min and max of the `typed_value` leaves whose `value` leaf holds
    /// nothing but JSON nulls, if anything, sorted by leaf, with whether it
    /// holds JSON nulls.
    pub(super) typed_stats: Vec<(u32, Scalar, Scalar, bool)>,
    pub(super) json_null_only: Vec<u32>,
}

impl LeafCounts {
    pub(super) fn has_narrow_integer_range(&self, leaf: u32) -> bool {
        let Ok(index) = self.typed_stats.binary_search_by_key(&leaf, |s| s.0) else {
            return false;
        };
        let (_, min, max, _) = &self.typed_stats[index];
        matches!((min, max), (
            Scalar::Number(NumberScalar::Int64(lo)),
            Scalar::Number(NumberScalar::Int64(hi)),
        ) if lo.abs_diff(*hi) <= i32::MAX as u64)
    }
}

/// The leaf metadata of a sidecar of a single row group, whose columns are
/// the leaves of its layout in order, without those it omits.
pub(super) fn leaf_metas(
    file_meta: &ParquetMetaData,
    counts: LeafCounts,
) -> Result<VirtualLeafMetas> {
    let [row_group] = file_meta.row_groups() else {
        return Err(ErrorCode::ParquetFileInvalid(format!(
            "A virtual column sidecar must have one row group, but has {}",
            file_meta.row_groups().len()
        )));
    };
    let columns = row_group.columns();
    let non_null_counts = counts
        .non_null
        .iter()
        .zip(&counts.columns)
        .filter_map(|(non_null, column)| column.map(|_| *non_null))
        .collect::<Vec<_>>();
    if columns.len() != non_null_counts.len() {
        return Err(ErrorCode::ParquetFileInvalid(format!(
            "A virtual column sidecar has {} columns, but {} leaves to write",
            columns.len(),
            non_null_counts.len()
        )));
    }

    let mut starts = Vec::with_capacity(columns.len());
    let mut lens = Vec::with_capacity(columns.len());
    for (column, non_null) in columns.iter().zip(&non_null_counts) {
        let (start, len) = column.byte_range();
        // A leaf below a list has a value for each empty or null list too,
        // which the shredder does not count.
        if (column.num_values() as u64) < *non_null {
            return Err(ErrorCode::ParquetFileInvalid(format!(
                "A virtual column leaf has {} values, fewer than the {non_null} written",
                column.num_values()
            )));
        }
        starts.push(start);
        lens.push(len);
    }

    let contiguous = starts
        .iter()
        .zip(&lens)
        .zip(starts.iter().skip(1))
        .all(|((start, len), next)| start + len == *next);
    let omitted = (0..)
        .zip(&counts.columns)
        .filter_map(|(leaf, column)| column.is_none().then_some(leaf));
    Ok(VirtualLeafMetas {
        omitted_leaves: VirtualLeafMetas::encode_omitted_leaves(omitted),
        first_offset: starts.first().copied().unwrap_or(0),
        offsets: (!contiguous).then_some(starts),
        lens,
        non_null_counts,
        json_null_only: counts.json_null_only,
        typed_stats: counts
            .typed_stats
            .into_iter()
            .map(
                |(leaf, min, max, residual_json_nulls)| VirtualTypedLeafStats {
                    leaf,
                    min,
                    max,
                    residual_json_nulls,
                },
            )
            .collect(),
    })
}
