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

use ahash::AHashMap;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualLayoutNode;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualPathStep;
use databend_storages_common_table_meta::meta::VirtualSourceLayout;
use databend_storages_common_table_meta::meta::VirtualTypedKind;

use super::statistics::ROOT;
use super::statistics::SourceStats;
use super::statistics::StatsNode;

/// The shape a planned path is shredded as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SelectedShape {
    Object,
    List,
    Scalar(VirtualTypedKind),
}

/// Builds the layout of the shredded nodes of each source.
///
/// Sources are in the order of their column ids and nodes in preorder, the
/// fields of an object in the byte order of their names. Leaf ordinals follow
/// the depth-first order of the Parquet schema of the sidecar: for each node
/// its `value` leaf, its `typed_value` leaf if it is a scalar, and the leaves
/// of its children.
pub(super) fn build_layout(
    mut sources: Vec<(&SourceStats, &AHashMap<u32, SelectedShape>)>,
) -> VirtualLayout {
    sources.sort_by_key(|(stats, _)| stats.source_column_id);
    let mut builder = LayoutBuilder::default();
    let mut layout_sources = Vec::with_capacity(sources.len());
    for (stats, shapes) in sources {
        let root_node = builder.add_node(stats, shapes, ROOT, None, VirtualPathStep::Root);
        layout_sources.push(VirtualSourceLayout {
            source_column_id: stats.source_column_id,
            root_node,
        });
    }
    let mut layout = VirtualLayout {
        schema_fingerprint: [0; 16],
        leaf_count: builder.leaf_count,
        names: builder.names,
        sources: layout_sources,
        nodes: builder.nodes,
    };
    layout.schema_fingerprint = layout.fingerprint();
    layout
}

#[derive(Default)]
struct LayoutBuilder {
    leaf_count: u32,
    names: Vec<String>,
    name_ids: AHashMap<String, u32>,
    nodes: Vec<VirtualLayoutNode>,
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
        step: VirtualPathStep,
    ) -> u32 {
        let selected = &shapes[&node];
        let id = self.nodes.len() as u32;
        let value_leaf = self.next_leaf();
        let (shape, typed_value_leaf) = match selected {
            SelectedShape::Object => (VirtualNodeShape::Object, None),
            SelectedShape::List => (VirtualNodeShape::List, None),
            SelectedShape::Scalar(kind) => (
                VirtualNodeShape::Scalar(kind.clone()),
                Some(self.next_leaf()),
            ),
        };
        self.nodes.push(VirtualLayoutNode {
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
                fields.sort_unstable_by(|(left, _), (right, _)| {
                    left.as_bytes().cmp(right.as_bytes())
                });
                for (name, child) in fields {
                    let name = self.name_id(name);
                    self.add_node(
                        stats,
                        shapes,
                        *child,
                        Some(id),
                        VirtualPathStep::Field(name),
                    );
                }
            }
            SelectedShape::List => {
                if let Some(element) = node_stats.element
                    && shapes.contains_key(&element)
                {
                    self.add_node(
                        stats,
                        shapes,
                        element,
                        Some(id),
                        VirtualPathStep::ListElement,
                    );
                }
            }
            SelectedShape::Scalar(_) => (),
        }
        id
    }
}
