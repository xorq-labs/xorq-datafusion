use arrow::array::{Array, ArrayRef, AsArray, MapArray, StructArray};
use arrow::buffer::{NullBuffer, OffsetBuffer};
use arrow::compute::{concat, take};
use arrow::datatypes::{DataType, UInt32Type};
use arrow::row::{RowConverter, SortField};
use datafusion::logical_expr::{ColumnarValue, Signature, Volatility};
use datafusion_common::{exec_err, plan_err, Result};
use datafusion_expr::{ScalarFunctionArgs, ScalarUDFImpl};
use std::collections::HashMap;
use std::sync::Arc;

/// `map_concat(map1, map2, ...)`: the union of the maps' keys. On a duplicate key the
/// rightmost map's value wins and the key keeps its first position; NULL if any
/// argument is NULL.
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
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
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

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let expected = arg_types.first().and_then(entry_types);
        match expected {
            Some(_) if arg_types.iter().all(|t| entry_types(t) == expected) => {
                Ok(arg_types[0].clone())
            }
            _ => plan_err!("map_concat expects maps of one key and value type, got {arg_types:?}"),
        }
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let maps: Vec<&MapArray> = arrays.iter().map(|a| a.as_map()).collect();
        let DataType::Map(entries_field, ordered) = arrays[0].data_type() else {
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
        let mut indices: Vec<u32> = Vec::new();
        let mut lengths: Vec<usize> = Vec::with_capacity(arrays[0].len());
        for row in 0..arrays[0].len() {
            let start = indices.len();
            if nulls.as_ref().is_none_or(|n| n.is_valid(row)) {
                let mut position = HashMap::new();
                for (map, base) in maps.iter().zip(&bases) {
                    let offsets = map.value_offsets();
                    for entry in offsets[row] as usize..offsets[row + 1] as usize {
                        let index = (base + entry) as u32;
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

        let indices = arrow::array::PrimitiveArray::<UInt32Type>::from(indices);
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
