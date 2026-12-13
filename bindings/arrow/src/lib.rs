//! Typed, in-memory exchange between Apache Arrow and the local GoogleSQL evaluator.
//! This adapter copies values. There is no intermediate JSON or filesystem access.
use arrow_array::{
    Array, ArrayRef, BooleanArray, Decimal128Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use kumosql_eval::{
    datetime::check_timestamp, Database, EvalOptions, EvalResult, EvalType, Numeric, Table, Value,
};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    UnsupportedType,
    InvalidValue,
    InvalidShape,
    MissingName,
    Evaluation,
}

type Result<T> = std::result::Result<T, Error>;

fn mapping(data_type: &DataType) -> Result<EvalType> {
    Ok(match data_type {
        DataType::Int64 => EvalType::Int64,
        DataType::Boolean => EvalType::Bool,
        DataType::Utf8 => EvalType::String,
        DataType::Decimal128(38, 9) => EvalType::Numeric,
        DataType::Timestamp(TimeUnit::Microsecond, Some(tz)) if tz.as_ref() == "UTC" => {
            EvalType::Timestamp
        }
        _ => return Err(Error::UnsupportedType),
    })
}

fn timestamp(micros: i64) -> Result<i64> {
    check_timestamp(micros).map_err(|_| Error::InvalidValue)
}

fn cell(array: &dyn Array, row: usize, ty: &EvalType) -> Result<Value> {
    if array.is_null(row) {
        return Ok(Value::Null);
    }
    macro_rules! read {
        ($t:ty) => {
            array
                .as_any()
                .downcast_ref::<$t>()
                .ok_or(Error::InvalidShape)?
                .value(row)
        };
    }
    Ok(match ty {
        EvalType::Int64 => Value::Int64(read!(Int64Array)),
        EvalType::Bool => Value::Bool(read!(BooleanArray)),
        EvalType::String => Value::String(read!(StringArray).to_owned()),
        EvalType::Numeric => {
            Value::Numeric(Numeric::from_scaled(read!(Decimal128Array)).ok_or(Error::InvalidValue)?)
        }
        EvalType::Timestamp => Value::Timestamp(timestamp(read!(TimestampMicrosecondArray))?),
        _ => return Err(Error::UnsupportedType),
    })
}

/// Copy a typed batch into an evaluator table. Validate the schema even for zero rows.
pub fn to_table(batch: &RecordBatch) -> Result<Table> {
    if batch.num_columns() == 0 {
        return Err(Error::InvalidShape);
    }
    let mut columns = Vec::with_capacity(batch.num_columns());
    for field in batch.schema().fields() {
        if field.name().is_empty() {
            return Err(Error::MissingName);
        }
        columns.push((field.name().clone(), mapping(field.data_type())?));
    }
    let mut rows = Vec::with_capacity(batch.num_rows());
    for i in 0..batch.num_rows() {
        let row = batch
            .columns()
            .iter()
            .zip(&columns)
            .map(|(array, (_, ty))| cell(array.as_ref(), i, ty))
            .collect::<Result<_>>()?;
        rows.push(row);
    }
    Ok(Table::new(columns, rows))
}

fn column(rows: &[Vec<Value>], index: usize, ty: &EvalType) -> Result<ArrayRef> {
    macro_rules! values {
        ($pat:pat => $value:expr) => {
            rows.iter()
                .map(|row| match &row[index] {
                    Value::Null => Ok(None),
                    $pat => Ok(Some($value)),
                    _ => Err(Error::InvalidValue),
                })
                .collect::<Result<Vec<_>>>()?
        };
    }
    Ok(match ty {
        EvalType::Int64 => Arc::new(Int64Array::from(values!(Value::Int64(v)=>*v))),
        EvalType::Bool => Arc::new(BooleanArray::from(values!(Value::Bool(v)=>*v))),
        EvalType::String => {
            let strings = values!(Value::String(v)=>v.as_str());
            let size = strings
                .iter()
                .flatten()
                .try_fold(0usize, |a, s| a.checked_add(s.len()));
            if size.is_none_or(|n| n > i32::MAX as usize) {
                return Err(Error::InvalidValue);
            }
            Arc::new(StringArray::from(strings))
        }
        EvalType::Numeric => Arc::new(
            Decimal128Array::from(values!(Value::Numeric(v)=>v.scaled()))
                .with_precision_and_scale(38, 9)
                .map_err(|_| Error::InvalidValue)?,
        ),
        EvalType::Timestamp => Arc::new(
            TimestampMicrosecondArray::from(values!(Value::Timestamp(v)=>timestamp(*v)?))
                .with_timezone("UTC"),
        ),
        _ => return Err(Error::UnsupportedType),
    })
}

fn encode(columns: &[(String, EvalType)], rows: &[Vec<Value>]) -> Result<RecordBatch> {
    if columns.is_empty() || rows.iter().any(|row| row.len() != columns.len()) {
        return Err(Error::InvalidShape);
    }
    let mut fields = Vec::with_capacity(columns.len());
    let mut arrays = Vec::with_capacity(columns.len());
    for (index, (name, ty)) in columns.iter().enumerate() {
        if name.is_empty() {
            return Err(Error::MissingName);
        }
        let array = column(rows, index, ty)?;
        fields.push(Field::new(name, array.data_type().clone(), true));
        arrays.push(array);
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).map_err(|_| Error::InvalidShape)
}

pub fn from_table(table: &Table) -> Result<RecordBatch> {
    encode(&table.columns, &table.rows)
}

/// Export named query outputs. Inspect EvalResult directly for ordering and determinism.
pub fn from_result(result: &EvalResult) -> Result<RecordBatch> {
    let columns = result
        .columns
        .iter()
        .map(|(name, ty)| Ok((name.clone().ok_or(Error::MissingName)?, ty.clone())))
        .collect::<Result<Vec<_>>>()?;
    encode(&columns, &result.rows)
}

/// Evaluate a query against a single, explicitly supplied batch. No SQL is echoed in errors.
pub fn evaluate(
    name: &str,
    input: &RecordBatch,
    sql: &str,
    options: &EvalOptions,
) -> Result<RecordBatch> {
    if name.is_empty() {
        return Err(Error::MissingName);
    }
    let db = Database::with_tables([(name, to_table(input)?)]);
    let result = kumosql_eval::evaluate(sql, &db, options).map_err(|_| Error::Evaluation)?;
    from_result(&result)
}
