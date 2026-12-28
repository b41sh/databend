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
//! Step 2 shreds the rows of a block into a sidecar of that layout and describes
//! its leaves in a [`VirtualBlockMetaV2`]. Residual values are stored as Jsonb.
//!
//! [`VirtualLayoutV2`]: databend_storages_common_table_meta::meta::VirtualLayoutV2
//! [`VirtualBlockMetaV2`]: databend_storages_common_table_meta::meta::VirtualBlockMetaV2

mod builder;
mod columns;
mod layout;
mod leaf_meta;
mod leaf_tape;
mod planner;
mod policy;
mod residual_keys;
mod schema;
mod shredder;
mod statistics;

pub use builder::VirtualColumnBuilderV2;
pub use builder::VirtualColumnStateV2;
pub(crate) use builder::VirtualWritePlanV2;
pub use planner::VirtualColumnLayoutPlannerV2;
pub use policy::VirtualColumnFormat;
pub use policy::VirtualLayoutPolicyV2;
/// The sidecar schema pieces that readers rebuild the read leaves with.
pub(crate) use schema::ELEMENT;
pub(crate) use schema::TYPED_VALUE;
pub(crate) use schema::VALUE;
pub(crate) use schema::typed_data_type;

// TODO(virtual-column-v2): INSERT does not write shredded sidecars yet.
