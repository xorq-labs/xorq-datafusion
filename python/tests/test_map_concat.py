import pyarrow as pa
import pytest


def query(ctx, sql):
    return pa.Table.from_batches(ctx.sql(sql).collect())


def first(ctx, sql):
    return query(ctx, sql).column(0).to_pylist()[0]


def test_issue_snippet(ctx):
    assert first(ctx, "select map_concat(map(['a'],[1]), map(['b'],[2]))") == [
        ("a", 1),
        ("b", 2),
    ]


def test_rightmost_map_wins_on_duplicate_key(ctx):
    assert first(
        ctx, "select map_concat(map(['a','b'],[1,2]), map(['b','c'],[20,30]))"
    ) == [("a", 1), ("b", 20), ("c", 30)]


def test_three_maps(ctx):
    assert first(
        ctx,
        "select map_concat(map(['a'],[1]), map(['a','b'],[2,3]), map(['b'],[4]))",
    ) == [("a", 2), ("b", 4)]


def test_null_argument_gives_null(ctx):
    ctx.sql(
        "create table t as values (map(['a'],[1]), map(['b'],[2])), (map(['a'],[1]), null)"
    ).collect()
    assert query(ctx, "select map_concat(column1, column2) from t").column(
        0
    ).to_pylist() == [[("a", 1), ("b", 2)], None]


def test_columns_over_several_rows(ctx):
    ctx.register_record_batches(
        "m",
        [
            [
                pa.record_batch(
                    {
                        "x": pa.array(
                            [[("a", 1)], [("a", 1), ("b", 2)], []],
                            pa.map_(pa.string(), pa.int64()),
                        ),
                        "y": pa.array(
                            [[("b", 2)], [("b", 3)], [("c", 4)]],
                            pa.map_(pa.string(), pa.int64()),
                        ),
                    }
                )
            ]
        ],
    )
    result = query(ctx, "select map_concat(x, y) as z from m").column(0)
    assert result.type == pa.map_(pa.string(), pa.int64())
    assert result.to_pylist() == [
        [("a", 1), ("b", 2)],
        [("a", 1), ("b", 3)],
        [("c", 4)],
    ]


def test_mismatched_map_types_raise(ctx):
    with pytest.raises(
        Exception, match="map_concat expects maps of one key and value type"
    ):
        ctx.sql("select map_concat(map(['a'],[1]), map(['b'],['x']))").collect()


def test_null_literal_gives_null(ctx):
    assert first(ctx, "select map_concat(map(['a'],[1]), null)") is None


def test_numeric_value_types_widen(ctx):
    assert first(
        ctx, "select map_concat(map(['a'],[1]), map(['b'],[arrow_cast(2, 'Int32')]))"
    ) == [("a", 1), ("b", 2)]


def test_sorted_inputs_give_unsorted_result(ctx):
    sorted_map = pa.map_(pa.string(), pa.int64(), keys_sorted=True)
    ctx.register_record_batches(
        "s",
        [
            [
                pa.record_batch(
                    {
                        "x": pa.array([[("b", 1)]], sorted_map),
                        "y": pa.array([[("a", 2)]], sorted_map),
                    }
                )
            ]
        ],
    )
    result = query(ctx, "select map_concat(x, y) from s").column(0)
    assert not result.type.keys_sorted
    assert result.to_pylist() == [[("b", 1), ("a", 2)]]


def test_null_values_merge_into_non_nullable_first_map(ctx):
    ctx.register_record_batches(
        "n",
        [
            [
                pa.record_batch(
                    {
                        "x": pa.array(
                            [[("a", 1)]],
                            pa.map_(
                                pa.string(),
                                pa.field("value", pa.int64(), nullable=False),
                            ),
                        ),
                        "y": pa.array(
                            [[("b", None)]], pa.map_(pa.string(), pa.int64())
                        ),
                    }
                )
            ]
        ],
    )
    assert query(ctx, "select map_concat(x, y) from n").column(0).to_pylist() == [
        [("a", 1), ("b", None)]
    ]
