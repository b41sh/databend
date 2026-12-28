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

use std::collections::HashMap;

use databend_common_expression::ColumnId;
use databend_common_expression::TableDataType;
use databend_common_expression::types::DataType;
use databend_common_expression::types::NumberDataType;
use databend_storages_common_index::VirtualColumnStat;
use databend_storages_common_table_meta::meta::VirtualBlockMetaV2;
use databend_storages_common_table_meta::meta::VirtualLayoutV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2 as Kind;
use jsonb::keypath::OwnedKeyPath;

use crate::ProjectedVirtualPath;

/// Query-local, shared by all blocks with this layout. No per-block range,
/// residual proof, validity or source fallback decision belongs here.
#[derive(Debug, Clone)]
pub struct VirtualProjectionV2 {
    pub layout: VirtualLayoutV2,
    pub children: Vec<Vec<u32>>,
    paths: HashMap<ColumnId, HashMap<String, Path>>,
}

#[derive(Debug, Clone)]
struct Path {
    // Root followed by the longest matching prefix, including list elements.
    nodes: Vec<u32>,
    exact_object_path: bool,
}

impl VirtualProjectionV2 {
    pub(crate) fn new(
        layout: &VirtualLayoutV2,
        requested: &[(ColumnId, ProjectedVirtualPath)],
    ) -> Self {
        let mut children = vec![Vec::new(); layout.nodes.len()];
        for (id, node) in layout.nodes.iter().enumerate() {
            if let Some(parent) = node.parent {
                children[parent as usize].push(id as u32);
            }
        }
        let mut paths = HashMap::new();
        for (source, path) in requested {
            let Some(root) = layout.source(*source) else {
                continue;
            };
            let mut node = root.root_node;
            let mut nodes = vec![node];
            for step in &path.steps.paths {
                let siblings = &children[node as usize];
                let field = |key: &str| {
                    siblings
                        .iter()
                        .copied()
                        .find(|&id| layout.field_name(&layout.nodes[id as usize].step) == Some(key))
                };
                let child = match (&layout.nodes[node as usize].shape, step) {
                    (VirtualNodeShapeV2::Object, OwnedKeyPath::Name(key)) => field(key),
                    (VirtualNodeShapeV2::Object, OwnedKeyPath::Index(i)) => field(&i.to_string()),
                    (VirtualNodeShapeV2::List, OwnedKeyPath::Index(_)) => siblings.first().copied(),
                    _ => None,
                };
                let Some(child) = child else { break };
                nodes.push(child);
                node = child;
            }
            let exact_object_path = nodes.len() == path.steps.paths.len() + 1
                && path
                    .steps
                    .paths
                    .iter()
                    .all(|s| matches!(s, OwnedKeyPath::Name(_)));
            paths
                .entry(*source)
                .or_insert_with(HashMap::new)
                .insert(path.path.clone(), Path {
                    nodes,
                    exact_object_path,
                });
        }
        Self {
            layout: layout.clone(),
            children,
            paths,
        }
    }

    pub fn nodes(&self, source: ColumnId, path: &str) -> Option<&[u32]> {
        Some(&self.paths.get(&source)?.get(path)?.nodes)
    }

    /// Call only after checking the block's leaf metadata against this layout.
    /// An exact named child is excluded from a shredded object's residual. An
    /// unshredded row, on the other hand, can hide any key in the root value.
    pub fn statistics(
        &self,
        meta: &VirtualBlockMetaV2,
        source: ColumnId,
        path: &str,
        query_column_id: ColumnId,
        target: &TableDataType,
    ) -> Option<VirtualColumnStat> {
        let path = self.paths.get(&source)?.get(path)?;
        if !path.exact_object_path || meta.unshredded_rows != Some(0) {
            return None;
        }
        let node = self.layout.node(*path.nodes.last()?)?;
        let VirtualNodeShapeV2::Scalar(kind) = &node.shape else {
            return None;
        };
        let leaf = node.typed_value_leaf?;
        let bounds = meta.leaves.typed_stats(leaf)?;
        let residual = *meta.leaves.non_null_counts.get(node.value_leaf as usize)?;
        let non_null = *meta.leaves.non_null_counts.get(leaf as usize)?;
        if non_null == 0
            || non_null.checked_add(residual)? > meta.row_count
            || (residual != 0 && !bounds.residual_json_nulls)
            || bounds.min > bounds.max
        {
            return None;
        }
        // Never apply scalar bounds to raw Variant or a non-monotonic cast.
        let physical = match kind {
            Kind::String => TableDataType::String,
            Kind::Boolean => TableDataType::Boolean,
            Kind::Integer | Kind::Int64 | Kind::UInt64 => {
                TableDataType::Number(NumberDataType::Int64)
            }
            Kind::Date => TableDataType::Date,
            Kind::Timestamp => TableDataType::Timestamp,
            _ => return None,
        };
        if target.remove_nullable() != physical
            || (!target.is_nullable() && non_null != meta.row_count)
            || bounds
                .min
                .as_ref()
                .infer_common_type(&bounds.max.as_ref())?
                != DataType::from(&physical)
        {
            return None;
        }
        Some(VirtualColumnStat {
            query_column_id,
            min: bounds.min.clone(),
            max: bounds.max.clone(),
            null_count: meta.row_count - non_null,
            data_type: target.clone(),
        })
    }
}
