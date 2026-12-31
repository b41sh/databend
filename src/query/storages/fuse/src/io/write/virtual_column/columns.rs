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

//! Column buffers of the nodes of a layout, and their Arrow arrays.

use std::sync::Arc;

use arrow_array::Array;
use arrow_array::ArrayRef;
use arrow_array::BooleanArray;
use arrow_array::LargeBinaryArray;
use arrow_array::ListArray;
use arrow_array::PrimitiveArray;
use arrow_array::StructArray;
use arrow_array::types::Date32Type;
use arrow_array::types::Decimal64Type;
use arrow_array::types::Decimal128Type;
use arrow_array::types::Float64Type;
use arrow_array::types::Int64Type;
use arrow_array::types::TimestampMicrosecondType;
use arrow_buffer::BooleanBufferBuilder;
use arrow_buffer::Buffer;
use arrow_buffer::NullBuffer;
use arrow_buffer::OffsetBuffer;
use arrow_buffer::ScalarBuffer;
use arrow_schema::DataType;
use arrow_schema::FieldRef;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Scalar;
use databend_common_expression::types::Decimal;
use databend_common_expression::types::DecimalScalar;
use databend_common_expression::types::DecimalSize;
use databend_common_expression::types::NumberScalar;
use databend_common_expression::types::date::check_date;
use databend_common_expression::types::number::F64;
use databend_common_expression::types::timestamp::check_timestamp;
use databend_common_storage::MetaHLL;
use databend_storages_common_blocks::high_cardinality;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualTypedKind;
use jsonb::LeafSpan;

use super::leaf_tape::LeafTape;
use super::leaf_tape::RowBuffer;

/// A value shredded into a `typed_value` leaf. String and binary contents
/// are a range of the visited Jsonb bytes.
#[derive(Clone, Copy, Debug)]
pub(super) enum TypedValue {
    Boolean(bool),
    Bytes(LeafSpan),
    Int32(i32),
    Int64(i64),
    Int128(i128),
    Float64(f64),
}

/// A nullable column of byte strings.
#[derive(Debug)]
pub(super) struct BytesColumn {
    data: Vec<u8>,
    offsets: Vec<i64>,
    validity: BooleanBufferBuilder,
    non_null: u64,
}

impl BytesColumn {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            offsets: vec![0],
            validity: BooleanBufferBuilder::new(0),
            non_null: 0,
        }
    }

    pub(super) fn push_null(&mut self) {
        self.offsets.push(self.data.len() as i64);
        self.validity.append(false);
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
        self.end_value();
    }

    /// Appends `pos` of `doc` as a Jsonb value of its own.
    pub(super) fn push_jsonb(&mut self, pos: &LeafSpan, doc: &[u8]) -> Result<()> {
        pos.write_jsonb_to(doc, &mut self.data)
            .map_err(|err| ErrorCode::BadBytes(format!("Invalid Jsonb leaf: {err}")))?;
        self.end_value();
        Ok(())
    }

    fn end_value(&mut self) {
        self.offsets.push(self.data.len() as i64);
        self.validity.append(true);
        self.non_null += 1;
    }

    pub(super) fn non_null(&self) -> u64 {
        self.non_null
    }

    pub(super) fn high_cardinality(&self) -> bool {
        if self.non_null == 0 {
            return false;
        }
        let mut ndv = MetaHLL::new();
        for (row, offsets) in self.offsets.windows(2).enumerate() {
            if self.validity.get_bit(row) {
                ndv.add_object(&self.data[offsets[0] as usize..offsets[1] as usize]);
            }
        }
        high_cardinality(ndv.count() as u64, self.non_null as usize)
    }

    fn finish_binary(&mut self) -> Result<ArrayRef> {
        let (offsets, data, nulls) = self.take_parts();
        Ok(Arc::new(LargeBinaryArray::try_new(offsets, data, nulls)?))
    }

    fn take_parts(&mut self) -> (OffsetBuffer<i64>, Buffer, Option<NullBuffer>) {
        let offsets = std::mem::replace(&mut self.offsets, vec![0]);
        let data = std::mem::take(&mut self.data);
        (
            OffsetBuffer::new(ScalarBuffer::from(offsets)),
            Buffer::from_vec(data),
            finish_nulls(&mut self.validity),
        )
    }
}

#[derive(Debug)]
enum ScalarValues {
    Boolean(BooleanBufferBuilder),
    Bytes(Box<LeafTape>),
    Int32(Vec<i32>),
    Int64(Vec<i64>),
    Int128(Vec<i128>),
    Float64(Vec<f64>),
}

/// The `typed_value` leaf of a scalar node.
#[derive(Debug)]
pub(super) struct ScalarColumn {
    kind: VirtualTypedKind,
    values: ScalarValues,
    /// Unused by `Bytes`, which has its own.
    validity: BooleanBufferBuilder,
    non_null: u64,
}

impl ScalarColumn {
    fn new(kind: VirtualTypedKind) -> Self {
        let values = match kind {
            VirtualTypedKind::Boolean => ScalarValues::Boolean(BooleanBufferBuilder::new(0)),
            VirtualTypedKind::String | VirtualTypedKind::Binary => {
                ScalarValues::Bytes(Box::default())
            }
            VirtualTypedKind::Date => ScalarValues::Int32(Vec::new()),
            VirtualTypedKind::Integer
            | VirtualTypedKind::Int64
            | VirtualTypedKind::UInt64
            | VirtualTypedKind::Decimal64 { .. }
            | VirtualTypedKind::Timestamp
            | VirtualTypedKind::TimestampNtz
            | VirtualTypedKind::TimestampTz { .. } => ScalarValues::Int64(Vec::new()),
            VirtualTypedKind::Decimal128 { .. } => ScalarValues::Int128(Vec::new()),
            VirtualTypedKind::Float64 => ScalarValues::Float64(Vec::new()),
        };
        Self {
            kind,
            values,
            validity: BooleanBufferBuilder::new(0),
            non_null: 0,
        }
    }

    pub(super) fn push_null(&mut self) {
        match &mut self.values {
            ScalarValues::Boolean(values) => values.append(false),
            ScalarValues::Bytes(values) => return values.push_null(),
            ScalarValues::Int32(values) => values.push(0),
            ScalarValues::Int64(values) => values.push(0),
            ScalarValues::Int128(values) => values.push(0),
            ScalarValues::Float64(values) => values.push(0.0),
        }
        self.validity.append(false);
    }

    /// Appends a value that the shredder matched with the kind of this
    /// column, so it has the variant of `values`.
    pub(super) fn push(
        &mut self,
        value: TypedValue,
        doc: &[u8],
        source: RowBuffer<'_>,
    ) -> Result<()> {
        match (&mut self.values, value) {
            (ScalarValues::Boolean(values), TypedValue::Boolean(value)) => values.append(value),
            (ScalarValues::Bytes(values), TypedValue::Bytes(span)) => {
                values.push(span, doc, source)?;
                self.non_null += 1;
                return Ok(());
            }
            (ScalarValues::Int32(values), TypedValue::Int32(value)) => values.push(value),
            (ScalarValues::Int64(values), TypedValue::Int64(value)) => values.push(value),
            (ScalarValues::Int128(values), TypedValue::Int128(value)) => values.push(value),
            (ScalarValues::Float64(values), TypedValue::Float64(value)) => values.push(value),
            _ => {
                return Err(ErrorCode::Internal(format!(
                    "Shredded value {value:?} does not match {:?}",
                    self.kind
                )));
            }
        }
        self.validity.append(true);
        self.non_null += 1;
        Ok(())
    }

    pub(super) fn non_null(&self) -> u64 {
        self.non_null
    }

    /// Use the leaf's own population, not the root row count: lists can
    /// expand the row count and optional fields can be very sparse.
    pub(super) fn high_cardinality(&self) -> bool {
        if self.non_null == 0 {
            return false;
        }
        fn estimate(values: impl Iterator<Item = impl std::hash::Hash>) -> u64 {
            let mut ndv = MetaHLL::new();
            for value in values {
                ndv.add_object(&value);
            }
            ndv.count() as u64
        }
        let valid = |i| self.validity.get_bit(i);
        let ndv = match &self.values {
            ScalarValues::Bytes(values) => estimate(values.values()),
            ScalarValues::Boolean(_) => return false,
            ScalarValues::Int32(values) => estimate(valid_values(values, valid)),
            ScalarValues::Int64(values) => estimate(valid_values(values, valid)),
            ScalarValues::Int128(values) => estimate(valid_values(values, valid)),
            ScalarValues::Float64(values) => {
                estimate(valid_values(values, valid).map(f64::to_bits))
            }
        };
        high_cardinality(ndv, self.non_null as usize)
    }

    fn finish(&mut self, data_type: &DataType) -> Result<ArrayRef> {
        let nulls = finish_nulls(&mut self.validity);
        Ok(match &mut self.values {
            ScalarValues::Boolean(values) => Arc::new(BooleanArray::new(values.finish(), nulls)),
            ScalarValues::Bytes(values) => {
                values.finish(matches!(data_type, DataType::LargeUtf8))?
            }
            ScalarValues::Int32(values) => Arc::new(
                PrimitiveArray::<Date32Type>::new(
                    ScalarBuffer::from(std::mem::take(values)),
                    nulls,
                )
                .with_data_type(data_type.clone()),
            ),
            ScalarValues::Int64(values) => {
                let values = ScalarBuffer::from(std::mem::take(values));
                match data_type {
                    DataType::Decimal64(_, _) => Arc::new(
                        PrimitiveArray::<Decimal64Type>::new(values, nulls)
                            .with_data_type(data_type.clone()),
                    ),
                    DataType::Timestamp(_, _) => Arc::new(
                        PrimitiveArray::<TimestampMicrosecondType>::new(values, nulls)
                            .with_data_type(data_type.clone()),
                    ),
                    _ => Arc::new(PrimitiveArray::<Int64Type>::new(values, nulls)),
                }
            }
            ScalarValues::Int128(values) => Arc::new(
                PrimitiveArray::<Decimal128Type>::new(
                    ScalarBuffer::from(std::mem::take(values)),
                    nulls,
                )
                .with_data_type(data_type.clone()),
            ),
            ScalarValues::Float64(values) => Arc::new(PrimitiveArray::<Float64Type>::new(
                ScalarBuffer::from(std::mem::take(values)),
                nulls,
            )),
        })
    }

    /// The min and max of the values, for the kinds that block pruning can
    /// compare. Computed before `finish`, which takes the values.
    // TimestampTz needs bounds that preserve its offset; TimestampNtz has no
    // direct Variant cast.
    fn min_max(&self) -> Option<(Scalar, Scalar)> {
        if self.non_null == 0 {
            return None;
        }
        let valid = |index: usize| self.validity.get_bit(index);
        match (&self.kind, &self.values) {
            (VirtualTypedKind::String, ScalarValues::Bytes(values)) => values.string_bounds(),
            (VirtualTypedKind::Boolean, ScalarValues::Boolean(values)) => {
                let (min, max) = bounds(
                    (0..values.len())
                        .filter(|i| valid(*i))
                        .map(|i| values.get_bit(i)),
                )?;
                Some((Scalar::Boolean(min), Scalar::Boolean(max)))
            }
            (VirtualTypedKind::Date, ScalarValues::Int32(values)) => {
                let (min, max) = bounds(valid_values(values, valid))?;
                if check_date(i64::from(min)).is_err() || check_date(i64::from(max)).is_err() {
                    return None;
                }
                Some((Scalar::Date(min), Scalar::Date(max)))
            }
            (kind, ScalarValues::Int64(values)) => {
                let (min, max) = bounds(valid_values(values, valid))?;
                match kind {
                    VirtualTypedKind::Integer
                    | VirtualTypedKind::Int64
                    | VirtualTypedKind::UInt64 => Some((
                        Scalar::Number(NumberScalar::Int64(min)),
                        Scalar::Number(NumberScalar::Int64(max)),
                    )),
                    VirtualTypedKind::Decimal64 { scale } => {
                        let size = DecimalSize::new(i64::MAX_PRECISION, *scale).ok()?;
                        if min < i64::min_for_precision(i64::MAX_PRECISION)
                            || max > i64::max_for_precision(i64::MAX_PRECISION)
                        {
                            return None;
                        }
                        Some((
                            Scalar::Decimal(DecimalScalar::Decimal64(min, size)),
                            Scalar::Decimal(DecimalScalar::Decimal64(max, size)),
                        ))
                    }
                    VirtualTypedKind::Timestamp => {
                        if check_timestamp(min).is_err() || check_timestamp(max).is_err() {
                            return None;
                        }
                        Some((Scalar::Timestamp(min), Scalar::Timestamp(max)))
                    }
                    _ => None,
                }
            }
            (VirtualTypedKind::Decimal128 { scale }, ScalarValues::Int128(values)) => {
                let (min, max) = bounds(valid_values(values, valid))?;
                let size = DecimalSize::new(i128::MAX_PRECISION, *scale).ok()?;
                if min < i128::min_for_precision(i128::MAX_PRECISION)
                    || max > i128::max_for_precision(i128::MAX_PRECISION)
                {
                    return None;
                }
                Some((
                    Scalar::Decimal(DecimalScalar::Decimal128(min, size)),
                    Scalar::Decimal(DecimalScalar::Decimal128(max, size)),
                ))
            }
            (VirtualTypedKind::Float64, ScalarValues::Float64(values)) => {
                let values = valid_values(values, valid).map(F64::from);
                let (min, max) = bounds(values)?;
                // `OrderedFloat` sorts NaN highest, so any NaN in the block makes `max` NaN.
                if min.is_nan() || max.is_nan() {
                    return None;
                }
                Some((
                    Scalar::Number(NumberScalar::Float64(min)),
                    Scalar::Number(NumberScalar::Float64(max)),
                ))
            }
            _ => None,
        }
    }
}

fn valid_values<'v, T: Copy>(
    values: &'v [T],
    valid: impl Fn(usize) -> bool + 'v,
) -> impl Iterator<Item = T> + 'v {
    values
        .iter()
        .enumerate()
        .filter(move |(index, _)| valid(*index))
        .map(|(_, value)| *value)
}

fn bounds<T: Copy + Ord>(mut values: impl Iterator<Item = T>) -> Option<(T, T)> {
    let first = values.next()?;
    Some(values.fold((first, first), |(min, max), value| {
        (min.min(value), max.max(value))
    }))
}

#[derive(Debug)]
pub(super) enum TypedColumns {
    Scalar(ScalarColumn),
    /// Whether the value at each slot is an object, whose fields are the
    /// children of the node.
    Object {
        validity: BooleanBufferBuilder,
    },
    /// Whether the value at each slot is an array, and the end of its
    /// elements in the element node.
    List {
        validity: BooleanBufferBuilder,
        offsets: Vec<i32>,
    },
}

/// The columns of one node: its residual `value` and its `typed_value`.
#[derive(Debug)]
pub(super) struct NodeColumns {
    pub(super) value: BytesColumn,
    pub(super) typed: TypedColumns,
    /// Residual values that are not a JSON null.
    pub(super) residual_non_json_null: u64,
}

impl NodeColumns {
    pub(super) fn new(shape: &VirtualNodeShape) -> Self {
        let typed = match shape {
            VirtualNodeShape::Scalar(kind) => TypedColumns::Scalar(ScalarColumn::new(kind.clone())),
            VirtualNodeShape::Object => TypedColumns::Object {
                validity: BooleanBufferBuilder::new(0),
            },
            VirtualNodeShape::List => TypedColumns::List {
                validity: BooleanBufferBuilder::new(0),
                offsets: vec![0],
            },
        };
        Self {
            value: BytesColumn::new(),
            typed,
            residual_non_json_null: 0,
        }
    }

    pub(super) fn typed_non_null(&self) -> Option<u64> {
        match &self.typed {
            TypedColumns::Scalar(column) => Some(column.non_null()),
            _ => None,
        }
    }

    pub(super) fn typed_min_max(&self) -> Option<(Scalar, Scalar)> {
        match &self.typed {
            TypedColumns::Scalar(column) => column.min_max(),
            _ => None,
        }
    }
}

/// Emit one root-to-leaf projection at a time in physical schema order.
/// Removing siblings preserves all definition and repetition levels. Ancestor
/// nulls and list offsets are shared until the last descendant is written.
pub(super) fn drain_leaves(
    columns: &mut [NodeColumns],
    children: &[Vec<u32>],
    node: u32,
    field: &FieldRef,
    nulls: Option<NullBuffer>,
    emit: &mut dyn FnMut(FieldRef, ArrayRef) -> Result<()>,
) -> Result<()> {
    let DataType::Struct(fields) = field.data_type() else {
        return Err(invalid_schema("a node is not a struct"));
    };
    let (value, typed) = match fields.as_ref() {
        [value, typed] => (Some(value), typed),
        // The block has no residual value of the node.
        [typed] => (None, typed),
        _ => return Err(invalid_schema("a node must have a typed_value")),
    };
    let mut group = |child: FieldRef, array: ArrayRef| {
        let array = StructArray::try_new(vec![child].into(), vec![array], nulls.clone())?;
        let projected = field
            .as_ref()
            .clone()
            .with_data_type(array.data_type().clone());
        emit(Arc::new(projected), Arc::new(array))
    };
    let index = node as usize;
    if let Some(value) = value {
        group(value.clone(), columns[index].value.finish_binary()?)?;
    }
    match (&mut columns[index].typed, typed.data_type()) {
        (TypedColumns::Scalar(column), ty) => {
            let array = column.finish(ty)?;
            let field = if array.data_type() == ty {
                typed.clone()
            } else {
                Arc::new(
                    typed
                        .as_ref()
                        .clone()
                        .with_data_type(array.data_type().clone()),
                )
            };
            group(field, array)
        }
        (TypedColumns::Object { validity }, DataType::Struct(fields)) => {
            if fields.len() != children[index].len() {
                return Err(invalid_schema("object fields differ from the layout"));
            }
            let nulls = finish_nulls(validity);
            for (&child, field) in children[index].iter().zip(fields) {
                drain_leaves(
                    columns,
                    children,
                    child,
                    field,
                    None,
                    &mut |field, array| {
                        let object =
                            StructArray::try_new(vec![field].into(), vec![array], nulls.clone())?;
                        let projected = typed
                            .as_ref()
                            .clone()
                            .with_data_type(object.data_type().clone());
                        group(Arc::new(projected), Arc::new(object))
                    },
                )?;
            }
            Ok(())
        }
        (TypedColumns::List { validity, offsets }, DataType::List(element_field)) => {
            let &[element] = children[index].as_slice() else {
                return Err(invalid_schema("a list must have one element node"));
            };
            let nulls = finish_nulls(validity);
            let offsets = OffsetBuffer::new(ScalarBuffer::from(std::mem::take(offsets)));
            drain_leaves(
                columns,
                children,
                element,
                element_field,
                None,
                &mut |field, array| {
                    let list = ListArray::try_new(field, offsets.clone(), array, nulls.clone())?;
                    let projected = typed
                        .as_ref()
                        .clone()
                        .with_data_type(list.data_type().clone());
                    group(Arc::new(projected), Arc::new(list))
                },
            )
        }
        _ => Err(invalid_schema("a typed value differs from the layout")),
    }
}

/// `None` if every slot is valid.
pub(super) fn finish_nulls(validity: &mut BooleanBufferBuilder) -> Option<NullBuffer> {
    let nulls = NullBuffer::new(validity.finish());
    (nulls.null_count() > 0).then_some(nulls)
}

#[test]
fn dictionary_cardinality_ignores_missing_rows() {
    let mut strings = BytesColumn::new();
    let mut integers = ScalarColumn::new(VirtualTypedKind::Int64);
    for _ in 0..4096 {
        strings.push_null();
        integers.push_null();
    }
    assert!(!strings.high_cardinality());
    assert!(!integers.high_cardinality());
    for i in 0..1024_i64 {
        strings.push(&i.to_le_bytes());
        integers.push(TypedValue::Int64(i), &[], None).unwrap();
    }
    assert!(strings.high_cardinality());
    assert!(integers.high_cardinality());
    for _ in 0..4096 {
        strings.push(b"");
        integers.push(TypedValue::Int64(0), &[], None).unwrap();
    }
    assert!(!strings.high_cardinality());
    assert!(!integers.high_cardinality());
}

#[test]
fn scalar_min_max_guards_nan_precision_and_unsupported_kinds() {
    let mut f64_col = ScalarColumn::new(VirtualTypedKind::Float64);
    f64_col.push(TypedValue::Float64(1.0), &[], None).unwrap();
    f64_col.push(TypedValue::Float64(2.5), &[], None).unwrap();
    assert!(f64_col.min_max().is_some());
    f64_col
        .push(TypedValue::Float64(f64::NAN), &[], None)
        .unwrap();
    assert!(f64_col.min_max().is_none());

    let mut ntz = ScalarColumn::new(VirtualTypedKind::TimestampNtz);
    ntz.push(TypedValue::Int64(1_000_000), &[], None).unwrap();
    assert!(ntz.min_max().is_none());

    let mut dec = ScalarColumn::new(VirtualTypedKind::Decimal64 { scale: 2 });
    dec.push(TypedValue::Int64(100), &[], None).unwrap();
    assert!(dec.min_max().is_some());
    dec.push(TypedValue::Int64(i64::MAX), &[], None).unwrap();
    assert!(dec.min_max().is_none());
}

fn invalid_schema(message: &str) -> ErrorCode {
    ErrorCode::Internal(format!("Virtual column sidecar schema: {message}"))
}
