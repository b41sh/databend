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

use arrow_array::Array;
use arrow_array::ArrayRef;
use arrow_array::cast::AsArray;
use arrow_array::types::Date32Type;
use arrow_array::types::Decimal64Type;
use arrow_array::types::Decimal128Type;
use arrow_array::types::Int64Type;
use arrow_array::types::TimestampMicrosecondType;
use databend_common_column::bitmap::Bitmap;
use databend_common_column::types::timestamp_tz;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::Column;
use databend_common_expression::types::DataType;
use databend_common_expression::types::NumberColumn;
use databend_common_expression::types::NumberDataType;
use databend_common_expression::types::date::check_date;
use databend_common_expression::types::timestamp::check_timestamp;
use databend_storages_common_table_meta::meta::VirtualTypedKindV2;

/// Return the source column for `cast_to_target_type`. Only bypass Variant
/// when the conversion preserves its result, including errors and TRY_CAST.
/// The caller has ruled out residual values and list indexing.
pub(super) fn read_typed_scalar(
    kind: &VirtualTypedKindV2,
    array: &ArrayRef,
    target: &DataType,
) -> Result<Option<Column>> {
    use VirtualTypedKindV2 as Kind;

    let mismatch = || {
        ErrorCode::Internal(format!(
            "unexpected Arrow type {:?} for shredded scalar {kind:?}",
            array.data_type()
        ))
    };
    let source = match (kind, target) {
        (Kind::String, DataType::String) => DataType::String,
        (Kind::Binary, DataType::Binary) => DataType::Binary,
        (Kind::Boolean, DataType::Boolean | DataType::String) => DataType::Boolean,
        (Kind::Float64, DataType::Number(NumberDataType::Float64)) => target.clone(),
        // All three kinds use signed INT64 storage. The writer puts unsigned
        // values beyond i64::MAX in the residual, never in this array.
        (
            Kind::Integer | Kind::Int64 | Kind::UInt64,
            DataType::Number(NumberDataType::Int64 | NumberDataType::Float64) | DataType::String,
        ) => DataType::Number(NumberDataType::Int64),
        (Kind::Integer | Kind::Int64 | Kind::UInt64, DataType::Number(NumberDataType::UInt64)) => {
            let values = array
                .as_primitive_opt::<Int64Type>()
                .ok_or_else(mismatch)?
                .values();
            if !matches!(kind, Kind::UInt64) && values.iter().any(|v| *v < 0) {
                return Ok(None);
            }
            let column = Column::Number(NumberColumn::UInt64(values.inner().clone().into()));
            return Ok(Some(with_validity(column, array)));
        }
        // A precision or scale change can round or overflow. Keep the Variant
        // cast in charge of those cases, including out-of-range coefficients.
        (Kind::Decimal64 { scale }, DataType::Decimal(size))
            if size.scale() == *scale && size.precision() == 18 =>
        {
            if array
                .as_primitive_opt::<Decimal64Type>()
                .ok_or_else(mismatch)?
                .validate_decimal_precision(18)
                .is_err()
            {
                return Ok(None);
            }
            target.clone()
        }
        (Kind::Decimal128 { scale }, DataType::Decimal(size))
            if size.scale() == *scale && size.precision() == 38 =>
        {
            if array
                .as_primitive_opt::<Decimal128Type>()
                .ok_or_else(mismatch)?
                .validate_decimal_precision(38)
                .is_err()
            {
                return Ok(None);
            }
            target.clone()
        }
        (Kind::Date, DataType::Date) => {
            if array
                .as_primitive_opt::<Date32Type>()
                .ok_or_else(mismatch)?
                .values()
                .iter()
                .any(|v| check_date(i64::from(*v)).is_err())
            {
                return Ok(None);
            }
            DataType::Date
        }
        (Kind::Timestamp, DataType::Timestamp)
        | (Kind::TimestampTz { .. }, DataType::TimestampTz) => {
            let values = array
                .as_primitive_opt::<TimestampMicrosecondType>()
                .ok_or_else(mismatch)?
                .values();
            // The Variant cast clamps timestamps and checks TimestampTz bounds.
            if values.iter().any(|v| check_timestamp(*v).is_err()) {
                return Ok(None);
            }
            let column = match kind {
                Kind::TimestampTz { offset } => Column::TimestampTz(
                    values
                        .iter()
                        .map(|v| timestamp_tz::new(*v, *offset))
                        .collect(),
                ),
                _ => Column::Timestamp(values.inner().clone().into()),
            };
            return Ok(Some(with_validity(column, array)));
        }
        // In particular, do not bypass Variant conversion for a Variant target
        // or infer a SQL cast merely from the physical type of TimestampNtz.
        _ => return Ok(None),
    };
    Column::from_arrow_rs(array.clone(), &source.wrap_nullable()).map(Some)
}

fn with_validity(column: Column, array: &ArrayRef) -> Column {
    column.wrap_nullable(array.nulls().cloned().map(Bitmap::from_null_buffer))
}
