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

use crate::DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS;
use crate::DEFAULT_VIRTUAL_COLUMN_V2_MAX_LEAVES;
use crate::MAX_VIRTUAL_COLUMN_PATH_STATISTICS;
use crate::MAX_VIRTUAL_COLUMN_V2_LEAVES;
use crate::VIRTUAL_COLUMN_FORMAT_VARIANT;

/// Storage format of the virtual columns of a table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VirtualColumnFormat {
    /// Direct and shared columns, described by `VirtualBlockMeta`.
    #[default]
    Legacy,
    /// Shredded Parquet Variant, described by `VirtualBlockMetaV2`.
    Variant,
}

impl VirtualColumnFormat {
    /// The format of the `virtual_column_format` table option. Unknown values
    /// are rejected when the option is set, so they fall back to `Legacy`.
    pub fn from_option(value: Option<&str>) -> Self {
        match value {
            Some(value) if value.eq_ignore_ascii_case(VIRTUAL_COLUMN_FORMAT_VARIANT) => {
                Self::Variant
            }
            _ => Self::Legacy,
        }
    }
}

/// Bounds of [`super::VirtualColumnLayoutPlannerV2`].
///
/// Ratios are in basis points (1/10000), so that a layout does not depend on
/// floating point rounding.
#[derive(Clone, Copy, Debug)]
pub struct VirtualLayoutPolicyV2 {
    /// Parquet leaves of one sidecar, including the metadata and residual
    /// leaves. Every block of a segment records an entry per leaf.
    pub max_leaves: usize,
    /// Distinct paths tracked per source column while collecting statistics.
    pub max_path_statistics: usize,
    /// Nesting depth of a tracked path, counting fields and array elements.
    pub max_depth: usize,
    /// Byte length of an object field name that may be tracked.
    pub max_key_bytes: usize,
    /// Rows a path must appear in, relative to the rows observed.
    pub min_row_coverage_bp: u64,
    /// Values of a path that must have the selected typed kind, relative to
    /// its non-null values, including objects and arrays.
    pub min_kind_share_bp: u64,
}

impl Default for VirtualLayoutPolicyV2 {
    fn default() -> Self {
        Self {
            max_leaves: DEFAULT_VIRTUAL_COLUMN_V2_MAX_LEAVES,
            max_path_statistics: DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS,
            max_depth: 32,
            max_key_bytes: 1024,
            min_row_coverage_bp: 500,
            min_kind_share_bp: 5000,
        }
    }
}

impl VirtualLayoutPolicyV2 {
    /// Clamps the configurable limits to their hard bounds; zero selects the
    /// hard bound, as the legacy policy does.
    pub fn new(max_leaves: usize, max_path_statistics: usize) -> Self {
        let clamp = |value: usize, max: usize| if value == 0 { max } else { value.min(max) };
        Self {
            max_leaves: clamp(max_leaves, MAX_VIRTUAL_COLUMN_V2_LEAVES),
            max_path_statistics: clamp(max_path_statistics, MAX_VIRTUAL_COLUMN_PATH_STATISTICS),
            ..Self::default()
        }
    }
}
