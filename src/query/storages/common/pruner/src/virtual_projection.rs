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
use databend_common_expression::Scalar;
use databend_common_expression::TableDataType;
use databend_common_expression::types::DataType;
use databend_common_expression::types::Decimal;
use databend_common_expression::types::DecimalDataType;
use databend_common_expression::types::DecimalScalar;
use databend_common_expression::types::DecimalSize;
use databend_common_expression::types::NumberDataType;
use databend_common_expression::types::NumberScalar;
use databend_common_expression::types::date::check_date;
use databend_common_expression::types::timestamp::check_timestamp;
use databend_storages_common_index::VirtualColumnStat;
use databend_storages_common_table_meta::meta::VirtualBlockMeta;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualTypedKind as Kind;
use jsonb::keypath::OwnedKeyPath;

use crate::ProjectedVirtualPath;

/// Query-local, shared by all blocks with this layout. No per-block range,
/// residual proof, validity or source fallback decision belongs here.
#[derive(Debug, Clone)]
pub struct VirtualProjection {
    pub layout: VirtualLayout,
    paths: HashMap<ColumnId, HashMap<String, Path>>,
}

#[derive(Debug, Clone)]
struct Path {
    // Root followed by the longest matching prefix, including list elements.
    nodes: Vec<u32>,
    exact_object_path: bool,
}

impl VirtualProjection {
    pub(crate) fn new(
        layout: &VirtualLayout,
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
                    (VirtualNodeShape::Object, OwnedKeyPath::Name(key)) => field(key),
                    (VirtualNodeShape::Object, OwnedKeyPath::Index(i)) => field(&i.to_string()),
                    (VirtualNodeShape::List, OwnedKeyPath::Index(_)) => siblings.first().copied(),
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
        meta: &VirtualBlockMeta,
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
        let VirtualNodeShape::Scalar(kind) = &node.shape else {
            return None;
        };
        let leaf = node.typed_value_leaf?;
        let bounds = meta.leaves.typed_stats(leaf)?;
        let residual = meta.leaves.non_null_count(node.value_leaf);
        let non_null = meta.leaves.non_null_count(leaf);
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
            Kind::Float64 => TableDataType::Number(NumberDataType::Float64),
            Kind::Decimal64 { scale } => TableDataType::Decimal(DecimalDataType::Decimal64(
                DecimalSize::new(i64::MAX_PRECISION, *scale).ok()?,
            )),
            Kind::Decimal128 { scale } => TableDataType::Decimal(DecimalDataType::Decimal128(
                DecimalSize::new(i128::MAX_PRECISION, *scale).ok()?,
            )),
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
            || !bounds_in_range(&bounds.min, &bounds.max)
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

/// Guards against persisted bounds that Variant casts clamp, reject, or sort
/// differently from SQL comparisons (such as NaN floats, out-of-range
/// dates/timestamps, or unvalidated decimal coefficients).
fn bounds_in_range(min: &Scalar, max: &Scalar) -> bool {
    match (min, max) {
        (Scalar::Number(NumberScalar::Float64(lo)), Scalar::Number(NumberScalar::Float64(hi))) => {
            !lo.is_nan() && !hi.is_nan()
        }
        (
            Scalar::Decimal(DecimalScalar::Decimal64(lo, _)),
            Scalar::Decimal(DecimalScalar::Decimal64(hi, _)),
        ) => {
            *lo >= i64::min_for_precision(i64::MAX_PRECISION)
                && *hi <= i64::max_for_precision(i64::MAX_PRECISION)
        }
        (
            Scalar::Decimal(DecimalScalar::Decimal128(lo, _)),
            Scalar::Decimal(DecimalScalar::Decimal128(hi, _)),
        ) => {
            *lo >= i128::min_for_precision(i128::MAX_PRECISION)
                && *hi <= i128::max_for_precision(i128::MAX_PRECISION)
        }
        (Scalar::Date(lo), Scalar::Date(hi)) => {
            check_date(i64::from(*lo)).is_ok() && check_date(i64::from(*hi)).is_ok()
        }
        (Scalar::Timestamp(lo), Scalar::Timestamp(hi)) => {
            check_timestamp(*lo).is_ok() && check_timestamp(*hi).is_ok()
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use databend_common_expression::types::number::F64;
    use databend_storages_common_table_meta::meta::Compression;
    use databend_storages_common_table_meta::meta::VirtualLayoutNode;
    use databend_storages_common_table_meta::meta::VirtualLeafMetas;
    use databend_storages_common_table_meta::meta::VirtualPathStep;
    use databend_storages_common_table_meta::meta::VirtualSourceLayout;
    use databend_storages_common_table_meta::meta::VirtualTypedLeafStats;
    use jsonb::keypath::OwnedKeyPaths;

    use super::*;

    fn test_projection_and_meta(
        kind: Kind,
        min: Scalar,
        max: Scalar,
    ) -> (VirtualProjection, VirtualBlockMeta) {
        let mut layout = VirtualLayout {
            schema_fingerprint: [0; 16],
            leaf_count: 3,
            names: vec!["x".to_string()],
            sources: vec![VirtualSourceLayout {
                source_column_id: 1,
                root_node: 0,
            }],
            nodes: vec![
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
                    shape: VirtualNodeShape::Scalar(kind),
                    value_leaf: 1,
                    typed_value_leaf: Some(2),
                },
            ],
        };
        layout.schema_fingerprint = layout.fingerprint();
        let req = vec![(
            1,
            ProjectedVirtualPath::new(&OwnedKeyPaths {
                paths: vec![OwnedKeyPath::Name("x".to_string())],
            }),
        )];
        let projection = VirtualProjection::new(&layout, &req);
        let meta = VirtualBlockMeta {
            layout_index: 0,
            layout_fingerprint: layout.schema_fingerprint,
            location: ("1/_vb_v3/b.parquet".to_string(), 0),
            file_size: 100,
            compression: Compression::Lz4,
            row_count: 10,
            leaves: VirtualLeafMetas {
                omitted_leaves: VirtualLeafMetas::encode_omitted_leaves([0, 1]),
                first_offset: 0,
                offsets: None,
                lens: vec![50],
                non_null_counts: vec![10],
                typed_stats: vec![VirtualTypedLeafStats {
                    leaf: 2,
                    min,
                    max,
                    residual_json_nulls: false,
                }],
                json_null_only: Vec::new(),
            },
            authoritative_sources: Vec::new(),
            unshredded_rows: Some(0),
            residual_key_hashes: None,
            list_max_lens: None,
        };
        (projection, meta)
    }

    #[test]
    fn test_statistics_float_decimal_and_range_guards() {
        let f64_ty = TableDataType::Number(NumberDataType::Float64).wrap_nullable();
        let (proj, meta) = test_projection_and_meta(
            Kind::Float64,
            Scalar::Number(NumberScalar::Float64(F64::from(1.5))),
            Scalar::Number(NumberScalar::Float64(F64::from(9.5))),
        );
        assert!(proj.statistics(&meta, 1, "x", 99, &f64_ty).is_some());

        let (proj, meta) = test_projection_and_meta(
            Kind::Float64,
            Scalar::Number(NumberScalar::Float64(F64::from(1.5))),
            Scalar::Number(NumberScalar::Float64(F64::from(f64::NAN))),
        );
        assert!(proj.statistics(&meta, 1, "x", 99, &f64_ty).is_none());

        let size64 = DecimalSize::new(18, 2).unwrap();
        let dec64_ty = TableDataType::Decimal(DecimalDataType::Decimal64(size64)).wrap_nullable();
        let (proj, meta) = test_projection_and_meta(
            Kind::Decimal64 { scale: 2 },
            Scalar::Decimal(DecimalScalar::Decimal64(100, size64)),
            Scalar::Decimal(DecimalScalar::Decimal64(500, size64)),
        );
        assert!(proj.statistics(&meta, 1, "x", 99, &dec64_ty).is_some());

        // Coefficient exceeding precision 18 is rejected.
        let (proj, meta) = test_projection_and_meta(
            Kind::Decimal64 { scale: 2 },
            Scalar::Decimal(DecimalScalar::Decimal64(0, size64)),
            Scalar::Decimal(DecimalScalar::Decimal64(i64::MAX, size64)),
        );
        assert!(proj.statistics(&meta, 1, "x", 99, &dec64_ty).is_none());

        // Out-of-range Date and Timestamp bounds are rejected.
        let date_ty = TableDataType::Date.wrap_nullable();
        let (proj, meta) =
            test_projection_and_meta(Kind::Date, Scalar::Date(0), Scalar::Date(i32::MAX));
        assert!(proj.statistics(&meta, 1, "x", 99, &date_ty).is_none());

        let ts_ty = TableDataType::Timestamp.wrap_nullable();
        let (proj, meta) = test_projection_and_meta(
            Kind::Timestamp,
            Scalar::Timestamp(0),
            Scalar::Timestamp(i64::MAX),
        );
        assert!(proj.statistics(&meta, 1, "x", 99, &ts_ty).is_none());
    }
}
