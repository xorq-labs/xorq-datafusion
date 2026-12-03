import pyarrow as pa
import pytest


def single_value(ctx, query):
    table = ctx.sql(query).to_arrow_table()
    assert table.num_rows == 1
    return table.schema.field(0).type, table.column(0).to_pylist()[0]


def test_json_get_issue_snippet(ctx):
    assert single_value(ctx, """select json_get('{"a":1}', 'a')""") == (
        pa.string(),
        "1",
    )


@pytest.mark.parametrize(
    ("query", "expected_type", "expected"),
    [
        pytest.param(
            """select json_get_json('{"a": {"b": [1, "x"]}}', 'a', 'b')""",
            pa.string(),
            '[1,"x"]',
            id="get_json-path",
        ),
        pytest.param(
            """select json_get('[10, 20, 30]', 1)""",
            pa.string(),
            "20",
            id="get-index",
        ),
        pytest.param(
            """select json_get('{"a":1}', 'missing')""",
            pa.string(),
            None,
            id="get-missing",
        ),
        pytest.param(
            "select json_get('not json', 'a')", pa.string(), None, id="get-invalid"
        ),
        pytest.param(
            """select json_get('{"a": "x"}', 'a')""",
            pa.string(),
            "x",
            id="get-string-unquoted",
        ),
        pytest.param(
            """select json_get('{"a": null}', 'a')""",
            pa.string(),
            None,
            id="get-json-null",
        ),
        pytest.param(
            """select json_get_json('{"a": null}', 'a')""",
            pa.string(),
            "null",
            id="get_json-json-null",
        ),
        pytest.param("""select json_get_str('"hi"')""", pa.string(), "hi", id="str"),
        pytest.param("select json_get_str('1')", pa.string(), None, id="str-mismatch"),
        pytest.param("select json_get_int('42')", pa.int64(), 42, id="int"),
        pytest.param("select json_get_int('4.5')", pa.int64(), None, id="int-float"),
        pytest.param(
            """select json_get_int('"42"')""", pa.int64(), None, id="int-mismatch"
        ),
        pytest.param("select json_get_float('4.5')", pa.float64(), 4.5, id="float"),
        pytest.param("select json_get_float('4')", pa.float64(), 4.0, id="float-int"),
        pytest.param(
            "select json_get_float('true')", pa.float64(), None, id="float-mismatch"
        ),
        pytest.param("select json_get_bool('true')", pa.bool_(), True, id="bool"),
        pytest.param("select json_get_bool('1')", pa.bool_(), None, id="bool-mismatch"),
        pytest.param(
            """select json_get_array('[1, "a", {"b": null}]')""",
            pa.list_(pa.string()),
            ["1", '"a"', '{"b":null}'],
            id="array",
        ),
        pytest.param(
            """select json_get_array('{"a": 1}')""",
            pa.list_(pa.string()),
            None,
            id="array-mismatch",
        ),
        pytest.param(
            """select json_get_map('{"b": [true], "a": 1}')""",
            pa.map_(pa.string(), pa.string()),
            [("b", "[true]"), ("a", "1")],
            id="map",
        ),
        pytest.param(
            "select json_get_map('[1]')",
            pa.map_(pa.string(), pa.string()),
            None,
            id="map-mismatch",
        ),
    ],
)
def test_json_functions(ctx, query, expected_type, expected):
    assert single_value(ctx, query) == (expected_type, expected)


def test_json_get_over_columns(ctx):
    ctx.register_record_batches(
        "t",
        [
            [
                pa.record_batch(
                    {
                        "j": pa.array(
                            ['{"k": 1}', '{"k": "x"}', None], pa.string_view()
                        ),
                        "key": ["k", "k", "k"],
                    }
                )
            ]
        ],
    )
    result = ctx.sql("select json_get_int(j, key) as v from t").to_arrow_table()
    assert result.column("v").to_pylist() == [1, None, None]


def test_json_get_rejects_unusable_path_element_at_plan_time(ctx):
    with pytest.raises(Exception, match="path elements must be strings or integers"):
        ctx.sql("""select json_get('{"a":1}', named_struct('x', 1))""")
