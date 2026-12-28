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

use databend_common_catalog::plan::PushDownInfo;
use databend_common_catalog::plan::VirtualColumnField;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Column;
use databend_common_expression::ColumnBuilder;
use databend_common_expression::ColumnId;
use databend_common_expression::DataBlock;
use databend_common_expression::Evaluator;
use databend_common_expression::Expr;
use databend_common_expression::FunctionContext;
use databend_common_expression::types::Bitmap;
use databend_common_expression::types::DataType;
use databend_common_expression::types::NumberDataType;
use databend_common_functions::BUILTIN_FUNCTIONS;
use databend_common_metrics::storage::metrics_virtual_column_v2_prewhere;
use databend_storages_common_pruner::VirtualBlockReadPlanV2;
use databend_storages_common_pruner::VirtualReadStepV2;
use databend_storages_common_table_meta::meta::VirtualNodeShapeV2;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2 as Kind;
use jsonb::keypath::OwnedKeyPath;

use super::VirtualBlockReadResult;
use super::VirtualColumnReader;
use super::VirtualParquetSchemaCache;
use super::virtual_column_reader_v2::decode_sidecar_v2;
use crate::io::RowSelection;

/// An opportunistic filter, not a replacement for the query's Filter. Both
/// stages consume the same merged read. Only the second sees a row selection.
pub(crate) struct VirtualPrewhereV2 {
    filter: Expr,
    early: Vec<usize>,
    late: Vec<usize>,
    threshold: u64,
    // Avoid repeating a dense predicate on every block of this processor.
    skip_next: bool,
}

pub(crate) struct StagedColumns {
    pub columns: DataBlock,
    pub selection: Option<Bitmap>,
    pub early_bytes: usize,
    pub late_bytes: usize,
}

impl VirtualPrewhereV2 {
    pub(crate) fn try_create(push: &PushDownInfo, threshold: u64) -> Option<Self> {
        if threshold == 0
            || !push.is_deterministic
            || push.secure_filters.is_some()
            || push.sample.is_some()
            || push.change_type.is_some()
            || push.lazy_materialization
            || push.inverted_index.is_some()
            || push.vector_index.is_some()
        {
            return None;
        }
        let fields = &push.virtual_column.as_ref()?.virtual_column_fields;
        let filter = push.filters.as_ref()?.filter.as_expr(&BUILTIN_FUNCTIONS);
        if filter.data_type() != &DataType::Boolean || !safe_predicate(&filter) {
            return None;
        }
        let refs = filter.column_refs();
        let (early, late): (Vec<_>, Vec<_>) =
            (0..fields.len()).partition(|&i| refs.contains_key(&fields[i].name));
        if early.is_empty()
            || late.is_empty()
            || early.len() != refs.len()
            || early.iter().any(|&i| {
                refs.get(&fields[i].name) != Some(&DataType::from(fields[i].data_type.as_ref()))
            })
        {
            return None;
        }
        let filter = filter
            .project_column_ref(|name| {
                early
                    .iter()
                    .position(|&i| fields[i].name == *name)
                    .ok_or_else(|| ErrorCode::Internal("unknown virtual filter field"))
            })
            .ok()?;
        // Unlike physical prewhere the upper Filter remains, so require at least
        // half the rows to be eliminated before compacting the early columns.
        Some(Self {
            filter,
            early,
            late,
            threshold: threshold.min(50),
            skip_next: false,
        })
    }

    pub(crate) fn decode(
        &mut self,
        reader: &VirtualColumnReader,
        data: &VirtualBlockReadResult,
        cache: &mut VirtualParquetSchemaCache,
    ) -> Result<Option<StagedColumns>> {
        let fields = &reader.virtual_column_info.virtual_column_fields;
        let Some(plan) = data.v2.as_deref() else {
            return Ok(None);
        };
        if std::mem::take(&mut self.skip_next) {
            return Ok(None);
        }
        let Some((early, late)) = self.split(plan, fields) else {
            return Ok(None);
        };
        let ctx = reader.ctx.get_function_context()?;
        let mut first = early.decode(data, fields, &self.early, None, cache, &ctx)?;
        let early_bytes = first.memory_size();
        let value = Evaluator::new(&first, &ctx, &BUILTIN_FUNCTIONS).run(&self.filter)?;
        let Column::Boolean(mask) = value.convert_to_full_column(&DataType::Boolean, data.num_rows)
        else {
            return Err(ErrorCode::Internal(
                "virtual prewhere expected a boolean filter",
            ));
        };
        let selected = mask.len() - mask.null_count();
        // Dense selections are left to the original Filter. Avoid materializing a
        // second copy of the early columns and a fragmented Parquet selection.
        let selection = (selected * 100 < mask.len() * self.threshold as usize).then_some(mask);
        self.skip_next = selection.is_none();
        if let Some(mask) = &selection {
            first = first.filter_with_bitmap(mask)?;
        }
        let second = if selected == 0 {
            let mut empty = DataBlock::new(vec![], 0);
            for &i in &self.late {
                let ty = DataType::from(fields[i].data_type.as_ref());
                empty.add_column(ColumnBuilder::with_capacity(&ty, 0).build());
            }
            empty
        } else {
            late.decode(data, fields, &self.late, selection.as_ref(), cache, &ctx)?
        };
        metrics_virtual_column_v2_prewhere(data.num_rows as u64, second.num_rows() as u64);
        let late_bytes = second.memory_size();
        let mut columns = Vec::with_capacity(fields.len());
        let mut a = first.columns().iter();
        let mut b = second.columns().iter();
        let mut early = self.early.iter().copied().peekable();
        for i in 0..fields.len() {
            let entry = if early.next_if_eq(&i).is_some() {
                a.next()
            } else {
                b.next()
            };
            columns.push(
                entry
                    .ok_or_else(|| ErrorCode::Internal("missing staged virtual column"))?
                    .clone(),
            );
        }
        Ok(Some(StagedColumns {
            columns: DataBlock::new(columns, first.num_rows()),
            selection,
            early_bytes,
            late_bytes,
        }))
    }

    fn split(
        &self,
        plan: &VirtualBlockReadPlanV2,
        fields: &[VirtualColumnField],
    ) -> Option<(Stage, Stage)> {
        // Each scalar must belong to exactly one stage. Shared object ancestors
        // carry only definition levels, never a shared residual or list offset.
        if plan
            .nodes
            .iter()
            .any(|n| n.read_value || matches!(n.shape, VirtualNodeShapeV2::List))
        {
            return None;
        }
        let mut stages = vec![None; plan.nodes.len()];
        for (early, indices) in [(true, &self.early), (false, &self.late)] {
            for &i in indices {
                let field = fields.get(i)?;
                let mut node = (*plan.fields.get(&field.query_column_id)?)?;
                for step in &field.key_paths.paths {
                    let OwnedKeyPath::Name(key) = step else {
                        return None;
                    };
                    node = plan.nodes.iter().position(|n| {
                        n.parent == Some(node)
                            && matches!(&n.step, VirtualReadStepV2::Field(name) if name == key)
                    })? as u32;
                }
                let leaf = plan.nodes.get(node as usize)?;
                let VirtualNodeShapeV2::Scalar(kind) = &leaf.shape else {
                    return None;
                };
                // Never hide a failing cast by evaluating it on fewer rows.
                let target = DataType::from(field.data_type.as_ref()).remove_nullable();
                if !leaf.read_typed
                    || !matches!(
                        (kind, target),
                        (Kind::String, DataType::String)
                            | (Kind::Boolean, DataType::Boolean | DataType::String)
                            | (
                                Kind::Integer | Kind::Int64 | Kind::UInt64,
                                DataType::Number(NumberDataType::Int64) | DataType::String
                            )
                    )
                {
                    return None;
                }
                if stages[node as usize]
                    .replace(early)
                    .is_some_and(|old| old != early)
                {
                    return None;
                }
            }
        }
        Some((
            Stage::project(plan, &stages, true)?,
            Stage::project(plan, &stages, false)?,
        ))
    }
}

// Only repeat total comparisons. A pushed predicate need not preserve the
// evaluation order of casts, UDFs or other potentially throwing expressions.
fn safe_predicate(expr: &Expr<String>) -> bool {
    match expr {
        Expr::ColumnRef(_) | Expr::Constant(_) => true,
        Expr::Cast(cast) => {
            matches!(cast.dest_type, DataType::Nullable(_))
                && cast.dest_type.remove_nullable_ref()
                    == cast.expr.data_type().remove_nullable_ref()
                && safe_predicate(&cast.expr)
        }
        Expr::FunctionCall(call) => {
            matches!(
                call.function.signature.name.as_str(),
                "and_filters"
                    | "and"
                    | "or"
                    | "is_true"
                    | "eq"
                    | "noteq"
                    | "lt"
                    | "lte"
                    | "gt"
                    | "gte"
                    | "is_null"
                    | "is_not_null"
            ) && call.args.iter().all(safe_predicate)
        }
        _ => false,
    }
}

struct Stage {
    plan: VirtualBlockReadPlanV2,
    chunks: Vec<ColumnId>,
}

impl Stage {
    fn project(
        plan: &VirtualBlockReadPlanV2,
        stages: &[Option<bool>],
        early: bool,
    ) -> Option<Self> {
        let mut keep: Vec<_> = stages.iter().map(|s| *s == Some(early)).collect();
        for (i, node) in plan.nodes.iter().enumerate().rev() {
            if keep[i]
                && let Some(parent) = node.parent
            {
                *keep.get_mut(parent as usize)? = true;
            }
        }
        let mut remap = vec![None; plan.nodes.len()];
        let mut nodes = Vec::new();
        let mut leaves = Vec::new();
        let mut chunks = Vec::new();
        let mut chunk = 0;
        for (i, node) in plan.nodes.iter().enumerate() {
            if keep[i] {
                let mut node = node.clone();
                node.parent = match node.parent {
                    Some(p) => Some(remap[p as usize]?),
                    None => None,
                };
                remap[i] = Some(nodes.len() as u32);
                if node.read_typed {
                    leaves.push(plan.leaves.get(chunk)?.clone());
                    chunks.push(chunk as ColumnId);
                }
                nodes.push(node);
            }
            chunk += usize::from(node.read_typed);
        }
        if chunk != plan.leaves.len() || chunks.is_empty() {
            return None;
        }
        let fields = plan
            .fields
            .iter()
            .filter_map(|(&id, &root)| {
                let mapped = remap.get(root? as usize).copied().flatten()?;
                Some((id, Some(mapped)))
            })
            .collect();
        Some(Self {
            plan: VirtualBlockReadPlanV2 {
                location: plan.location.clone(),
                compression: plan.compression,
                nodes,
                leaves,
                fields,
            },
            chunks,
        })
    }

    fn decode(
        &self,
        data: &VirtualBlockReadResult,
        fields: &[VirtualColumnField],
        indices: &[usize],
        mask: Option<&Bitmap>,
        cache: &mut VirtualParquetSchemaCache,
        ctx: &FunctionContext,
    ) -> Result<DataBlock> {
        let selection = mask.map(|m| RowSelection::from(m).to_parquet());
        let rows = mask.map_or(data.num_rows, |m| m.len() - m.null_count());
        let decoded = decode_sidecar_v2(
            &self.plan,
            &data.data,
            data.num_rows,
            selection,
            Some(&self.chunks),
            Some(cache),
        )?;
        if decoded.num_rows() != rows {
            return Err(ErrorCode::Internal("virtual prewhere row count mismatch"));
        }
        let mut block = DataBlock::new(vec![], rows);
        for &i in indices {
            let field = &fields[i];
            let root = self
                .plan
                .fields
                .get(&field.query_column_id)
                .ok_or_else(|| ErrorCode::Internal("missing virtual prewhere source"))?;
            decoded.append_field(&mut block, field, *root, ctx)?;
        }
        Ok(block)
    }
}

#[cfg(test)]
mod tests {
    use databend_storages_common_pruner::VirtualReadNodeV2;
    use databend_storages_common_table_meta::meta::Compression;

    use super::*;

    #[test]
    fn projected_chunks_keep_original_ordinals() {
        let root = |id| VirtualReadNodeV2 {
            parent: None,
            step: VirtualReadStepV2::Source(id),
            shape: VirtualNodeShapeV2::Object,
            read_value: false,
            read_typed: false,
        };
        let field = |parent, name: &str| VirtualReadNodeV2 {
            parent: Some(parent),
            step: VirtualReadStepV2::Field(name.to_owned()),
            shape: VirtualNodeShapeV2::Scalar(Kind::String),
            read_value: false,
            read_typed: true,
        };
        let plan = VirtualBlockReadPlanV2 {
            location: String::new(),
            compression: Compression::Zstd,
            nodes: vec![
                root(1),
                field(0, "a"),
                field(0, "b"),
                root(2),
                field(3, "c"),
            ],
            leaves: vec![0..10, 10..25, 25..50],
            fields: [(10, Some(0)), (11, Some(0)), (12, Some(3))].into(),
        };
        let labels = [None, Some(false), Some(true), None, Some(false)];
        let early = Stage::project(&plan, &labels, true).unwrap();
        let late = Stage::project(&plan, &labels, false).unwrap();
        assert_eq!(early.chunks, [1]);
        assert_eq!(late.chunks, [0, 2]);
        assert_eq!(late.plan.leaves, [0..10, 25..50]);
        assert_eq!(late.plan.fields[&12], Some(2));
        assert_eq!(late.plan.nodes[3].parent, Some(2));
    }
}
