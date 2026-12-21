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

//! Shredded Parquet Variant virtual columns (`virtual_column_format = 'variant'`).
//!
//! Step 1 plans a segment-local [`VirtualLayoutV2`] from the observed shapes and
//! scalar types of the source Variant values, including the fields inside arrays.
//!
//! [`VirtualLayoutV2`]: databend_storages_common_table_meta::meta::VirtualLayoutV2

mod layout;
mod planner;
mod policy;
mod statistics;

pub use planner::VirtualColumnLayoutPlannerV2;
pub use policy::VirtualColumnFormat;
pub use policy::VirtualLayoutPolicyV2;

// TODO(virtual-column-v2): step 2, the shredder that writes a sidecar from a
// layout, and the Arrow schema of a layout shared with the reader.
