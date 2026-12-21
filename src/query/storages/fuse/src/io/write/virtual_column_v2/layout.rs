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

use std::hash::Hasher;

use ahash::AHashMap;
use databend_storages_common_table_meta::meta::VIRTUAL_LAYOUT_V2_FORMAT_VERSION;
use databend_storages_common_table_meta::meta::VirtualLayoutNodeV2;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualPathStepV2;
use databend_storages_common_table_meta::meta::VirtualSourceLayoutV2;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2;
use siphasher::sip128::Hasher128;
use siphasher::sip128::SipHasher24;

use super::statistics::ROOT;
use super::statistics::SourceStats;
use super::statistics::StatsNode;

/// The shape a planned path is shredded as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SelectedShape {
    Object,
    List,
    Scalar(VirtualTypedKindV2),
}

/// Builds the layout of the shredded nodes of each source.
///
/// Sources are in the order of their column ids and nodes in preorder, the
/// fields of an object in the byte order of their names. Leaf ordinals follow
/// the depth-first order of the Parquet schema of the sidecar: the `metadata`
/// leaf of a source, then for each node its `value` leaf, its `typed_value`
/// leaf if it is a scalar, and the leaves of its children.
pub(super) fn build_layout(
    mut sources: Vec<(&SourceStats, &AHashMap<u32, SelectedShape>)>,
) -> VirtualLayoutV2 {
    sources.sort_by_key(|(stats, _)| stats.source_column_id);
    let mut builder = LayoutBuilder::default();
    let mut layout_sources = Vec::with_capacity(sources.len());
    for (stats, shapes) in sources {
        let metadata_leaf = builder.next_leaf();
        let root_node = builder.add_node(stats, shapes, ROOT, None, VirtualPathStepV2::Root);
        layout_sources.push(VirtualSourceLayoutV2 {
            source_column_id: stats.source_column_id,
            root_node,
            metadata_leaf,
        });
    }
    let mut layout = VirtualLayoutV2 {
        schema_fingerprint: [0; 16],
        leaf_count: builder.leaf_count,
        names: builder.names,
        sources: layout_sources,
        nodes: builder.nodes,
    };
    layout.schema_fingerprint = layout_fingerprint(&layout);
    layout
}

#[derive(Default)]
struct LayoutBuilder {
    leaf_count: u32,
    names: Vec<String>,
    name_ids: AHashMap<String, u32>,
    nodes: Vec<VirtualLayoutNodeV2>,
}

impl LayoutBuilder {
    fn next_leaf(&mut self) -> u32 {
        let leaf = self.leaf_count;
        self.leaf_count += 1;
        leaf
    }

    fn name_id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.name_ids.get(name) {
            return *id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.to_string());
        self.name_ids.insert(name.to_string(), id);
        id
    }

    fn add_node(
        &mut self,
        stats: &SourceStats,
        shapes: &AHashMap<u32, SelectedShape>,
        node: u32,
        parent: Option<u32>,
        step: VirtualPathStepV2,
    ) -> u32 {
        let selected = &shapes[&node];
        let id = self.nodes.len() as u32;
        let value_leaf = self.next_leaf();
        let (shape, typed_value_leaf) = match selected {
            SelectedShape::Object => (VirtualNodeShapeV2::Object, None),
            SelectedShape::List => (VirtualNodeShapeV2::List, None),
            SelectedShape::Scalar(kind) => {
                (VirtualNodeShapeV2::Scalar(kind.clone()), Some(self.next_leaf()))
            }
        };
        self.nodes.push(VirtualLayoutNodeV2 {
            parent,
            step,
            shape,
            value_leaf,
            typed_value_leaf,
        });

        let node_stats: &StatsNode = &stats.nodes[node as usize];
        match selected {
            SelectedShape::Object => {
                let mut fields = node_stats
                    .fields
                    .iter()
                    .filter(|(_, child)| shapes.contains_key(child))
                    .collect::<Vec<_>>();
                fields.sort_unstable_by(|(left, _), (right, _)| left.as_bytes().cmp(right.as_bytes()));
                for (name, child) in fields {
                    let name = self.name_id(name);
                    self.add_node(stats, shapes, *child, Some(id), VirtualPathStepV2::Field(name));
                }
            }
            SelectedShape::List => {
                if let Some(element) = node_stats.element
                    && shapes.contains_key(&element)
                {
                    self.add_node(stats, shapes, element, Some(id), VirtualPathStepV2::ListElement);
                }
            }
            SelectedShape::Scalar(_) => (),
        }
        id
    }
}

/// SipHash-2-4 of a canonical encoding of everything in `layout` but the
/// fingerprint itself. Equal layouts have equal fingerprints, so the
/// fingerprint can tell whether blocks share a layout and key caches of the
/// sidecar schema, which is derived from the layout alone.
// TODO(virtual-column-v2): make `layout_fingerprint` visible to the sidecar
// writer and reader of steps 2 and 4.
pub(super) fn layout_fingerprint(layout: &VirtualLayoutV2) -> [u8; 16] {
    let mut hasher = Encoder(SipHasher24::new());
    hasher.u32(VIRTUAL_LAYOUT_V2_FORMAT_VERSION as u32);
    hasher.u32(layout.leaf_count);
    hasher.u32(layout.names.len() as u32);
    for name in &layout.names {
        hasher.u32(name.len() as u32);
        hasher.0.write(name.as_bytes());
    }
    hasher.u32(layout.sources.len() as u32);
    for source in &layout.sources {
        hasher.u32(source.source_column_id);
        hasher.u32(source.root_node);
        hasher.u32(source.metadata_leaf);
    }
    hasher.u32(layout.nodes.len() as u32);
    for node in &layout.nodes {
        hasher.option(node.parent);
        match node.step {
            VirtualPathStepV2::Root => hasher.u8(0),
            VirtualPathStepV2::Field(name) => {
                hasher.u8(1);
                hasher.u32(name);
            }
            VirtualPathStepV2::ListElement => hasher.u8(2),
        }
        match &node.shape {
            VirtualNodeShapeV2::Object => hasher.u8(0),
            VirtualNodeShapeV2::List => hasher.u8(1),
            VirtualNodeShapeV2::Scalar(kind) => {
                hasher.u8(2);
                hasher.kind(kind);
            }
        }
        hasher.u32(node.value_leaf);
        hasher.option(node.typed_value_leaf);
    }
    hasher.0.finish128().as_bytes()
}

/// Writes integers in little endian, so that the hash does not depend on
/// the platform.
struct Encoder(SipHasher24);

impl Encoder {
    fn u8(&mut self, value: u8) {
        self.0.write(&[value]);
    }

    fn u32(&mut self, value: u32) {
        self.0.write(&value.to_le_bytes());
    }

    fn option(&mut self, value: Option<u32>) {
        match value {
            Some(value) => {
                self.u8(1);
                self.u32(value);
            }
            None => self.u8(0),
        }
    }

    fn kind(&mut self, kind: &VirtualTypedKindV2) {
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
        self.u8(tag);
        self.u32(param);
    }
}
