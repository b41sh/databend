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

pub(crate) mod block_index;
mod block_statistics_writer;
mod block_writer;
mod bloom_index_writer;
mod inverted_index_merge;
mod inverted_index_writer;
mod legacy_virtual_column;
mod legacy_virtual_segment_schema;
mod meta_writer;
mod spatial_index_writer;
mod stream;
mod variant_source;
mod vector_index_writer;
mod virtual_block_builder;
mod virtual_column;
mod write_settings;

pub use block_statistics_writer::BlockStats;
pub use block_statistics_writer::BlockStatsBuilder;
pub use block_statistics_writer::build_column_hlls;
pub use block_writer::BlockBuilder;
pub use block_writer::BlockSerialization;
pub use block_writer::BlockWriter;
pub use block_writer::serialize_block;
pub use block_writer::write_data;
pub use bloom_index_writer::BloomIndexRebuilder;
pub use bloom_index_writer::BloomIndexState;
pub(crate) use bloom_index_writer::BloomIndexWriteSpec;
pub use inverted_index_writer::InvertedIndexBuilder;
pub use inverted_index_writer::InvertedIndexWriter;
pub(crate) use inverted_index_writer::create_index_schema;
pub(crate) use inverted_index_writer::create_inverted_index_builders;
pub(crate) use inverted_index_writer::create_text_analyzer;
pub(crate) use inverted_index_writer::create_tokenizer_manager;
pub use legacy_virtual_column::JsonPathStatisticsBuilder;
pub use legacy_virtual_column::LegacyVirtualColumnBuilder;
pub use legacy_virtual_column::LegacyVirtualColumnLayout;
pub use legacy_virtual_column::LegacyVirtualColumnLayoutPolicy;
pub use legacy_virtual_column::LegacyVirtualColumnPath;
pub use legacy_virtual_column::LegacyVirtualColumnState;
pub use legacy_virtual_segment_schema::build_legacy_virtual_segment_schema;
pub use meta_writer::CachedMetaWriter;
pub use meta_writer::MetaWriter;
pub use spatial_index_writer::SpatialIndexBuilder;
pub(crate) use spatial_index_writer::SpatialIndexState;
pub(crate) use stream::StreamBlockBuilder;
pub(crate) use stream::StreamBlockProperties;
pub(crate) use variant_source::extract_variant_fields;
pub(crate) use variant_source::is_virtual_column_source_field;
pub use vector_index_writer::VectorIndexBuilder;
pub use vector_index_writer::VectorIndexSearchOptions;
pub use virtual_block_builder::VirtualBlockBuilder;
pub use virtual_block_builder::VirtualColumnState;
pub(crate) use virtual_column::DominantVirtualLayout;
pub(crate) use virtual_column::ELEMENT as VIRTUAL_ELEMENT;
pub(crate) use virtual_column::TYPED_VALUE as VIRTUAL_TYPED_VALUE;
pub(crate) use virtual_column::VALUE as VIRTUAL_VALUE;
pub use virtual_column::VirtualColumnBuilder;
pub use virtual_column::VirtualColumnLayoutPlanner;
pub use virtual_column::VirtualLayoutPolicy;
pub use virtual_column::VirtualSidecar;
pub(crate) use virtual_column::VirtualWritePlan;
pub(crate) use virtual_column::typed_data_type as virtual_typed_data_type;
pub use write_settings::MAX_BLOCK_UNCOMPRESSED_SIZE;
pub use write_settings::WriteSettings;

pub(crate) use crate::io::write::spatial_index_writer::SpatialIndexResult;
