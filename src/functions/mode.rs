use arrow::array::{Array, ArrayRef, AsArray};
use arrow::datatypes::{DataType, Field, FieldRef, Int64Type};
use datafusion::logical_expr::{Accumulator, Signature, Volatility};
use datafusion_common::{DataFusionError, Result, ScalarValue};
use datafusion_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion_expr::utils::format_state_name;
use datafusion_expr::AggregateUDFImpl;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::mem::size_of_val;
use std::sync::Arc;

/// `mode(x)`: the most frequent non-NULL value of `x`, the smallest one on a
/// tie, NULL when there is none.
#[derive(Debug, Hash, Eq, PartialEq)]
pub struct ModeFunc {
    signature: Signature,
}

impl Default for ModeFunc {
    fn default() -> Self {
        ModeFunc::new()
    }
}

impl ModeFunc {
    pub fn new() -> Self {
        Self {
            signature: Signature::any(1, Volatility::Immutable),
        }
    }
}

impl AggregateUDFImpl for ModeFunc {
    fn name(&self) -> &str {
        "mode"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        Ok(arg_types[0].clone())
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let list = |suffix, data_type: &DataType| {
            Arc::new(Field::new_list(
                format_state_name(args.name, suffix),
                Field::new_list_field(data_type.clone(), true),
                true,
            ))
        };
        Ok(vec![
            list("values", args.input_fields[0].data_type()),
            list("counts", &DataType::Int64),
        ])
    }

    fn accumulator(&self, acc_args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        Ok(Box::new(ModeAccumulator {
            data_type: acc_args.return_field.data_type().clone(),
            counts: HashMap::new(),
        }))
    }
}

#[derive(Debug)]
struct ModeAccumulator {
    data_type: DataType,
    counts: HashMap<ScalarValue, i64>,
}

impl ModeAccumulator {
    /// Adds `counts[i]` occurrences of each non-NULL `values[i]`; a count left
    /// at zero or below drops the value.
    fn add(&mut self, values: &ArrayRef, counts: impl Iterator<Item = i64>) -> Result<()> {
        // logical nulls, so a valid dictionary key pointing at a NULL value
        // (or a NULL run) counts as NULL too
        let nulls = values.logical_nulls();
        (0..values.len())
            .zip(counts)
            .filter(|(i, _)| nulls.as_ref().is_none_or(|nulls| nulls.is_valid(*i)))
            .try_for_each(|(i, n)| {
                *self
                    .counts
                    .entry(ScalarValue::try_from_array(values, i)?)
                    .or_default() += n;
                Ok::<_, DataFusionError>(())
            })?;
        self.counts.retain(|_, n| *n > 0);
        Ok(())
    }
}

impl Accumulator for ModeAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        self.add(&values[0], std::iter::repeat(1))
    }

    fn retract_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        self.add(&values[0], std::iter::repeat(-1))
    }

    fn supports_retract_batch(&self) -> bool {
        true
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        states[0]
            .as_list::<i32>()
            .iter()
            .zip(states[1].as_list::<i32>().iter())
            .filter_map(|pair| match pair {
                (Some(values), Some(counts)) => Some((values, counts)),
                _ => None,
            })
            .try_for_each(|(values, counts)| {
                self.add(
                    &values,
                    counts.as_primitive::<Int64Type>().values().iter().copied(),
                )
            })
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let (values, counts): (Vec<_>, Vec<_>) = self
            .counts
            .iter()
            .map(|(value, n)| (value.clone(), ScalarValue::Int64(Some(*n))))
            .unzip();
        Ok(vec![
            ScalarValue::List(ScalarValue::new_list(&values, &self.data_type, true)),
            ScalarValue::List(ScalarValue::new_list(&counts, &DataType::Int64, true)),
        ])
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        self.counts
            .iter()
            .max_by(|(a, m), (b, n)| {
                m.cmp(n)
                    .then_with(|| b.partial_cmp(a).unwrap_or(Ordering::Equal))
            })
            .map_or_else(
                || ScalarValue::try_from(&self.data_type),
                |(value, _)| Ok(value.clone()),
            )
    }

    fn size(&self) -> usize {
        size_of_val(self)
            + self
                .counts
                .keys()
                .map(|value| value.size() + size_of::<i64>())
                .sum::<usize>()
    }
}
