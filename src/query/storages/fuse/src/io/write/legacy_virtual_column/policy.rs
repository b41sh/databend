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

use crate::DEFAULT_VIRTUAL_COLUMN_MAX_DIRECT_COLUMNS;
use crate::DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS;

#[derive(Clone, Copy, Debug)]
pub struct LegacyVirtualColumnLayoutPolicy {
    pub max_direct_columns: usize,
    pub max_path_statistics: usize,
}

impl Default for LegacyVirtualColumnLayoutPolicy {
    fn default() -> Self {
        Self {
            max_direct_columns: DEFAULT_VIRTUAL_COLUMN_MAX_DIRECT_COLUMNS,
            max_path_statistics: DEFAULT_VIRTUAL_COLUMN_MAX_PATH_STATISTICS,
        }
    }
}

#[inline]
pub(super) fn clamp_policy_limit(configured: usize, max_default: usize) -> usize {
    if configured == 0 {
        max_default
    } else {
        configured.min(max_default)
    }
}
