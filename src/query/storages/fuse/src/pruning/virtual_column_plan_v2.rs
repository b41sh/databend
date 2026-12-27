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
//! fields by name, array indexes into the list element. A value that does not
//! match the shape of a node is stored whole in its `value` leaf, and so are
//! the fields of an object outside the layout; a `value` leaf on the way is
//! read only if it may hold the rest of the path, see `value_may_hold`. The
//! node the path ends at has its whole subtree read when the path ends
//! there, so that its value can be rebuilt; otherwise the rest of the path is
//! looked up in its `value`. A shredded sidecar is lossless, so every path of
//! a shredded source is answered by it, and a path no leaf can hold is NULL.

use std::collections::BTreeMap;
use std::collections::HashSet;

use databend_common_catalog::plan::VirtualColumnField;
use databend_common_expression::ColumnId;
use databend_storages_common_pruner::VirtualBlockMetaIndex;
use databend_storages_common_pruner::VirtualBlockReadPlanV2;
use databend_storages_common_pruner::VirtualReadNodeV2;
use databend_storages_common_pruner::VirtualReadStepV2;
use databend_storages_common_table_meta::meta::BlockMeta;
use databend_storages_common_table_meta::meta::MetaEncoding;
use databend_storages_common_table_meta::meta::Statistics;
use databend_storages_common_table_meta::meta::VirtualBlockMetaV2;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualPathStepV2;
use databend_storages_common_table_meta::meta::VirtualSegmentLayoutsV2;
use databend_storages_common_table_meta::meta::format::encode;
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
    //print_block_meta_v2(block_meta, meta);
    let children = node_children(layout);
    // Values of a source that could not be shredded are stored whole at its root.
    let unshredded = meta.unshredded_rows.is_none_or(|rows| rows > 0);

    let mut read_value = vec![false; layout.nodes.len()];
    let mut read_subtree = vec![false; layout.nodes.len()];
    // The root node of the source of each field, or `None` if no leaf can
    // hold its path, which is then NULL in every row.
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
        let mut reads = false;
        let mut node = source.root_node;
        let mut rest = field.key_paths.paths.as_slice();
        while let Some((step, tail)) = rest.split_first() {
            let Some(child) = child_at(layout, &children, node, step) else {
                break;
            };
            if value_may_hold(layout, meta, unshredded, node, step, true) {
                read_value[node as usize] = true;
                reads = true;
            }
            node = child;
            rest = tail;
        }
        match rest.first() {
            None => {
                read_subtree[node as usize] = true;
                reads = true;
            }
            Some(step) if value_may_hold(layout, meta, unshredded, node, step, false) => {
                read_value[node as usize] = true;
                reads = true;
            }
            Some(_) => {}
        }
        answered.insert(field.query_column_id, reads.then_some(source.root_node));
    }
    if answered.is_empty() {
        return None;
    }

    // A node is read if its `value` leaf is, if it is in a subtree that is
    // read whole, or if a node below it is read. Parents precede children,
    // and nodes keep the order of the layout.
    for (id, node) in layout.nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            read_subtree[id] |= read_subtree[parent as usize];
        }
    }
    let mut included: Vec<bool> = (0..layout.nodes.len())
        .map(|id| read_value[id] || read_subtree[id])
        .collect();
    for id in (0..layout.nodes.len()).rev() {
        if included[id]
            && let Some(parent) = layout.nodes[id].parent
        {
            included[parent as usize] = true;
        }
    }
    let mut plan_index = vec![None; layout.nodes.len()];
    let mut nodes = Vec::new();
    let mut leaves = Vec::new();
    // Temporary VC_DIAG: map the projected ranges back to physical Parquet leaves.
    let mut leaf_details = Vec::new();
    let mut value_bytes = 0;
    let mut typed_value_bytes = 0;
    for (id, node) in layout.nodes.iter().enumerate() {
        if !included[id] {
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
        // A `value` leaf without a value in the block is not read, unless the
        // node would then read no leaf.
        let reads_below = read_typed
            || children[id]
                .iter()
                .any(|child| included[*child as usize]);
        let node_read_value = (read_value[id] || read_subtree[id])
            && (meta.leaves.non_null_counts[node.value_leaf as usize] > 0 || !reads_below);
        if node_read_value {
            leaves.push(ranges.get(node.value_leaf as usize)?.clone());
        }
        if read_typed {
            leaves.push(ranges.get(node.typed_value_leaf? as usize)?.clone());
        }
        for (kind, leaf) in [
            ("value", Some(node.value_leaf).filter(|_| node_read_value)),
            ("typed_value", node.typed_value_leaf.filter(|_| read_typed)),
        ] {
            let Some(leaf) = leaf else { continue };
            let ordinal = leaf as usize;
            let range = &ranges[ordinal];
            let bytes = range.end - range.start;
            let non_null = meta.leaves.non_null_counts[ordinal];
            leaf_details.push((nodes.len(), parent, kind, leaf, range.start, bytes, non_null));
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
            read_value: node_read_value,
            read_typed,
        });
    }
    let fields = answered
        .into_iter()
        .map(|(query_column_id, root)| match root {
            Some(root) => Some((query_column_id, Some(plan_index[root as usize]?))),
            None => Some((query_column_id, None)),
        })
        .collect::<Option<BTreeMap<_, _>>>()?;
    let node_steps = nodes
        .iter()
        .map(|node| (&node.step, &node.shape, node.read_value))
        .collect::<Vec<_>>();
    //println!(
    //    "[VC_DIAG] v2_plan block={} sidecar={} compression={:?} unshredded_rows={:?} residual_key_hashes={:?} any_key_nodes={:?} fields(query_column_id,root)={fields:?} value_bytes={value_bytes} typed_value_bytes={typed_value_bytes} nodes(step,shape,read_value)={node_steps:?} leaves(node,parent,kind,ordinal,offset,bytes,non_null)={leaf_details:?}",
    //    block_meta.location.0,
    //    meta.location.0,
    //    meta.compression,
    //    meta.unshredded_rows,
    //    meta.residual_key_hashes.as_ref().map(|keys| keys.key_hash_count()),
    //    meta.residual_key_hashes.as_ref().map(|keys| &keys.any_key_nodes),
    //);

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

// Temporary VC_DIAG: what a block stores for its shredded sidecar, and how
// much of the encoded and in-memory block metadata that is.
fn print_block_meta_v2(block_meta: &BlockMeta, meta: &VirtualBlockMetaV2) {
    let residual = meta.residual_key_hashes.as_ref();
    let key_hashes = residual.map_or(0, |keys| keys.key_hash_count());
    let any_key_nodes = residual.map(|keys| &keys.any_key_nodes);
    // Heap of the decoded keys: the hash bytes and the nodes of any key.
    let residual_heap_bytes = residual.map_or(0, |keys| {
        keys.key_hashes.capacity() + keys.any_key_nodes.capacity() * std::mem::size_of::<u32>()
    });
    let leaves = &meta.leaves;
    println!(
        "[VC_DIAG] v2_block_meta block={} rows={} encoded(block_meta={} v2={} leaves={} typed_stats={} residual_keys={}) residual_keys(recorded={} key_hashes={key_hashes} any_key_nodes={any_key_nodes:?} decoded_heap={residual_heap_bytes}) layout_index={} location={} file_size={} compression={:?} row_count={} unshredded_rows={:?} authoritative_sources={:?} leaves(count={} first_offset={} offsets={:?} lens={:?} non_null_counts={:?}) typed_stats={:?}",
        block_meta.location.0,
        block_meta.row_count,
        vc_diag_encoded_len(block_meta),
        vc_diag_encoded_len(meta),
        vc_diag_encoded_len(&meta.leaves),
        vc_diag_encoded_len(&meta.leaves.typed_stats),
        vc_diag_encoded_len(&meta.residual_key_hashes),
        residual.is_some(),
        meta.layout_index,
        meta.location.0,
        meta.file_size,
        meta.compression,
        meta.row_count,
        meta.unshredded_rows,
        meta.authoritative_sources,
        leaves.len(),
        leaves.first_offset,
        leaves.offsets,
        leaves.lens,
        leaves.non_null_counts,
        leaves.typed_stats,
    );
}

// Temporary VC_DIAG: the shredded layouts that a segment stores in its summary.
pub(super) fn print_segment_layouts_v2(summary: &Statistics, layouts: &VirtualSegmentLayoutsV2) {
    use std::fmt::Write as _;

    let mut lines = String::new();
    for (index, layout) in layouts.layouts.iter().enumerate() {
        let fingerprint: String = layout
            .schema_fingerprint
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let _ = writeln!(
            lines,
            "  layout={index} encoded={} fingerprint={fingerprint} leaf_count={} names={} sources={:?} nodes={}",
            vc_diag_encoded_len(layout),
            layout.leaf_count,
            layout.names.len(),
            layout
                .sources
                .iter()
                .map(|source| (source.source_column_id, source.root_node))
                .collect::<Vec<_>>(),
            layout.nodes.len(),
        );
        for (id, node) in layout.nodes.iter().enumerate() {
            let step = match &node.step {
                VirtualPathStepV2::Root => "<root>".to_string(),
                VirtualPathStepV2::Field(name) => layout
                    .names
                    .get(*name as usize)
                    .map_or_else(|| format!("<name {name}>"), |name| format!("{name:?}")),
                VirtualPathStepV2::ListElement => "[*]".to_string(),
            };
            let _ = writeln!(
                lines,
                "    node={id} parent={:?} step={step} shape={:?} value_leaf={} typed_value_leaf={:?}",
                node.parent, node.shape, node.value_leaf, node.typed_value_leaf,
            );
        }
    }
    println!(
        "[VC_DIAG] v2_segment_layouts blocks={} rows={} encoded(summary={} layouts={}) format_version={} residual_encoding={} layouts={}\n{lines}",
        summary.block_count,
        summary.row_count,
        vc_diag_encoded_len(summary),
        vc_diag_encoded_len(layouts),
        layouts.format_version,
        layouts.residual_encoding,
        layouts.layouts.len(),
    );
}

/// Temporary VC_DIAG: bytes of `value` in MessagePack, as segments encode
/// block metadata before compressing it.
fn vc_diag_encoded_len<T: serde::Serialize>(value: &T) -> usize {
    encode(&MetaEncoding::MessagePack, value).map_or(0, |bytes| bytes.len())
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
/// an index looking up its decimal string as a name as Jsonb does, or the
/// element of a list for any index.
fn child_at(
    layout: &VirtualLayoutV2,
    children: &[Vec<u32>],
    node: u32,
    step: &OwnedKeyPath,
) -> Option<u32> {
    let children = &children[node as usize];
    let field = |key: &str| {
        children
            .iter()
            .copied()
            .find(|child| layout.field_name(&layout.nodes[*child as usize].step) == Some(key))
    };
    match (&layout.nodes[node as usize].shape, step) {
        (VirtualNodeShapeV2::Object, OwnedKeyPath::Name(key)) => field(key),
        (VirtualNodeShapeV2::Object, OwnedKeyPath::Index(index)) => field(&index.to_string()),
        (VirtualNodeShapeV2::List, OwnedKeyPath::Index(_)) => children.first().copied(),
        _ => None,
    }
}

/// Whether the `value` leaf of `node` may hold the value at `step` from the
/// node in some row; `step` leads to a field of the layout if `to_field`.
///
/// Only a name step at an object node can rule the leaf out. A field of the
/// layout is never in the residual object of its object, and the keys outside
/// the layout are in `residual_key_hashes`. A value that does not match an object
/// node is stored whole and is not an object, so no name selects in it,
/// except the whole value of a source that could not be shredded, at its root.
fn value_may_hold(
    layout: &VirtualLayoutV2,
    meta: &VirtualBlockMetaV2,
    unshredded: bool,
    node: u32,
    step: &OwnedKeyPath,
    to_field: bool,
) -> bool {
    let layout_node = &layout.nodes[node as usize];
    // A `value` leaf without a value in the block holds nothing.
    if meta.leaves.non_null_counts[layout_node.value_leaf as usize] == 0 {
        return false;
    }
    let OwnedKeyPath::Name(key) = step else {
        return true;
    };
    if layout_node.shape != VirtualNodeShapeV2::Object
        || (layout_node.parent.is_none() && unshredded)
    {
        return true;
    }
    !to_field
        && meta
            .residual_key_hashes
            .as_ref()
            .is_none_or(|keys| keys.may_contain(node, key))
}
