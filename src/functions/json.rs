//! JSON scalar functions over JSON text: `json_get*(json, path...)`.
//!
//! Each path element is an object key (string) or an array index (integer).
//! A missing path, invalid JSON or a value of the wrong JSON type gives NULL.
//! `json_get` returns a string unquoted, JSON null as NULL and any other value
//! as JSON text; `json_get_json` always returns JSON text.
//! Names follow the `datafusion-functions-json` crate.

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, Float64Array, Int64Array, ListBuilder, MapBuilder,
    MapFieldNames, StringArray, StringBuilder,
};
use arrow::compute::{can_cast_types, cast};
use arrow::datatypes::{DataType, Int64Type};
use datafusion::logical_expr::{ColumnarValue, ScalarUDF, Signature, Volatility};
use datafusion_common::{plan_err, Result, ScalarValue};
use datafusion_expr::{ScalarFunctionArgs, ScalarUDFImpl};
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Hash, Eq, PartialEq, Clone, Copy)]
enum Kind {
    Text,
    Json,
    Str,
    Int,
    Float,
    Bool,
    Array,
    Map,
}

#[derive(Debug, Hash, Eq, PartialEq)]
struct JsonGetFunc {
    name: &'static str,
    kind: Kind,
    signature: Signature,
}

pub fn json_functions() -> Vec<ScalarUDF> {
    [
        ("json_get", Kind::Text),
        ("json_get_json", Kind::Json),
        ("json_get_str", Kind::Str),
        ("json_get_int", Kind::Int),
        ("json_get_float", Kind::Float),
        ("json_get_bool", Kind::Bool),
        ("json_get_array", Kind::Array),
        ("json_get_map", Kind::Map),
    ]
    .into_iter()
    .map(|(name, kind)| {
        ScalarUDF::from(JsonGetFunc {
            name,
            kind,
            signature: Signature::variadic_any(Volatility::Immutable),
        })
    })
    .collect()
}

fn map_builder() -> MapBuilder<StringBuilder, StringBuilder> {
    let names = MapFieldNames {
        entry: "entries".into(),
        key: "key".into(),
        value: "value".into(),
    };
    MapBuilder::new(Some(names), StringBuilder::new(), StringBuilder::new())
}

fn walk<'a>(value: &'a mut Value, path: &[ArrayRef], row: usize) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |value, step| {
        step.is_valid(row).then_some(())?;
        match step.data_type() {
            DataType::Int64 => usize::try_from(step.as_primitive::<Int64Type>().value(row))
                .ok()
                .and_then(|index| value.get_mut(index)),
            _ => value.get_mut(step.as_string::<i32>().value(row)),
        }
    })
}

impl Kind {
    fn data_type(self) -> DataType {
        match self {
            Kind::Text | Kind::Json | Kind::Str => DataType::Utf8,
            Kind::Int => DataType::Int64,
            Kind::Float => DataType::Float64,
            Kind::Bool => DataType::Boolean,
            Kind::Array => ListBuilder::new(StringBuilder::new())
                .finish()
                .data_type()
                .clone(),
            Kind::Map => map_builder().finish().data_type().clone(),
        }
    }

    fn build(self, values: Vec<Option<Value>>) -> Result<ArrayRef> {
        let values = values.into_iter();
        Ok(match self {
            Kind::Text => Arc::new(
                values
                    .map(|v| match v? {
                        Value::Null => None,
                        Value::String(s) => Some(s),
                        v => Some(v.to_string()),
                    })
                    .collect::<StringArray>(),
            ),
            Kind::Json => Arc::new(
                values
                    .map(|v| v.map(|v| v.to_string()))
                    .collect::<StringArray>(),
            ),
            Kind::Str => Arc::new(
                values
                    .map(|v| match v {
                        Some(Value::String(s)) => Some(s),
                        _ => None,
                    })
                    .collect::<StringArray>(),
            ),
            Kind::Int => Arc::new(values.map(|v| v?.as_i64()).collect::<Int64Array>()),
            Kind::Float => Arc::new(values.map(|v| v?.as_f64()).collect::<Float64Array>()),
            Kind::Bool => Arc::new(values.map(|v| v?.as_bool()).collect::<BooleanArray>()),
            Kind::Array => {
                let mut builder = ListBuilder::new(StringBuilder::new());
                values.for_each(|v| match v {
                    Some(Value::Array(items)) => {
                        builder.append_value(items.iter().map(|item| Some(item.to_string())))
                    }
                    _ => builder.append_null(),
                });
                Arc::new(builder.finish())
            }
            Kind::Map => {
                let mut builder = map_builder();
                for v in values {
                    let object = match v {
                        Some(Value::Object(object)) => Some(object),
                        _ => None,
                    };
                    object.iter().flatten().for_each(|(key, value)| {
                        builder.keys().append_value(key);
                        builder.values().append_value(value.to_string());
                    });
                    builder.append(object.is_some())?;
                }
                Arc::new(builder.finish())
            }
        })
    }
}

impl ScalarUDFImpl for JsonGetFunc {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        match arg_types {
            [] => plan_err!(
                "{} takes a JSON string and zero or more path elements",
                self.name
            ),
            [json, path @ ..] => {
                if !can_cast_types(json, &DataType::Utf8) {
                    return plan_err!("{} cannot read JSON from {json}", self.name);
                }
                match path
                    .iter()
                    .find(|step| !step.is_integer() && !can_cast_types(step, &DataType::Utf8))
                {
                    Some(step) => plan_err!(
                        "{} path elements must be strings or integers, got {step}",
                        self.name
                    ),
                    None => Ok(self.kind.data_type()),
                }
            }
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let all_scalar = args
            .args
            .iter()
            .all(|arg| matches!(arg, ColumnarValue::Scalar(_)));
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let json = cast(&arrays[0], &DataType::Utf8)?;
        let json = json.as_string::<i32>();
        let path = arrays[1..]
            .iter()
            .map(|step| match step.data_type().is_integer() {
                true => cast(step, &DataType::Int64),
                false => cast(step, &DataType::Utf8),
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let values = (0..json.len())
            .map(|row| {
                json.is_valid(row)
                    .then(|| serde_json::from_str::<Value>(json.value(row)).ok())
                    .flatten()
                    .and_then(|mut parsed| walk(&mut parsed, &path, row).map(Value::take))
            })
            .collect();
        let result = self.kind.build(values)?;
        match all_scalar {
            true => Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
                &result, 0,
            )?)),
            false => Ok(ColumnarValue::Array(result)),
        }
    }
}
