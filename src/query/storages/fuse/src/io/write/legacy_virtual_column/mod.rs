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

//! Builds the sidecars of the legacy virtual columns in memory. They are no longer written:
//! `fuse_virtual_column_build` shows what the format makes of a block, and the tests of its
//! readers need files to read.

mod builder;
mod columnar_tape;
mod layout;
mod parquet_sink;
mod path_statistics;
mod path_trie;
mod policy;

pub use builder::LegacyVirtualColumnBuilder;
pub use builder::LegacyVirtualColumnState;
pub use layout::LegacyVirtualColumnLayout;
pub use layout::LegacyVirtualColumnPath;
pub use path_statistics::JsonPathStatisticsBuilder;
pub use policy::LegacyVirtualColumnLayoutPolicy;
