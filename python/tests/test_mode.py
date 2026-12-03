import pyarrow as pa
import pytest

from xorq_datafusion import SessionConfig, SessionContext


def partitioned_ctx(column, *partitions):
    """One partition per argument, so the final aggregate merges partial states."""
    ctx = SessionContext(config=SessionConfig().with_target_partitions(4))
    ctx.register_record_batches(
        "l",
        [
            [pa.RecordBatch.from_arrays([pa.array(p, type=column)], names=["column2"])]
            for p in partitions
        ],
    )
    return ctx


def scalar(ctx, sql):
    (batch,) = ctx.sql(sql).collect()
    return batch.column(0)


@pytest.mark.parametrize(
    ("column", "partitions", "expected"),
    [
        # 3 wins only if the merge adds partial counts: 3 x3 in one
        # partition, 7 x1 in each of two others
        (pa.int64(), [[3, 3, 3, 7], [7, None], [1]], 3),
        # 2 and 5 tie at two occurrences each: the smallest wins
        (pa.int64(), [[5, 2], [5, 2, None]], 2),
        (pa.string(), [["b", "a"], ["b", None], ["c", "a", "b"]], "b"),
        (pa.string(), [["z", "y"], ["y", "z"]], "y"),
        (pa.float64(), [[1.5, 2.5], [2.5]], 2.5),
    ],
)
def test_mode_returns_most_frequent_value(column, partitions, expected):
    ctx = partitioned_ctx(column, *partitions)

    result = scalar(ctx, "select mode(column2) from l")

    assert result.type == column
    assert result.to_pylist() == [expected]


def test_mode_is_null_for_all_null_group():
    ctx = SessionContext(config=SessionConfig().with_target_partitions(4))
    ctx.register_record_batches(
        "l",
        [
            [
                pa.RecordBatch.from_pydict(
                    {"k": [1, 1, 2, 2], "v": pa.array([None, None, 4, 4], pa.int64())}
                )
            ],
            [
                pa.RecordBatch.from_pydict(
                    {"k": [1, 2], "v": pa.array([None, 9], pa.int64())}
                )
            ],
        ],
    )

    (batch,) = ctx.sql("select k, mode(v) from l group by k order by k").collect()

    assert batch.column(1).to_pylist() == [None, 4]


def test_mode_of_empty_input_is_null():
    ctx = partitioned_ctx(pa.int64(), [])

    assert scalar(ctx, "select mode(column2) from l").to_pylist() == [None]
