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

//! Plans the leaves of a shredded Parquet Variant sidecar that a query reads.
//!
//! A query path is followed through the layout as far as it goes: object
//! fields by name, array indexes into the list element. Every node on the way
//! has its `value` leaf read, since a value that does not match the shape of
//! a node is stored whole in it. The node the path ends at has its whole
//! subtree read when the path ends there, so that its value can be rebuilt;
//! otherwise the rest of the path is looked up in its `value`. A shredded
//! sidecar is lossless, so every path of a shredded source is answered by it.

use std::collections::BTreeMap;
use std::collections::HashSet;

use databend_common_catalog::plan::VirtualColumnField;
use databend_common_expression::ColumnId;
use databend_storages_common_pruner::VirtualBlockMetaIndex;
use databend_storages_common_pruner::VirtualBlockReadPlanV2;
use databend_storages_common_pruner::VirtualReadNodeV2;
use databend_storages_common_pruner::VirtualReadStepV2;
use databend_storages_common_table_meta::meta::BlockMeta;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualPathStepV2;
use databend_storages_common_table_meta::meta::VirtualSegmentLayoutsV2;
use jsonb::keypath::OwnedKeyPath;
use log::warn;

/// The read plan of the shredded sidecar of `block_meta`, or `None` if the
/// block has none, if its sidecar does not match the layouts of its segment,
/// or if no requested path has a shredded source.
pub(super) fn plan_virtual_block_v2<'a>(
    fields: impl IntoIterator<Item = &'a VirtualColumnField>,
    is_fallback_source: impl Fn(ColumnId) -> bool,
    ignorable_source_column_ids: &HashSet<ColumnId>,
    block_meta: &BlockMeta,
    layouts: &VirtualSegmentLayoutsV2,
) -> Option<VirtualBlockMetaIndex> {
    let meta = block_meta.virtual_block_meta_v2.as_ref()?;
    let layout = layouts.layout(meta.layout_index)?;
    if let Err(err) = meta.validate(layouts, block_meta.row_count) {
        warn!(
            "Ignore the shredded virtual column sidecar {} of block {}: {}",
            meta.location.0, block_meta.location.0, err
        );
        return None;
    }
    let ranges = meta.leaves.ranges().ok()?;
    let children = node_children(layout);

    let mut read_value = vec![false; layout.nodes.len()];
    let mut read_subtree = vec![false; layout.nodes.len()];
    let mut answered = BTreeMap::new();
    let mut fallback_source_column_ids = HashSet::new();
    for field in fields {
        let source_column_id = field.source_column_id;
        let source = (!is_fallback_source(source_column_id))
            .then(|| layout.source(source_column_id))
            .flatten();
        let Some(source) = source else {
            fallback_source_column_ids.insert(source_column_id);
            continue;
        };
        let mut node = source.root_node;
        read_value[node as usize] = true;
        let mut rest = field.key_paths.paths.as_slice();
        while let Some((step, tail)) = rest.split_first() {
            let Some(child) = child_at(layout, &children, node, step) else {
                break;
            };
            node = child;
            read_value[node as usize] = true;
            rest = tail;
        }
        if rest.is_empty() {
            read_subtree[node as usize] = true;
        }
        answered.insert(field.query_column_id, source.root_node);
    }
    if answered.is_empty() {
        return None;
    }

    // A node is read if a path leads through it or it is in a subtree that is
    // read whole. Parents precede children, so the ancestors of a read node
    // are read, and nodes keep the order of the layout.
    let mut plan_index = vec![None; layout.nodes.len()];
    let mut nodes = Vec::new();
    let mut leaves = Vec::new();
    // Temporary VC_DIAG: map the projected ranges back to physical Parquet leaves.
    let mut leaf_details = Vec::new();
    let mut value_bytes = 0;
    let mut typed_value_bytes = 0;
    for (id, node) in layout.nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            read_subtree[id] |= read_subtree[parent as usize];
        }
        if !read_subtree[id] && !read_value[id] {
            continue;
        }
        let parent = match node.parent {
            Some(parent) => Some(plan_index[parent as usize]?),
            None => None,
        };
        let step = match &node.step {
            VirtualPathStepV2::Root => {
                let source = layout
                    .sources
                    .iter()
                    .find(|source| source.root_node == id as u32)?;
                VirtualReadStepV2::Source(source.source_column_id)
            }
            VirtualPathStepV2::Field(name) => {
                VirtualReadStepV2::Field(layout.names.get(*name as usize)?.clone())
            }
            VirtualPathStepV2::ListElement => VirtualReadStepV2::ListElement,
        };
        let read_typed = read_subtree[id] && matches!(node.shape, VirtualNodeShapeV2::Scalar(_));
        leaves.push(ranges.get(node.value_leaf as usize)?.clone());
        if read_typed {
            leaves.push(ranges.get(node.typed_value_leaf? as usize)?.clone());
        }
        for (kind, leaf) in [
            ("value", Some(node.value_leaf)),
            ("typed_value", node.typed_value_leaf.filter(|_| read_typed)),
        ] {
            let Some(leaf) = leaf else { continue };
            let ordinal = leaf as usize;
            let range = &ranges[ordinal];
            let bytes = range.end - range.start;
            let num_values = meta.leaves.num_values[ordinal];
            let non_null = num_values - meta.leaves.null_counts[ordinal];
            leaf_details.push((nodes.len(), parent, kind, leaf, range.start, bytes, num_values, non_null));
            if kind == "value" {
                value_bytes += bytes;
            } else {
                typed_value_bytes += bytes;
            }
        }
        plan_index[id] = Some(nodes.len() as u32);
        nodes.push(VirtualReadNodeV2 {
            parent,
            step,
            shape: node.shape.clone(),
            read_typed,
        });
    }
    let fields = answered
        .into_iter()
        .map(|(query_column_id, root)| Some((query_column_id, plan_index[root as usize]?)))
        .collect::<Option<BTreeMap<_, _>>>()?;
    let node_steps = nodes
        .iter()
        .map(|node| (&node.step, &node.shape))
        .collect::<Vec<_>>();
    println!(
        "[VC_DIAG] v2_plan block={} sidecar={} compression={:?} value_bytes={value_bytes} typed_value_bytes={typed_value_bytes} nodes(step,shape)={node_steps:?} leaves(node,parent,kind,ordinal,offset,bytes,num_values,non_null)={leaf_details:?}",
        block_meta.location.0,
        meta.location.0,
        meta.compression,
    );

    Some(VirtualBlockMetaIndex {
        ignored_source_column_ids: ignorable_source_column_ids
            .difference(&fallback_source_column_ids)
            .copied()
            .collect(),
        v2: Some(Box::new(VirtualBlockReadPlanV2 {
            location: meta.location.0.clone(),
            compression: meta.compression,
            nodes,
            leaves,
            fields,
        })),
        ..Default::default()
    })
}

fn node_children(layout: &VirtualLayoutV2) -> Vec<Vec<u32>> {
    let mut children = vec![Vec::new(); layout.nodes.len()];
    for (id, node) in layout.nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            children[parent as usize].push(id as u32);
        }
    }
    children
}

/// The child of `node` that `step` leads to: the field of an object by name,
/// or the element of a list for any index.
fn child_at(
    layout: &VirtualLayoutV2,
    children: &[Vec<u32>],
    node: u32,
    step: &OwnedKeyPath,
) -> Option<u32> {
    let children = &children[node as usize];
    match (&layout.nodes[node as usize].shape, step) {
        (VirtualNodeShapeV2::Object, OwnedKeyPath::Name(key)) => children.iter().copied().find(|child| {
            layout.field_name(&layout.nodes[*child as usize].step) == Some(key.as_str())
        }),
        (VirtualNodeShapeV2::List, OwnedKeyPath::Index(_)) => children.first().copied(),
        _ => None,
    }
}
