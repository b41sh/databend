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

use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualNodeShape;

use crate::DEFAULT_VIRTUAL_COLUMN_MAX_DIRECT_COLUMNS;
use crate::DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS;
use crate::MAX_VIRTUAL_COLUMN_DIRECT_COLUMNS;
use crate::MAX_VIRTUAL_COLUMN_PATH_STATISTICS;

/// Bounds of [`super::VirtualColumnLayoutPlanner`].
///
/// Ratios are in basis points (1/10000), so that a layout does not depend on
/// floating point rounding.
#[derive(Clone, Copy, Debug)]
pub struct VirtualLayoutPolicy {
    /// Paths of all source columns together that one sidecar shreds, and the
    /// objects and arrays above them other than the roots. Each one adds a
    /// node to the layout and at most two leaves to every sidecar.
    pub max_columns: usize,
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

impl Default for VirtualLayoutPolicy {
    fn default() -> Self {
        Self {
            max_columns: DEFAULT_VIRTUAL_COLUMN_MAX_DIRECT_COLUMNS,
            max_path_statistics: DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS,
            max_depth: 32,
            max_key_bytes: 1024,
            min_row_coverage_bp: 500,
            min_kind_share_bp: 5000,
        }
    }
}

impl VirtualLayoutPolicy {
    /// Clamps the configurable limits to their hard bounds; zero selects the
    /// hard bound, as the legacy policy does.
    pub fn new(max_columns: usize, max_path_statistics: usize) -> Self {
        let clamp = |value: usize, max: usize| if value == 0 { max } else { value.min(max) };
        Self {
            max_columns: clamp(max_columns, MAX_VIRTUAL_COLUMN_DIRECT_COLUMNS),
            max_path_statistics: clamp(max_path_statistics, MAX_VIRTUAL_COLUMN_PATH_STATISTICS),
            ..Self::default()
        }
    }

    /// Whether `layout` is within the limits, so that new sidecars may use it.
    /// It may have been planned before the limits of the table were lowered.
    pub fn allows(&self, layout: &VirtualLayout) -> bool {
        let columns = layout
            .nodes
            .iter()
            .filter(|node| {
                node.parent.is_some() || matches!(node.shape, VirtualNodeShape::Scalar(_))
            })
            .count();
        columns <= self.max_columns
    }
}
