use arrow::array::{Array, ArrayRef, AsArray, MapArray, StructArray};
use arrow::buffer::{NullBuffer, OffsetBuffer};
use arrow::compute::{concat, take};
use arrow::datatypes::{DataType, Field, Fields, UInt64Type};
use arrow::row::{RowConverter, SortField};
use datafusion::logical_expr::{ColumnarValue, Signature, Volatility};
use datafusion_common::{exec_err, plan_datafusion_err, plan_err, Result};
use datafusion_expr::type_coercion::binary::type_union_resolution;
use datafusion_expr::{ScalarFunctionArgs, ScalarUDFImpl};
use std::collections::HashMap;
use std::sync::Arc;

/// `map_concat(map1, map2, ...)`: the union of the maps' keys. On a duplicate key the
/// rightmost map's value wins and the key keeps its first position; NULL if any
/// argument is NULL. Numeric (or string) key and value types are widened to a common
/// type; the result is always unsorted with nullable values.
#[derive(Debug, Hash, Eq, PartialEq)]
pub struct MapConcatFunc {
    signature: Signature,
}

impl Default for MapConcatFunc {
    fn default() -> Self {
        Self::new()
    }
}

impl MapConcatFunc {
    pub fn new() -> Self {
        Self {
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }
}

/// One type all of `types` widen to: the type itself when they agree, else the union of
/// numeric types or of string types. Other mixes do not coerce.
fn common_type<'a>(types: impl Iterator<Item = &'a DataType>) -> Option<DataType> {
    let types: Vec<DataType> = types.cloned().collect();
    if types.windows(2).all(|w| w[0] == w[1]) {
        return types.first().cloned();
    }
    let is_string =
        |t: &DataType| matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View);
    if types.iter().all(DataType::is_numeric) || types.iter().all(is_string) {
        type_union_resolution(&types)
    } else {
        None
    }
}

/// The entries field of the first map in `arg_types`, retyped to `key`/`value`, with a
/// nullable value so maps whose values may be NULL can be merged into it.
fn normalized_entries(arg_types: &[DataType], key: DataType, value: DataType) -> Arc<Field> {
    let names = arg_types.iter().find_map(|t| match t {
        DataType::Map(field, _) => match field.data_type() {
            DataType::Struct(fields) if fields.len() == 2 => Some((
                field.name().clone(),
                fields[0].name().clone(),
                fields[1].name().clone(),
            )),
            _ => None,
        },
        _ => None,
    });
    let (entries, key_name, value_name) = names.unwrap_or_else(|| {
        (
            "entries".to_string(),
            "key".to_string(),
            "value".to_string(),
        )
    });
    Arc::new(Field::new(
        entries,
        DataType::Struct(Fields::from(vec![
            Field::new(key_name, key, false),
            Field::new(value_name, value, true),
        ])),
        false,
    ))
}

fn entry_types(data_type: &DataType) -> Option<(&DataType, &DataType)> {
    match data_type {
        DataType::Map(field, _) => match field.data_type() {
            DataType::Struct(fields) if fields.len() == 2 => {
                Some((fields[0].data_type(), fields[1].data_type()))
            }
            _ => None,
        },
        _ => None,
    }
}

impl ScalarUDFImpl for MapConcatFunc {
    fn name(&self) -> &str {
        "map_concat"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        let mismatch = || {
            plan_datafusion_err!(
                "map_concat expects maps of one key and value type, got {arg_types:?}"
            )
        };
        let maps: Vec<(&DataType, &DataType)> = arg_types
            .iter()
            .filter(|t| !t.is_null())
            .map(entry_types)
            .collect::<Option<_>>()
            .ok_or_else(mismatch)?;
        if maps.is_empty() {
            return Err(mismatch());
        }
        let (Some(key), Some(value)) = (
            common_type(maps.iter().map(|(k, _)| *k)),
            common_type(maps.iter().map(|(_, v)| *v)),
        ) else {
            return Err(mismatch());
        };
        let entries = normalized_entries(arg_types, key, value);
        Ok(arg_types
            .iter()
            .map(|t| match t {
                // keep each map's own sortedness: arrow cannot cast between the two
                DataType::Map(_, ordered) => DataType::Map(Arc::clone(&entries), *ordered),
                _ => DataType::Map(Arc::clone(&entries), false),
            })
            .collect())
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let expected = arg_types.first().and_then(entry_types);
        match expected {
            Some((key, value)) if arg_types.iter().all(|t| entry_types(t) == expected) => {
                // the merged keys are not sorted, whatever the inputs declared
                Ok(DataType::Map(
                    normalized_entries(arg_types, key.clone(), value.clone()),
                    false,
                ))
            }
            _ => plan_err!("map_concat expects maps of one key and value type, got {arg_types:?}"),
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let maps: Vec<&MapArray> = arrays.iter().map(|a| a.as_map()).collect();
        let DataType::Map(entries_field, ordered) = args.return_field.data_type() else {
            return exec_err!("map_concat expects maps");
        };

        let concat_all = |f: fn(&MapArray) -> &ArrayRef| -> Result<ArrayRef> {
            let parts: Vec<&dyn Array> = maps.iter().map(|m| f(m).as_ref()).collect();
            Ok(concat(&parts)?)
        };
        let keys = concat_all(MapArray::keys)?;
        let values = concat_all(MapArray::values)?;
        let key_rows = RowConverter::new(vec![SortField::new(keys.data_type().clone())])?
            .convert_columns(&[Arc::clone(&keys)])?;
        let bases: Vec<usize> = maps
            .iter()
            .scan(0, |base, m| {
                let start = *base;
                *base += m.keys().len();
                Some(start)
            })
            .collect();

        let nulls = NullBuffer::union_many(maps.iter().map(|m| m.nulls()));
        let mut indices: Vec<u64> = Vec::new();
        let mut lengths: Vec<usize> = Vec::with_capacity(arrays[0].len());
        for row in 0..arrays[0].len() {
            let start = indices.len();
            if nulls.as_ref().is_none_or(|n| n.is_valid(row)) {
                let mut position = HashMap::new();
                for (map, base) in maps.iter().zip(&bases) {
                    let offsets = map.value_offsets();
                    for entry in offsets[row] as usize..offsets[row + 1] as usize {
                        let index = (base + entry) as u64;
                        match position.get(&key_rows.row(index as usize)) {
                            Some(&at) => indices[at] = index,
                            None => {
                                position.insert(key_rows.row(index as usize), indices.len());
                                indices.push(index);
                            }
                        }
                    }
                }
            }
            lengths.push(indices.len() - start);
        }

        if indices.len() > i32::MAX as usize {
            return exec_err!("map_concat result has more entries than a map array can hold");
        }
        let indices = arrow::array::PrimitiveArray::<UInt64Type>::from(indices);
        let DataType::Struct(entry_fields) = entries_field.data_type() else {
            return exec_err!("map_concat expects map entries to be a struct");
        };
        let entries = StructArray::try_new(
            entry_fields.clone(),
            vec![take(&keys, &indices, None)?, take(&values, &indices, None)?],
            None,
        )?;
        Ok(ColumnarValue::Array(Arc::new(MapArray::try_new(
            Arc::clone(entries_field),
            OffsetBuffer::from_lengths(lengths),
            entries,
            nulls,
            *ordered,
        )?)))
    }
}
