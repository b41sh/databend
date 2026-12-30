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

//! Metadata of virtual columns stored as shredded Parquet Variant sidecars.
//!
//! A segment owns a small table of layouts. Each layout describes the shredded
//! shape of one or more source Variant columns and assigns every Parquet leaf of
//! the sidecar a leaf ordinal. A block refers to one layout and records where
//! each leaf ordinal is stored in its own sidecar. Paths are stored only in the
//! layout, so blocks of a segment share them.

use std::hash::Hasher;
use std::ops::Range;
use std::sync::Arc;

use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::ColumnId;
use databend_common_expression::Scalar;
use databend_common_frozen_api::FrozenAPI;
use serde::Deserialize;
use serde::Serialize;
use siphasher::sip::SipHasher13;
use siphasher::sip128::Hasher128;
use siphasher::sip128::SipHasher24;

use crate::meta::BlockMeta;
use crate::meta::Compression;
use crate::meta::Location;
use crate::meta::v2::statistics::deserialize_index_scalar;
use crate::meta::v2::statistics::serialize_index_scalar;

/// Version of the layout and block metadata defined in this module.
pub const VIRTUAL_LAYOUT_V2_FORMAT_VERSION: u16 = 1;

/// Residual `value` leaves hold Jsonb bytes as Databend stores them: the
/// value that does not match its node, or an object of the fields that are
/// not shredded. Rows a shredder cannot walk are kept verbatim at the root.
pub const VIRTUAL_RESIDUAL_ENCODING_JSONB: u16 = 1;

/// Distinct layouts a segment that is written may hold. Each one is stored in
/// the segment summary and projected by every query that reads the segment.
/// A sidecar whose layout does not fit is dropped from its block, which then
/// reads its source columns. Readers accept segments with more layouts.
pub const VIRTUAL_LAYOUTS_V2_MAX_PER_SEGMENT: usize = 64;

/// Segment-local table of shredded Variant layouts.
///
/// Usually holds one layout. Compaction may keep blocks written with different
/// layouts in one segment; each block selects its layout by index.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualSegmentLayoutsV2 {
    pub format_version: u16,
    /// Encoding of the residual `value` leaves, such as
    /// [`VIRTUAL_RESIDUAL_ENCODING_JSONB`].
    pub residual_encoding: u16,
    pub layouts: Vec<VirtualLayoutV2>,
}

/// Shredded shape of all source Variant columns in one sidecar.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualLayoutV2 {
    /// [`Self::fingerprint`] of the other fields of the layout. The sidecar
    /// Parquet schema is derived from the layout alone, so equal fingerprints
    /// mean equal schemas; it keys schema caches, tells whether blocks share
    /// a layout, and binds a block to the layout its sidecar was written with.
    pub schema_fingerprint: [u8; 16],
    /// Number of Parquet leaves in the sidecar. Leaf ordinals follow the
    /// depth-first order of the Parquet schema.
    pub leaf_count: u32,
    /// Object field names, referenced by `VirtualPathStepV2::Field`.
    pub names: Vec<String>,
    /// Sorted by `source_column_id`, in the order of the sidecar root fields.
    pub sources: Vec<VirtualSourceLayoutV2>,
    /// Nodes of all sources in preorder. A node id is its index here, so a
    /// parent always precedes its children.
    pub nodes: Vec<VirtualLayoutNodeV2>,
}

/// Root of one source Variant column in a layout.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualSourceLayoutV2 {
    pub source_column_id: ColumnId,
    pub root_node: u32,
}

/// One node of a shredded Variant schema.
///
/// Every node has a `value` leaf holding, as Jsonb, values that do not match
/// its shape and object fields that are not shredded. Only scalar nodes have
/// a `typed_value` leaf; the `typed_value` of objects and lists is a group.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualLayoutNodeV2 {
    pub parent: Option<u32>,
    pub step: VirtualPathStepV2,
    pub shape: VirtualNodeShapeV2,
    pub value_leaf: u32,
    pub typed_value_leaf: Option<u32>,
}

/// How a node is reached from its parent. Array indexes of all rows are
/// normalized to `ListElement`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub enum VirtualPathStepV2 {
    Root,
    /// Index into `VirtualLayoutV2::names`.
    Field(u32),
    ListElement,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub enum VirtualNodeShapeV2 {
    Object,
    List,
    Scalar(VirtualTypedKindV2),
}

/// Jsonb values stored in the `typed_value` leaf of a scalar node.
///
/// Only values of exactly this kind, including its parameters, are shredded,
/// and only if decoding the typed value encodes the same Jsonb bytes again.
/// Every other value, including Jsonb null, Decimal256, Interval and other
/// timezone offsets, is kept as Jsonb in the `value` leaf, so a layout never
/// changes a stored value.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub enum VirtualTypedKindV2 {
    /// Parquet BOOLEAN.
    Boolean,
    /// Parquet BYTE_ARRAY (STRING).
    String,
    /// Parquet BYTE_ARRAY. Stored verbatim.
    Binary,
    /// Parquet INT64. Negative Int64 and UInt64 up to `i64::MAX`; the sign of
    /// the stored value selects the Jsonb number type when it is decoded.
    Integer,
    /// Parquet INT64. Every Int64, decoded as Int64.
    Int64,
    /// Parquet INT64. UInt64 up to `i64::MAX`, decoded as UInt64.
    UInt64,
    /// Parquet DOUBLE, bit-exact.
    Float64,
    /// Parquet DECIMAL(18, scale). Only Decimal64 values with this scale.
    Decimal64 { scale: u8 },
    /// Parquet DECIMAL(38, scale). Only Decimal128 values with this scale.
    Decimal128 { scale: u8 },
    /// Parquet DATE, days since epoch.
    Date,
    /// Parquet TIMESTAMP(MICROS, UTC).
    Timestamp,
    /// Parquet TIMESTAMP(MICROS, local).
    TimestampNtz,
    /// Parquet TIMESTAMP(MICROS, UTC) of TimestampTz values with this offset in
    /// seconds; the offset is restored when the value is decoded.
    TimestampTz { offset: i32 },
}

/// Block-level metadata of a shredded Variant sidecar.
///
/// Must be `None` in any block whose data is rewritten. While the source
/// columns are kept in the block, a reader that ignores this field still
/// returns correct results from the source columns.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualBlockMetaV2 {
    /// Index into `VirtualSegmentLayoutsV2::layouts` of the owning segment.
    pub layout_index: u16,
    /// `VirtualLayoutV2::schema_fingerprint` of the layout the sidecar was
    /// written with. The index is local to a segment and is rewritten when
    /// the block moves; the fingerprint is not, so a block that ends up
    /// pointing at another layout fails validation and reads its source
    /// columns. All zero in metadata written before it was recorded, which
    /// matches no layout.
    #[serde(default)]
    pub layout_fingerprint: [u8; 16],
    pub location: Location,
    pub file_size: u64,
    pub compression: Compression,
    /// Must equal `BlockMeta::row_count`.
    pub row_count: u64,
    pub leaves: VirtualLeafMetasV2,
    /// Source columns removed from the data block, so the sidecar is their only
    /// copy. Always empty until removing source columns is supported, which
    /// also requires a segment format that older binaries reject.
    #[serde(default)]
    pub authoritative_sources: Vec<ColumnId>,
    /// Values of the sources, one per row and source, kept whole in the
    /// `value` of their root because they could not be shredded; `None` if
    /// not recorded. Such a value can hold any path in its root `value`.
    #[serde(default)]
    pub unshredded_rows: Option<u64>,
    /// The hashed keys of the residual objects of the object nodes; `None`
    /// if not recorded, in which case any key may be in any residual object.
    #[serde(default)]
    pub residual_key_hashes: Option<VirtualResidualKeysV2>,
    /// `(node, length of its longest array in the block)` of every list node,
    /// sorted by node; `None` if not recorded, in which case an array may
    /// have any length. Arrays below a list count per parent element.
    #[serde(default)]
    pub list_max_lens: Option<Vec<(u32, u32)>>,
}

/// The keys that the residual `value` objects of the object nodes of a
/// sidecar hold, as hashes. A field of the layout is never in the residual of
/// its object, so these are keys outside the layout. A hash may collide,
/// which only makes a reader read a `value` leaf it could skip.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, FrozenAPI)]
pub struct VirtualResidualKeysV2 {
    /// [`Self::key_hash`] of every residual key of every object node, as
    /// sorted, distinct little-endian `u32`s. One allocation, whatever the
    /// number of keys.
    #[serde(with = "serde_bytes")]
    pub key_hashes: Vec<u8>,
    /// Object nodes, sorted, whose residual objects may hold any key: they
    /// had too many keys to record.
    pub any_key_nodes: Vec<u32>,
}

impl VirtualResidualKeysV2 {
    /// The hash of `key` in the residual object of `node`: the low 32 bits
    /// of SipHash-1-3, with zero keys, of the little-endian node and the key
    /// bytes. Persisted, so it must not change.
    pub fn key_hash(node: u32, key: &str) -> u32 {
        let mut hasher = SipHasher13::new();
        hasher.write(&node.to_le_bytes());
        hasher.write(key.as_bytes());
        hasher.finish() as u32
    }

    /// Encodes sorted, distinct hashes as [`Self::key_hashes`].
    pub fn encode_key_hashes(hashes: &[u32]) -> Vec<u8> {
        hashes.iter().flat_map(|hash| hash.to_le_bytes()).collect()
    }

    pub fn key_hash_count(&self) -> usize {
        self.key_hashes.len() / 4
    }

    fn key_hash_at(&self, index: usize) -> u32 {
        let start = index * 4;
        u32::from_le_bytes([
            self.key_hashes[start],
            self.key_hashes[start + 1],
            self.key_hashes[start + 2],
            self.key_hashes[start + 3],
        ])
    }

    /// Whether the residual object of `node` may hold `key` in some row.
    pub fn may_contain(&self, node: u32, key: &str) -> bool {
        if self.any_key_nodes.binary_search(&node).is_ok() {
            return true;
        }
        let hash = Self::key_hash(node, key);
        let (mut low, mut high) = (0, self.key_hash_count());
        while low < high {
            let middle = low + (high - low) / 2;
            match self.key_hash_at(middle).cmp(&hash) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }

    fn validate(&self, layout: &VirtualLayoutV2) -> Result<()> {
        if self.key_hashes.len() % 4 != 0 {
            return Err(invalid_block_meta("residual key hashes are not u32s"));
        }
        if !(1..self.key_hash_count())
            .all(|index| self.key_hash_at(index - 1) < self.key_hash_at(index))
        {
            return Err(invalid_block_meta(
                "residual key hashes are not sorted and unique",
            ));
        }
        if !self.any_key_nodes.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(invalid_block_meta(
                "residual key nodes are not sorted and unique",
            ));
        }
        if !self
            .any_key_nodes
            .iter()
            .all(|node| layout.node(*node).map(|n| &n.shape) == Some(&VirtualNodeShapeV2::Object))
        {
            return Err(invalid_block_meta(
                "residual keys of a node that is not an object",
            ));
        }
        Ok(())
    }
}

/// Column chunk metadata of all leaves of a sidecar, indexed by leaf ordinal.
///
/// Stored column-wise to avoid repeating field names per leaf.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualLeafMetasV2 {
    /// Start of leaf 0. When `offsets` is `None`, the column chunks are
    /// contiguous and leaf `i` starts where leaf `i - 1` ends.
    pub first_offset: u64,
    /// Explicit start of every leaf, for sidecars whose chunks are not contiguous.
    pub offsets: Option<Vec<u64>>,
    pub lens: Vec<u64>,
    /// Values that are not null in each leaf. A leaf below a list counts
    /// list elements. Empty in metadata written before it was recorded, which
    /// then fails validation, so that the sidecar is not used.
    #[serde(default)]
    pub non_null_counts: Vec<u64>,
    /// Sorted by `leaf`. Only for `typed_value` leaves whose paired `value`
    /// leaf holds nothing but JSON nulls, if anything: other residual values
    /// could match any predicate.
    pub typed_stats: Vec<VirtualTypedLeafStatsV2>,
    /// Sorted typed leaf ordinals without min/max whose nonempty residual
    /// contains only JSON null. Older blocks without proof must read `value`.
    #[serde(default)]
    pub json_null_only: Vec<u32>,
}

/// Min and max of a `typed_value` leaf. Below a list they are element-level.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualTypedLeafStatsV2 {
    pub leaf: u32,
    #[serde(
        serialize_with = "serialize_index_scalar",
        deserialize_with = "deserialize_index_scalar"
    )]
    pub min: Scalar,
    #[serde(
        serialize_with = "serialize_index_scalar",
        deserialize_with = "deserialize_index_scalar"
    )]
    pub max: Scalar,
    /// Whether some values of the path are JSON null, kept in the paired
    /// `value` leaf and not covered by `min` and `max`. A JSON null cast to
    /// a SQL type is NULL, so the stats still bound typed comparisons; a
    /// predicate on the Variant value itself, or one true for NULL, cannot
    /// use them.
    #[serde(default)]
    pub residual_json_nulls: bool,
}

impl VirtualSegmentLayoutsV2 {
    pub fn layout(&self, index: u16) -> Option<&VirtualLayoutV2> {
        self.layouts.get(index as usize)
    }

    pub fn validate(&self) -> Result<()> {
        if self.format_version != VIRTUAL_LAYOUT_V2_FORMAT_VERSION {
            return Err(ErrorCode::Unimplemented(format!(
                "Unsupported virtual column layout format version {}",
                self.format_version
            )));
        }
        if self.layouts.len() > u16::MAX as usize + 1 {
            return Err(invalid_layout("too many layouts in a segment"));
        }
        if self.residual_encoding != VIRTUAL_RESIDUAL_ENCODING_JSONB {
            return Err(ErrorCode::Unimplemented(format!(
                "Unsupported virtual column residual encoding {}",
                self.residual_encoding
            )));
        }
        self.layouts.iter().try_for_each(VirtualLayoutV2::validate)
    }
}

impl VirtualLayoutV2 {
    pub fn node(&self, id: u32) -> Option<&VirtualLayoutNodeV2> {
        self.nodes.get(id as usize)
    }

    pub fn source(&self, source_column_id: ColumnId) -> Option<&VirtualSourceLayoutV2> {
        self.sources
            .binary_search_by_key(&source_column_id, |source| source.source_column_id)
            .ok()
            .map(|index| &self.sources[index])
    }

    pub fn field_name(&self, step: &VirtualPathStepV2) -> Option<&str> {
        match step {
            VirtualPathStepV2::Field(name) => self.names.get(*name as usize).map(String::as_str),
            VirtualPathStepV2::Root | VirtualPathStepV2::ListElement => None,
        }
    }

    /// The fingerprint of every field of the layout but `schema_fingerprint`:
    /// the 128-bit SipHash-2-4, with zero keys, of the encoding below, with
    /// integers in little endian. Persisted in layouts and in block metadata
    /// and checked when they are read, so neither the hash nor the encoding
    /// may change: a different result makes every stored sidecar unreadable.
    /// A new node shape or typed kind takes a new tag and leaves the encoding
    /// of the existing ones as it is.
    pub fn fingerprint(&self) -> [u8; 16] {
        fn u32(hasher: &mut SipHasher24, value: u32) {
            hasher.write(&value.to_le_bytes());
        }
        fn option(hasher: &mut SipHasher24, value: Option<u32>) {
            match value {
                Some(value) => {
                    hasher.write(&[1]);
                    u32(hasher, value);
                }
                None => hasher.write(&[0]),
            }
        }
        let hasher = &mut SipHasher24::new();
        u32(hasher, VIRTUAL_LAYOUT_V2_FORMAT_VERSION as u32);
        u32(hasher, self.leaf_count);
        u32(hasher, self.names.len() as u32);
        for name in &self.names {
            u32(hasher, name.len() as u32);
            hasher.write(name.as_bytes());
        }
        u32(hasher, self.sources.len() as u32);
        for source in &self.sources {
            u32(hasher, source.source_column_id);
            u32(hasher, source.root_node);
        }
        u32(hasher, self.nodes.len() as u32);
        for node in &self.nodes {
            option(hasher, node.parent);
            match node.step {
                VirtualPathStepV2::Root => hasher.write(&[0]),
                VirtualPathStepV2::Field(name) => {
                    hasher.write(&[1]);
                    u32(hasher, name);
                }
                VirtualPathStepV2::ListElement => hasher.write(&[2]),
            }
            match &node.shape {
                VirtualNodeShapeV2::Object => hasher.write(&[0]),
                VirtualNodeShapeV2::List => hasher.write(&[1]),
                VirtualNodeShapeV2::Scalar(kind) => {
                    let (tag, param) = match kind {
                        VirtualTypedKindV2::Boolean => (0, 0),
                        VirtualTypedKindV2::String => (1, 0),
                        VirtualTypedKindV2::Binary => (2, 0),
                        VirtualTypedKindV2::Integer => (3, 0),
                        VirtualTypedKindV2::Int64 => (4, 0),
                        VirtualTypedKindV2::UInt64 => (5, 0),
                        VirtualTypedKindV2::Float64 => (6, 0),
                        VirtualTypedKindV2::Decimal64 { scale } => (7, *scale as u32),
                        VirtualTypedKindV2::Decimal128 { scale } => (8, *scale as u32),
                        VirtualTypedKindV2::Date => (9, 0),
                        VirtualTypedKindV2::Timestamp => (10, 0),
                        VirtualTypedKindV2::TimestampNtz => (11, 0),
                        VirtualTypedKindV2::TimestampTz { offset } => (12, *offset as u32),
                    };
                    hasher.write(&[2, tag]);
                    u32(hasher, param);
                }
            }
            u32(hasher, node.value_leaf);
            option(hasher, node.typed_value_leaf);
        }
        hasher.finish128().as_bytes()
    }

    /// Checks the fingerprint, the node tree and that every leaf ordinal is
    /// used exactly once. The physical Parquet schema is derived from the
    /// layout, so the fingerprint covers it too.
    pub fn validate(&self) -> Result<()> {
        if self.schema_fingerprint != self.fingerprint() {
            return Err(invalid_layout("the fingerprint does not match"));
        }
        let mut leaves = vec![false; self.leaf_count as usize];
        let mut use_leaf = |leaf: u32| match leaves.get_mut(leaf as usize) {
            Some(used) if !*used => {
                *used = true;
                Ok(())
            }
            Some(_) => Err(invalid_layout(format!("leaf {leaf} is used twice"))),
            None => Err(invalid_layout(format!("leaf {leaf} is out of range"))),
        };

        if !self
            .sources
            .windows(2)
            .all(|pair| pair[0].source_column_id < pair[1].source_column_id)
        {
            return Err(invalid_layout("sources are not sorted and unique"));
        }
        let mut roots = vec![false; self.nodes.len()];
        for source in &self.sources {
            match roots.get_mut(source.root_node as usize) {
                Some(root) if !*root => *root = true,
                _ => return Err(invalid_layout("invalid or shared source root node")),
            }
        }

        for (id, node) in self.nodes.iter().enumerate() {
            let parent_shape = match node.parent {
                Some(parent) if (parent as usize) < id => Some(&self.nodes[parent as usize].shape),
                Some(_) => return Err(invalid_layout("parent does not precede node")),
                None => None,
            };
            if roots[id] != node.parent.is_none() {
                return Err(invalid_layout(format!(
                    "node {id}: source roots must be exactly the nodes without a parent"
                )));
            }
            let step_matches_parent = match (&node.step, parent_shape) {
                (VirtualPathStepV2::Root, None) => true,
                (VirtualPathStepV2::Field(name), Some(VirtualNodeShapeV2::Object)) => {
                    (*name as usize) < self.names.len()
                }
                (VirtualPathStepV2::ListElement, Some(VirtualNodeShapeV2::List)) => true,
                _ => false,
            };
            if !step_matches_parent {
                return Err(invalid_layout(format!("invalid step of node {id}")));
            }
            use_leaf(node.value_leaf)?;
            match (&node.shape, node.typed_value_leaf) {
                (VirtualNodeShapeV2::Scalar(_), Some(leaf)) => use_leaf(leaf)?,
                (VirtualNodeShapeV2::Object | VirtualNodeShapeV2::List, None) => (),
                _ => return Err(invalid_layout(format!("invalid typed leaf of node {id}"))),
            }
        }

        if leaves.iter().any(|used| !used) {
            return Err(invalid_layout("some leaves are not assigned"));
        }
        // Object fields of one parent must be unique; readers look them up by name.
        let mut fields = self
            .nodes
            .iter()
            .filter_map(|node| match node.step {
                VirtualPathStepV2::Field(name) => Some((node.parent, &self.names[name as usize])),
                _ => None,
            })
            .collect::<Vec<_>>();
        fields.sort_unstable();
        if fields.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid_layout("duplicate object field"));
        }
        Ok(())
    }
}

impl VirtualBlockMetaV2 {
    /// Checks this block against the layout table of its segment.
    pub fn validate(&self, layouts: &VirtualSegmentLayoutsV2, block_row_count: u64) -> Result<()> {
        let layout = layouts
            .layout(self.layout_index)
            .ok_or_else(|| invalid_block_meta("unknown layout index"))?;
        self.validate_layout(layout, block_row_count)
    }

    /// Checks this block against the layout its sidecar was written with,
    /// whatever its index in a layout table.
    pub fn validate_layout(&self, layout: &VirtualLayoutV2, block_row_count: u64) -> Result<()> {
        self.validated_ranges(layout, block_row_count).map(drop)
    }

    pub fn validated_ranges(
        &self,
        layout: &VirtualLayoutV2,
        block_row_count: u64,
    ) -> Result<Vec<Range<u64>>> {
        if self.row_count != block_row_count {
            return Err(invalid_block_meta("row count differs from the block"));
        }
        if self.layout_fingerprint != layout.schema_fingerprint {
            return Err(invalid_block_meta(
                "the sidecar was written with another layout",
            ));
        }
        let leaves = &self.leaves;
        let leaf_count = layout.leaf_count as usize;
        if leaves.lens.len() != leaf_count
            || leaves.non_null_counts.len() != leaf_count
            || leaves
                .offsets
                .as_ref()
                .is_some_and(|offsets| offsets.len() != leaf_count)
        {
            return Err(invalid_block_meta("leaf count differs from the layout"));
        }
        let ranges = leaves.ranges()?;
        if ranges.iter().any(|range| range.end > self.file_size) {
            return Err(invalid_block_meta("leaf range exceeds the file size"));
        }

        if !leaves
            .typed_stats
            .windows(2)
            .all(|pair| pair[0].leaf < pair[1].leaf)
        {
            return Err(invalid_block_meta("typed stats are not sorted and unique"));
        }
        if !leaves
            .json_null_only
            .windows(2)
            .all(|pair| pair[0] < pair[1])
        {
            return Err(invalid_block_meta(
                "JSON null leaves are not sorted and unique",
            ));
        }
        // Each typed leaf belongs to exactly one node. Match each proof once
        // rather than searching the entire layout for every statistics entry.
        let expected = leaves.typed_stats.len() + leaves.json_null_only.len();
        if expected != 0 {
            let mut matched = 0;
            for node in &layout.nodes {
                let Some(leaf) = node.typed_value_leaf else {
                    continue;
                };
                let has_nulls = if let Some(stats) = leaves.typed_stats(leaf) {
                    stats.residual_json_nulls
                } else if leaves.json_null_only.binary_search(&leaf).is_ok() {
                    true
                } else {
                    continue;
                };
                if (leaves.non_null_counts[node.value_leaf as usize] > 0) != has_nulls {
                    return Err(invalid_block_meta(
                        "typed stats disagree with their residual values",
                    ));
                }
                matched += 1;
            }
            if matched != expected {
                return Err(invalid_block_meta("unknown or duplicate typed leaf"));
            }
        }
        if !self
            .authoritative_sources
            .iter()
            .all(|id| layout.source(*id).is_some())
        {
            return Err(invalid_block_meta(
                "authoritative source is not in the layout",
            ));
        }
        if let Some(residual_keys) = &self.residual_key_hashes {
            residual_keys.validate(layout)?;
        }
        if let Some(lens) = &self.list_max_lens {
            if !lens.windows(2).all(|pair| pair[0].0 < pair[1].0) {
                return Err(invalid_block_meta("list lengths are not sorted and unique"));
            }
            if !lens.iter().all(|(node, _)| {
                layout.node(*node).map(|n| &n.shape) == Some(&VirtualNodeShapeV2::List)
            }) {
                return Err(invalid_block_meta(
                    "list length of a node that is not a list",
                ));
            }
        }
        Ok(ranges)
    }

    /// Whether `index` is outside every array shredded at list `node` in the
    /// block, so that no element of the node can answer it. A negative index
    /// counts from the end. Values kept whole in a `value` leaf are not
    /// covered: the caller still decides whether to read those.
    pub fn list_index_out_of_bounds(&self, node: u32, index: i32) -> bool {
        let Some(lens) = &self.list_max_lens else {
            return false;
        };
        let Ok(position) = lens.binary_search_by_key(&node, |(node, _)| *node) else {
            return false;
        };
        let max_len = lens[position].1;
        if index < 0 {
            index.unsigned_abs() > max_len
        } else {
            index as u32 >= max_len
        }
    }
}

/// Builds the layout table of a segment that is written, from the layouts
/// that the sidecars of its blocks were written with. Equal layouts share an
/// entry, so the blocks of one refresh share one layout.
#[derive(Debug, Default)]
pub struct VirtualSegmentLayoutsBuilderV2 {
    layouts: Vec<VirtualLayoutV2>,
}

impl VirtualSegmentLayoutsBuilderV2 {
    /// Points the sidecar of `block` at its layout in this table. `layout` is
    /// the layout the sidecar was written with. The sidecar is dropped from
    /// the block if its layout is unknown, if the table is full, or if the
    /// sidecar does not match its layout, so that every sidecar of a segment
    /// resolves in its table.
    pub fn remap_block(&mut self, block: &mut Arc<BlockMeta>, layout: Option<&VirtualLayoutV2>) {
        let Some(meta) = block.virtual_block_meta_v2.as_ref() else {
            return;
        };
        let current = meta.layout_index;
        let index = layout
            .filter(|layout| meta.validate_layout(layout, block.row_count).is_ok())
            .and_then(|layout| self.add(layout));
        match index {
            Some(index) if index == current => {}
            Some(index) => {
                if let Some(meta) = Arc::make_mut(block).virtual_block_meta_v2.as_mut() {
                    meta.layout_index = index;
                }
            }
            None => Arc::make_mut(block).virtual_block_meta_v2 = None,
        }
    }

    fn add(&mut self, layout: &VirtualLayoutV2) -> Option<u16> {
        if let Some(index) = self.layouts.iter().position(|existing| {
            existing.schema_fingerprint == layout.schema_fingerprint && existing == layout
        }) {
            return u16::try_from(index).ok();
        }
        if self.layouts.len() >= VIRTUAL_LAYOUTS_V2_MAX_PER_SEGMENT {
            return None;
        }
        let index = u16::try_from(self.layouts.len()).ok()?;
        self.layouts.push(layout.clone());
        Some(index)
    }

    /// `None` if no block has a sidecar.
    pub fn build(self) -> Option<VirtualSegmentLayoutsV2> {
        (!self.layouts.is_empty()).then(|| VirtualSegmentLayoutsV2 {
            format_version: VIRTUAL_LAYOUT_V2_FORMAT_VERSION,
            residual_encoding: VIRTUAL_RESIDUAL_ENCODING_JSONB,
            layouts: self.layouts,
        })
    }
}

impl VirtualLeafMetasV2 {
    pub fn len(&self) -> usize {
        self.lens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lens.is_empty()
    }

    /// Byte ranges of all leaves in the sidecar, indexed by leaf ordinal.
    pub fn ranges(&self) -> Result<Vec<Range<u64>>> {
        let overflow = || invalid_block_meta("leaf range overflows");
        match &self.offsets {
            Some(offsets) => offsets
                .iter()
                .zip(&self.lens)
                .map(|(offset, len)| Ok(*offset..offset.checked_add(*len).ok_or_else(overflow)?))
                .collect(),
            None => {
                let mut start = self.first_offset;
                self.lens
                    .iter()
                    .map(|len| {
                        let end = start.checked_add(*len).ok_or_else(overflow)?;
                        let range = start..end;
                        start = end;
                        Ok(range)
                    })
                    .collect()
            }
        }
    }

    pub fn residual_is_json_null(&self, typed_leaf: u32) -> bool {
        self.json_null_only.binary_search(&typed_leaf).is_ok()
            || self
                .typed_stats(typed_leaf)
                .is_some_and(|s| s.residual_json_nulls)
    }

    pub fn typed_stats(&self, leaf: u32) -> Option<&VirtualTypedLeafStatsV2> {
        self.typed_stats
            .binary_search_by_key(&leaf, |stats| stats.leaf)
            .ok()
            .map(|index| &self.typed_stats[index])
    }
}

fn invalid_layout(message: impl AsRef<str>) -> ErrorCode {
    ErrorCode::StorageOther(format!(
        "Invalid virtual column layout: {}",
        message.as_ref()
    ))
}

fn invalid_block_meta(message: impl AsRef<str>) -> ErrorCode {
    ErrorCode::StorageOther(format!("Invalid virtual block meta: {}", message.as_ref()))
}
