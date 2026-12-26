//! Decimal text is compared with records by an independent integer loop.
use super::*;
use crate::filter_parser::parse_filter;
use tantivy::collector::TopDocs;
use tantivy::columnar::ColumnType;
use tantivy::schema::TantivyDocument;

// Exact mathematical floor and ceiling, supplied independently of parsing.
const TOKENS: &[(&str, i128, i128)] = &[
    ("9007199254740993.0", 9007199254740993, 9007199254740993),
    ("9007199254740993e0", 9007199254740993, 9007199254740993),
    ("4503599627370495.9", 4503599627370495, 4503599627370496),
    ("-4503599627370495.5", -4503599627370496, -4503599627370495),
    ("0.1e1", 1, 1),
    ("1e-400", 0, 1),
    ("1e300", i128::MAX, i128::MAX),
    (
        "18446744073709551615.0",
        18446744073709551615,
        18446744073709551615,
    ),
    ("1e999999999", i128::MAX, i128::MAX),
];

fn matches(value: Option<i128>, op: &str, floor: i128, ceil: i128) -> bool {
    if op == "!=" {
        return !matches(value, "=", floor, ceil);
    }
    value.is_some_and(|value| match op {
        "=" => floor == ceil && value == floor,
        ">" => value > floor,
        ">=" => value >= ceil,
        "<" => value < ceil,
        _ => value <= floor,
    })
}

fn rows(values: &[Option<i128>]) -> Vec<(String, Vec<usize>)> {
    let mut rows = Vec::new();
    for &(text, floor, ceil) in TOKENS {
        for op in ["=", "!=", ">", ">=", "<", "<="] {
            let expected: Vec<_> = values
                .iter()
                .enumerate()
                .filter_map(|(id, value)| matches(*value, op, floor, ceil).then_some(id))
                .collect();
            rows.push((format!("n{op}{text}"), expected.clone()));
            rows.push((
                format!("NOT (n{op}{text})"),
                (0..values.len())
                    .filter(|id| !expected.contains(id))
                    .collect(),
            ));
        }
        for (text, expected) in [
            (
                format!("n:{text} TO {text}"),
                values
                    .iter()
                    .enumerate()
                    .filter_map(|(id, value)| matches(*value, "=", floor, ceil).then_some(id))
                    .collect(),
            ),
            (
                format!("n:{text} TO 18446744073709551615"),
                values
                    .iter()
                    .enumerate()
                    .filter_map(|(id, value)| matches(*value, ">=", floor, ceil).then_some(id))
                    .collect(),
            ),
            (
                format!("n:-9223372036854775808 TO {text}"),
                values
                    .iter()
                    .enumerate()
                    .filter_map(|(id, value)| matches(*value, "<=", floor, ceil).then_some(id))
                    .collect(),
            ),
        ] {
            rows.push((text, expected));
        }
    }
    rows
}

#[test]
fn decimal_tokens_on_integer_columns_follow_the_digit_oracle() {
    for (numbers, kind) in [
        (
            vec![
                -9223372036854775808i128,
                -4503599627370496,
                -4503599627370495,
                0,
                1,
                4503599627370495,
                4503599627370496,
                9007199254740992,
                9007199254740993,
                9007199254740994,
                9223372036854775807,
            ],
            ColumnType::I64,
        ),
        (
            vec![
                0,
                1,
                4503599627370495,
                4503599627370496,
                9007199254740992,
                9007199254740993,
                9007199254740994,
                18446744073709551614,
                18446744073709551615,
            ],
            ColumnType::U64,
        ),
    ] {
        let mut records: Vec<_> = numbers
            .iter()
            .map(|n| format!(r#"{{"_json_filter":{{"n":{n}}}}}"#))
            .collect();
        records.push(r#"{"_json_filter":{}}"#.into());
        let mut values: Vec<_> = numbers.into_iter().map(Some).collect();
        values.push(None);
        super::numeric_bounds_tests::check(
            &records.iter().map(String::as_str).collect::<Vec<_>>(),
            &values,
            &rows(&values),
            kind,
        );
    }
}

#[test]
fn heterogeneous_segments_select_numeric_bounds_independently() {
    let tmp = tempfile::TempDir::new().unwrap();
    let engine = crate::index::Index::create_in_dir(tmp.path()).unwrap();
    let index = engine.inner();
    let schema = index.schema();
    let mut writer = index.writer_with_num_threads(1, 20_000_000).unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    for numbers in [
        vec!["-1", "0", "9007199254740993"],
        vec!["0", "9007199254740993", "18446744073709551615"],
        vec!["0.25", "9007199254740992.0", "4503599627370496.0"],
    ] {
        for number in numbers {
            writer
                .add_document(
                    TantivyDocument::parse_json(
                        &schema,
                        &format!(r#"{{"_json_filter":{{"n":{number}}}}}"#),
                    )
                    .unwrap(),
                )
                .unwrap();
        }
        writer.commit().unwrap();
    }
    let reader = index.reader().unwrap();
    let searcher = reader.searcher();
    assert_eq!(searcher.segment_readers().len(), 3);
    let kinds: Vec<_> = searcher
        .segment_readers()
        .iter()
        .map(|segment| {
            segment
                .fast_fields()
                .u64_lenient_for_type(
                    Some(&[ColumnType::I64, ColumnType::U64, ColumnType::F64]),
                    "_json_filter.n",
                )
                .unwrap()
                .unwrap()
                .1
        })
        .collect();
    for kind in [ColumnType::I64, ColumnType::U64, ColumnType::F64] {
        assert_eq!(kinds.iter().filter(|&&actual| actual == kind).count(), 1);
    }
    let compiler = FilterCompiler::new(schema);
    for &(text, floor, ceil) in TOKENS {
        for op in ["=", "!=", ">", ">=", "<", "<="] {
            let query = compiler
                .compile_exact(&parse_filter(&format!("n{op}{text}")).unwrap(), None)
                .unwrap();
            let actual = searcher
                .search(query.as_ref(), &TopDocs::with_limit(20).order_by_score())
                .unwrap();
            for (segment, kind) in kinds.iter().enumerate() {
                let mut seen: Vec<_> = actual
                    .iter()
                    .filter_map(|(_, addr)| {
                        (addr.segment_ord as usize == segment).then_some(addr.doc_id as usize)
                    })
                    .collect();
                seen.sort_unstable();
                let expected = segment_expected(*kind, op, text, floor, ceil);
                assert_eq!(seen, expected, "{kind:?}, n{op}{text}");
            }
        }
    }
}

fn segment_expected(kind: ColumnType, op: &str, text: &str, floor: i128, ceil: i128) -> Vec<usize> {
    if kind == ColumnType::F64 {
        let bound: f64 = text.parse().unwrap();
        return [0.25, 9007199254740992.0, 4503599627370496.0]
            .iter()
            .enumerate()
            .filter_map(|(id, value)| {
                let yes = match op {
                    "=" => *value == bound,
                    "!=" => *value != bound,
                    ">" => *value > bound,
                    ">=" => *value >= bound,
                    "<" => *value < bound,
                    _ => *value <= bound,
                };
                yes.then_some(id)
            })
            .collect();
    }
    let numbers = if kind == ColumnType::I64 {
        [-1, 0, 9007199254740993]
    } else {
        [0, 9007199254740993, 18446744073709551615]
    };
    numbers
        .into_iter()
        .enumerate()
        .filter_map(|(id, number)| matches(Some(number), op, floor, ceil).then_some(id))
        .collect()
}
