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

/// First input of [`VirtualLayout::fingerprint`]. Must not change.
const LAYOUT_FINGERPRINT_VERSION: u32 = 1;

/// Distinct layouts a segment that is written may hold. Each one is stored in
/// the segment summary and projected by every query that reads the segment.
/// A sidecar whose layout does not fit is dropped from its block, which then
/// reads its source columns. Readers accept segments with more layouts.
pub const VIRTUAL_LAYOUTS_MAX_PER_SEGMENT: usize = 64;

/// Segment-local table of shredded Variant layouts.
///
/// Usually holds one layout. Compaction may keep blocks written with different
/// layouts in one segment; each block selects its layout by index.
///
/// Residual `value` leaves hold Jsonb bytes as Databend stores them: the
/// value that does not match its node, or an object of the fields that are
/// not shredded. Rows a shredder cannot walk are kept verbatim at the root.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualSegmentLayouts {
    pub layouts: Vec<VirtualLayout>,
}

/// Shredded shape of all source Variant columns in one sidecar.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualLayout {
    /// [`Self::fingerprint`] of the other fields of the layout. It tells
    /// whether blocks share a layout, and binds a block to the layout its
    /// sidecar was written with. The Parquet schema of a sidecar is the one
    /// of its layout without [`VirtualLeafMetas::omitted_leaves`].
    pub schema_fingerprint: [u8; 16],
    /// Number of leaf ordinals, which follow the depth-first order of the
    /// Parquet schema. A sidecar may omit some of the leaves.
    pub leaf_count: u32,
    /// Object field names, referenced by `VirtualPathStep::Field`.
    pub names: Vec<String>,
    /// Sorted by `source_column_id`, in the order of the sidecar root fields.
    pub sources: Vec<VirtualSourceLayout>,
    /// Nodes of all sources in preorder. A node id is its index here, so a
    /// parent always precedes its children.
    pub nodes: Vec<VirtualLayoutNode>,
}

/// Root of one source Variant column in a layout.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualSourceLayout {
    pub source_column_id: ColumnId,
    pub root_node: u32,
}

/// One node of a shredded Variant schema.
///
/// Every node has a `value` leaf holding, as Jsonb, values that do not match
/// its shape and object fields that are not shredded. Only scalar nodes have
/// a `typed_value` leaf; the `typed_value` of objects and lists is a group.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualLayoutNode {
    pub parent: Option<u32>,
    pub step: VirtualPathStep,
    pub shape: VirtualNodeShape,
    pub value_leaf: u32,
    pub typed_value_leaf: Option<u32>,
}

/// How a node is reached from its parent. Array indexes of all rows are
/// normalized to `ListElement`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub enum VirtualPathStep {
    Root,
    /// Index into `VirtualLayout::names`.
    Field(u32),
    ListElement,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub enum VirtualNodeShape {
    Object,
    List,
    Scalar(VirtualTypedKind),
}

/// Jsonb values stored in the `typed_value` leaf of a scalar node.
///
/// Only values of exactly this kind, including its parameters, are shredded,
/// and only if decoding the typed value encodes the same Jsonb bytes again.
/// Every other value, including Jsonb null, Decimal256, Interval and other
/// timezone offsets, is kept as Jsonb in the `value` leaf, so a layout never
/// changes a stored value.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub enum VirtualTypedKind {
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
pub struct VirtualBlockMeta {
    /// Index into `VirtualSegmentLayouts::layouts` of the owning segment.
    pub layout_index: u16,
    /// `VirtualLayout::schema_fingerprint` of the layout the sidecar was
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
    pub leaves: VirtualLeafMetas,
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
    pub residual_key_hashes: Option<VirtualResidualKeys>,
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
pub struct VirtualResidualKeys {
    /// [`Self::key_hash`] of every residual key of every object node, as
    /// sorted, distinct little-endian `u32`s. One allocation, whatever the
    /// number of keys.
    #[serde(with = "serde_bytes")]
    pub key_hashes: Vec<u8>,
    /// Object nodes, sorted, whose residual objects may hold any key: they
    /// had too many keys to record.
    pub any_key_nodes: Vec<u32>,
}

impl VirtualResidualKeys {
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

    fn validate(&self, layout: &VirtualLayout) -> Result<()> {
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
            .all(|node| layout.node(*node).map(|n| &n.shape) == Some(&VirtualNodeShape::Object))
        {
            return Err(invalid_block_meta(
                "residual keys of a node that is not an object",
            ));
        }
        Ok(())
    }
}

/// Column chunk metadata of the leaves written to a sidecar, in the order of
/// their ordinals. [`Self::written_index`] maps an ordinal to its entry.
///
/// Stored column-wise to avoid repeating field names per leaf.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualLeafMetas {
    /// The leaf ordinals that are not in the sidecar, as a bitmap with the
    /// lowest bit first and without trailing zero bytes. Only `value` leaves
    /// without a value in the block are omitted, so a block whose values all
    /// match their typed kind has one leaf per scalar node. Empty if every
    /// leaf is written.
    #[serde(default, with = "serde_bytes")]
    pub omitted_leaves: Vec<u8>,
    /// Start of the first written leaf. When `offsets` is `None`, the column
    /// chunks are contiguous and each leaf starts where the previous one ends.
    pub first_offset: u64,
    /// Explicit start of every written leaf, for sidecars whose chunks are
    /// not contiguous.
    pub offsets: Option<Vec<u64>>,
    pub lens: Vec<u64>,
    /// Values that are not null in each written leaf. A leaf below a list counts
    /// list elements. Empty in metadata written before it was recorded, which
    /// then fails validation, so that the sidecar is not used.
    #[serde(default)]
    pub non_null_counts: Vec<u64>,
    /// Sorted by `leaf`. Only for `typed_value` leaves whose paired `value`
    /// leaf holds nothing but JSON nulls, if anything: other residual values
    /// could match any predicate. Empty if this version cannot decode them,
    /// which only prunes less.
    #[serde(
        default,
        rename = "encoded_typed_stats",
        with = "crate::meta::v2::opaque_bytes"
    )]
    pub typed_stats: Vec<VirtualTypedLeafStats>,
    /// Sorted typed leaf ordinals without min/max whose nonempty residual
    /// contains only JSON null. Older blocks without proof must read `value`.
    #[serde(default)]
    pub json_null_only: Vec<u32>,
}

/// Min and max of a `typed_value` leaf. Below a list they are element-level.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, FrozenAPI)]
pub struct VirtualTypedLeafStats {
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

impl VirtualSegmentLayouts {
    pub fn layout(&self, index: u16) -> Option<&VirtualLayout> {
        self.layouts.get(index as usize)
    }

    /// The layout that the sidecar of `meta` was written with, or `None` if
    /// the table does not hold it, in which case the sidecar cannot be read.
    pub fn layout_of(&self, meta: &VirtualBlockMeta) -> Option<&VirtualLayout> {
        self.layout(meta.layout_index)
            .filter(|layout| layout.schema_fingerprint == meta.layout_fingerprint)
    }

    pub fn validate(&self) -> Result<()> {
        if self.layouts.len() > u16::MAX as usize + 1 {
            return Err(invalid_layout("too many layouts in a segment"));
        }
        self.layouts.iter().try_for_each(VirtualLayout::validate)
    }
}

impl VirtualLayout {
    pub fn node(&self, id: u32) -> Option<&VirtualLayoutNode> {
        self.nodes.get(id as usize)
    }

    pub fn source(&self, source_column_id: ColumnId) -> Option<&VirtualSourceLayout> {
        self.sources
            .binary_search_by_key(&source_column_id, |source| source.source_column_id)
            .ok()
            .map(|index| &self.sources[index])
    }

    pub fn field_name(&self, step: &VirtualPathStep) -> Option<&str> {
        match step {
            VirtualPathStep::Field(name) => self.names.get(*name as usize).map(String::as_str),
            VirtualPathStep::Root | VirtualPathStep::ListElement => None,
        }
    }

    /// The children of each node, in the order of the layout.
    pub fn children(&self) -> Vec<Vec<u32>> {
        let mut children = vec![Vec::new(); self.nodes.len()];
        for (id, node) in self.nodes.iter().enumerate() {
            if let Some(parent) = node.parent {
                children[parent as usize].push(id as u32);
            }
        }
        children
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
        u32(hasher, LAYOUT_FINGERPRINT_VERSION);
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
                VirtualPathStep::Root => hasher.write(&[0]),
                VirtualPathStep::Field(name) => {
                    hasher.write(&[1]);
                    u32(hasher, name);
                }
                VirtualPathStep::ListElement => hasher.write(&[2]),
            }
            match &node.shape {
                VirtualNodeShape::Object => hasher.write(&[0]),
                VirtualNodeShape::List => hasher.write(&[1]),
                VirtualNodeShape::Scalar(kind) => {
                    let (tag, param) = match kind {
                        VirtualTypedKind::Boolean => (0, 0),
                        VirtualTypedKind::String => (1, 0),
                        VirtualTypedKind::Binary => (2, 0),
                        VirtualTypedKind::Integer => (3, 0),
                        VirtualTypedKind::Int64 => (4, 0),
                        VirtualTypedKind::UInt64 => (5, 0),
                        VirtualTypedKind::Float64 => (6, 0),
                        VirtualTypedKind::Decimal64 { scale } => (7, *scale as u32),
                        VirtualTypedKind::Decimal128 { scale } => (8, *scale as u32),
                        VirtualTypedKind::Date => (9, 0),
                        VirtualTypedKind::Timestamp => (10, 0),
                        VirtualTypedKind::TimestampNtz => (11, 0),
                        VirtualTypedKind::TimestampTz { offset } => (12, *offset as u32),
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
    /// used exactly once.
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

        let mut child_counts = vec![0usize; self.nodes.len()];
        for (id, node) in self.nodes.iter().enumerate() {
            let parent_shape = match node.parent {
                Some(parent) if (parent as usize) < id => {
                    child_counts[parent as usize] += 1;
                    Some(&self.nodes[parent as usize].shape)
                }
                Some(_) => return Err(invalid_layout("parent does not precede node")),
                None => None,
            };
            if roots[id] != node.parent.is_none() {
                return Err(invalid_layout(format!(
                    "node {id}: source roots must be exactly the nodes without a parent"
                )));
            }
            let step_matches_parent = match (&node.step, parent_shape) {
                (VirtualPathStep::Root, None) => true,
                (VirtualPathStep::Field(name), Some(VirtualNodeShape::Object)) => {
                    (*name as usize) < self.names.len()
                }
                (VirtualPathStep::ListElement, Some(VirtualNodeShape::List)) => true,
                _ => false,
            };
            if !step_matches_parent {
                return Err(invalid_layout(format!("invalid step of node {id}")));
            }
            use_leaf(node.value_leaf)?;
            match (&node.shape, node.typed_value_leaf) {
                (VirtualNodeShape::Scalar(kind), Some(leaf)) => {
                    match kind {
                        VirtualTypedKind::Decimal64 { scale } if *scale > 18 => {
                            return Err(invalid_layout(format!(
                                "node {id}: Decimal64 scale {scale} exceeds 18"
                            )));
                        }
                        VirtualTypedKind::Decimal128 { scale } if *scale > 38 => {
                            return Err(invalid_layout(format!(
                                "node {id}: Decimal128 scale {scale} exceeds 38"
                            )));
                        }
                        _ => {}
                    }
                    use_leaf(leaf)?;
                }
                (VirtualNodeShape::Object | VirtualNodeShape::List, None) => (),
                _ => return Err(invalid_layout(format!("invalid typed leaf of node {id}"))),
            }
        }

        for (id, node) in self.nodes.iter().enumerate() {
            match node.shape {
                VirtualNodeShape::Object if child_counts[id] == 0 => {
                    return Err(invalid_layout(format!("object node {id} has no fields")));
                }
                VirtualNodeShape::List if child_counts[id] != 1 => {
                    return Err(invalid_layout(format!(
                        "list node {id} must have one element node"
                    )));
                }
                _ => {}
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
                VirtualPathStep::Field(name) => Some((node.parent, &self.names[name as usize])),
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

impl VirtualBlockMeta {
    /// Checks this block against the layout table of its segment.
    pub fn validate(&self, layouts: &VirtualSegmentLayouts, block_row_count: u64) -> Result<()> {
        let layout = layouts
            .layout(self.layout_index)
            .ok_or_else(|| invalid_block_meta("unknown layout index"))?;
        self.validate_layout(layout, block_row_count)
    }

    /// Checks this block against the layout its sidecar was written with,
    /// whatever its index in a layout table.
    pub fn validate_layout(&self, layout: &VirtualLayout, block_row_count: u64) -> Result<()> {
        self.validated_ranges(layout, block_row_count).map(drop)
    }

    /// [`Self::validate_layout`], and the byte ranges of the written leaves.
    pub fn validated_ranges(
        &self,
        layout: &VirtualLayout,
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
        // Readers rely on the typed leaves being written.
        let omitted = layout
            .nodes
            .iter()
            .filter(|node| leaves.is_omitted(node.value_leaf))
            .count();
        if omitted != leaves.omitted_count() {
            return Err(invalid_block_meta(
                "an omitted leaf is not a value leaf of the layout",
            ));
        }
        let written = leaves.lens.len();
        if written + omitted != layout.leaf_count as usize
            || leaves.non_null_counts.len() != written
            || leaves
                .offsets
                .as_ref()
                .is_some_and(|offsets| offsets.len() != written)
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
                if (leaves.non_null_count(node.value_leaf) > 0) != has_nulls {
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
                layout.node(*node).map(|n| &n.shape) == Some(&VirtualNodeShape::List)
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
pub struct VirtualSegmentLayoutsBuilder {
    layouts: Vec<VirtualLayout>,
}

impl VirtualSegmentLayoutsBuilder {
    /// Points the sidecar of `block` at its layout in this table. `layout` is
    /// the layout the sidecar was written with. The sidecar is dropped from
    /// the block if its layout is unknown, if the table is full, or if the
    /// sidecar does not match its layout, so that every sidecar of a segment
    /// resolves in its table.
    pub fn remap_block(&mut self, block: &mut Arc<BlockMeta>, layout: Option<&VirtualLayout>) {
        let Some(meta) = block.virtual_block_meta.as_ref() else {
            return;
        };
        let current = meta.layout_index;
        let index = layout
            .filter(|layout| meta.validate_layout(layout, block.row_count).is_ok())
            .and_then(|layout| self.add(layout));
        match index {
            Some(index) if index == current => {}
            Some(index) => {
                if let Some(meta) = Arc::make_mut(block).virtual_block_meta.as_mut() {
                    meta.layout_index = index;
                }
            }
            None => Arc::make_mut(block).virtual_block_meta = None,
        }
    }

    fn add(&mut self, layout: &VirtualLayout) -> Option<u16> {
        if let Some(index) = self.layouts.iter().position(|existing| {
            existing.schema_fingerprint == layout.schema_fingerprint && existing == layout
        }) {
            return u16::try_from(index).ok();
        }
        if self.layouts.len() >= VIRTUAL_LAYOUTS_MAX_PER_SEGMENT {
            return None;
        }
        let index = u16::try_from(self.layouts.len()).ok()?;
        self.layouts.push(layout.clone());
        Some(index)
    }

    /// `None` if no block has a sidecar.
    pub fn build(self) -> Option<VirtualSegmentLayouts> {
        (!self.layouts.is_empty()).then(|| VirtualSegmentLayouts {
            layouts: self.layouts,
        })
    }
}

impl VirtualLeafMetas {
    /// Encodes leaf ordinals as [`Self::omitted_leaves`].
    pub fn encode_omitted_leaves(leaves: impl IntoIterator<Item = u32>) -> Vec<u8> {
        let mut bitmap = Vec::new();
        for leaf in leaves {
            let byte = leaf as usize / 8;
            if bitmap.len() <= byte {
                bitmap.resize(byte + 1, 0);
            }
            bitmap[byte] |= 1 << (leaf % 8);
        }
        bitmap
    }

    fn is_omitted(&self, leaf: u32) -> bool {
        self.omitted_leaves
            .get(leaf as usize / 8)
            .is_some_and(|byte| byte & (1 << (leaf % 8)) != 0)
    }

    fn omitted_count(&self) -> usize {
        count_ones(&self.omitted_leaves)
    }

    /// The index of `leaf` among the written leaves, or `None` if it is
    /// omitted.
    pub fn written_index(&self, leaf: u32) -> Option<usize> {
        if self.is_omitted(leaf) {
            return None;
        }
        let byte = leaf as usize / 8;
        let omitted_before = match self.omitted_leaves.get(byte) {
            Some(last) => {
                count_ones(&self.omitted_leaves[..byte])
                    + (last & ((1 << (leaf % 8)) - 1)).count_ones() as usize
            }
            None => self.omitted_count(),
        };
        Some(leaf as usize - omitted_before)
    }

    /// The values of `leaf` that are not null, 0 if it is omitted.
    pub fn non_null_count(&self, leaf: u32) -> u64 {
        self.written_index(leaf)
            .and_then(|index| self.non_null_counts.get(index))
            .copied()
            .unwrap_or(0)
    }

    /// Number of written leaves.
    pub fn len(&self) -> usize {
        self.lens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lens.is_empty()
    }

    /// Byte ranges of the written leaves in the sidecar, in their order.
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

    pub fn typed_stats(&self, leaf: u32) -> Option<&VirtualTypedLeafStats> {
        self.typed_stats
            .binary_search_by_key(&leaf, |stats| stats.leaf)
            .ok()
            .map(|index| &self.typed_stats[index])
    }
}

fn count_ones(bitmap: &[u8]) -> usize {
    bitmap.iter().map(|byte| byte.count_ones() as usize).sum()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_layout(
        leaf_count: u32,
        names: Vec<&str>,
        sources: Vec<VirtualSourceLayout>,
        nodes: Vec<VirtualLayoutNode>,
    ) -> VirtualLayout {
        let mut layout = VirtualLayout {
            schema_fingerprint: [0; 16],
            leaf_count,
            names: names.into_iter().map(String::from).collect(),
            sources,
            nodes,
        };
        layout.schema_fingerprint = layout.fingerprint();
        layout
    }

    #[test]
    fn test_validate_container_children_and_decimal_scale() {
        let root_src = || {
            vec![VirtualSourceLayout {
                source_column_id: 1,
                root_node: 0,
            }]
        };

        // Empty object node is rejected.
        let empty_object = make_layout(1, vec![], root_src(), vec![VirtualLayoutNode {
            parent: None,
            step: VirtualPathStep::Root,
            shape: VirtualNodeShape::Object,
            value_leaf: 0,
            typed_value_leaf: None,
        }]);
        assert!(empty_object.validate().is_err());

        // List with 0 element children is rejected.
        let empty_list = make_layout(1, vec![], root_src(), vec![VirtualLayoutNode {
            parent: None,
            step: VirtualPathStep::Root,
            shape: VirtualNodeShape::List,
            value_leaf: 0,
            typed_value_leaf: None,
        }]);
        assert!(empty_list.validate().is_err());

        // List with 2 element children is rejected.
        let dup_list = make_layout(5, vec![], root_src(), vec![
            VirtualLayoutNode {
                parent: None,
                step: VirtualPathStep::Root,
                shape: VirtualNodeShape::List,
                value_leaf: 0,
                typed_value_leaf: None,
            },
            VirtualLayoutNode {
                parent: Some(0),
                step: VirtualPathStep::ListElement,
                shape: VirtualNodeShape::Scalar(VirtualTypedKind::Int64),
                value_leaf: 1,
                typed_value_leaf: Some(2),
            },
            VirtualLayoutNode {
                parent: Some(0),
                step: VirtualPathStep::ListElement,
                shape: VirtualNodeShape::Scalar(VirtualTypedKind::String),
                value_leaf: 3,
                typed_value_leaf: Some(4),
            },
        ]);
        assert!(dup_list.validate().is_err());

        // Out-of-range Decimal scale is rejected.
        let bad_dec64 = make_layout(2, vec![], root_src(), vec![VirtualLayoutNode {
            parent: None,
            step: VirtualPathStep::Root,
            shape: VirtualNodeShape::Scalar(VirtualTypedKind::Decimal64 { scale: 19 }),
            value_leaf: 0,
            typed_value_leaf: Some(1),
        }]);
        assert!(bad_dec64.validate().is_err());

        let bad_dec128 = make_layout(2, vec![], root_src(), vec![VirtualLayoutNode {
            parent: None,
            step: VirtualPathStep::Root,
            shape: VirtualNodeShape::Scalar(VirtualTypedKind::Decimal128 { scale: 39 }),
            value_leaf: 0,
            typed_value_leaf: Some(1),
        }]);
        assert!(bad_dec128.validate().is_err());

        // Valid Object -> List -> Decimal64 passes.
        let valid = make_layout(4, vec!["arr"], root_src(), vec![
            VirtualLayoutNode {
                parent: None,
                step: VirtualPathStep::Root,
                shape: VirtualNodeShape::Object,
                value_leaf: 0,
                typed_value_leaf: None,
            },
            VirtualLayoutNode {
                parent: Some(0),
                step: VirtualPathStep::Field(0),
                shape: VirtualNodeShape::List,
                value_leaf: 1,
                typed_value_leaf: None,
            },
            VirtualLayoutNode {
                parent: Some(1),
                step: VirtualPathStep::ListElement,
                shape: VirtualNodeShape::Scalar(VirtualTypedKind::Decimal64 { scale: 2 }),
                value_leaf: 2,
                typed_value_leaf: Some(3),
            },
        ]);
        assert!(valid.validate().is_ok());
    }
}
