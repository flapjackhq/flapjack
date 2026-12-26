//! Integer-scaled reference predicates independent of column-bound conversion.
use super::*;
use crate::filter_parser::parse_filter;
use tantivy::collector::TopDocs;
use tantivy::columnar::ColumnType;
use tantivy::schema::TantivyDocument;

pub(super) fn check(
    records: &[&str],
    values: &[Option<i128>],
    cases: &[(String, Vec<usize>)],
    expected_column: ColumnType,
) {
    let tmp = tempfile::TempDir::new().unwrap();
    let engine_index = crate::index::Index::create_in_dir(tmp.path()).unwrap();
    let index = engine_index.inner();
    let schema = index.schema();
    let mut writer = index.writer_with_num_threads(1, 20_000_000).unwrap();
    for record in records {
        writer
            .add_document(TantivyDocument::parse_json(&schema, record).unwrap())
            .unwrap();
    }
    writer.commit().unwrap();
    let reader = index.reader().unwrap();
    let searcher = reader.searcher();
    let (_, column_type) = searcher.segment_readers()[0]
        .fast_fields()
        .u64_lenient_for_type(
            Some(&[ColumnType::I64, ColumnType::U64, ColumnType::F64]),
            "_json_filter.n",
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        column_type, expected_column,
        "fixture must exercise the physical column"
    );
    let compiler = FilterCompiler::new(schema);
    assert_eq!(records.len(), values.len());
    for (text, expected) in cases {
        let filter = parse_filter(text).unwrap();
        let query = compiler.compile_exact(&filter, None).unwrap();
        let mut actual: Vec<_> = searcher
            .search(query.as_ref(), &TopDocs::with_limit(100).order_by_score())
            .unwrap()
            .into_iter()
            .map(|(_, address)| address.doc_id as usize)
            .collect();
        actual.sort_unstable();
        assert_eq!(&actual, expected, "{text}, records={records:?}");
    }
}

fn intervals(values: &[Option<i128>]) -> Vec<(String, Vec<usize>)> {
    // Four units represent one. No floating arithmetic or production helpers.
    (-12i128..=12)
        .flat_map(|lo| (-6i128..=6).map(move |width| (lo, lo + width)))
        .map(|(lo, hi)| {
            let bound = |v: i128| format!("{:.2}", v as f64 / 4.0);
            let expected = values
                .iter()
                .enumerate()
                .filter_map(|(id, value)| value.is_some_and(|v| lo <= v && v <= hi).then_some(id))
                .collect();
            (format!("n:{} TO {}", bound(lo), bound(hi)), expected)
        })
        .collect()
}

#[test]
fn signed_integer_intervals_and_comparisons_follow_the_record_oracle() {
    let records = [
        r#"{"_json_filter":{"n":-3}}"#,
        r#"{"_json_filter":{"n":-1}}"#,
        r#"{"_json_filter":{"n":0}}"#,
        r#"{"_json_filter":{"n":1}}"#,
        r#"{"_json_filter":{"n":2}}"#,
        r#"{"_json_filter":{"n":3}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    let values = [
        Some(-12),
        Some(-4),
        Some(0),
        Some(4),
        Some(8),
        Some(12),
        None,
    ];
    let mut cases = vec![
        ("n:1.5 TO 2.5".into(), vec![4]),
        ("n>1.5".into(), vec![4, 5]),
        ("n<=-0.5".into(), vec![0, 1]),
        ("n!=1.5".into(), vec![0, 1, 2, 3, 4, 5, 6]),
        ("NOT n:1.5 TO 2.5".into(), vec![0, 1, 2, 3, 5, 6]),
        ("n:1.5 TO 2.5 AND n:2 TO 3".into(), vec![4]),
    ];
    cases.extend(intervals(&values));
    check(&records, &values, &cases, ColumnType::I64);
}

#[test]
fn unsigned_integer_intervals_never_open_negative_bounds() {
    let records = [
        r#"{"_json_filter":{"n":0}}"#,
        r#"{"_json_filter":{"n":1}}"#,
        r#"{"_json_filter":{"n":2}}"#,
        r#"{"_json_filter":{"n":3}}"#,
        r#"{"_json_filter":{"n":18446744073709551615}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    let values = [
        Some(0),
        Some(4),
        Some(8),
        Some(12),
        Some(73_786_976_294_838_206_460),
        None,
    ];
    let mut cases = vec![
        ("n:-2 TO -1".into(), vec![]),
        ("n<=-0.5".into(), vec![]),
        ("n!=1.5".into(), vec![0, 1, 2, 3, 4, 5]),
    ];
    cases.extend(intervals(&values));
    check(&records, &values, &cases, ColumnType::U64);
}

#[test]
fn integer_interval_text_keeps_large_endpoints_exact() {
    let records = [
        r#"{"_json_filter":{"n":1000000000000000100}}"#,
        r#"{"_json_filter":{"n":1000000000000000128}}"#,
        r#"{"_json_filter":{"n":9007199254740993}}"#,
        r#"{"_json_filter":{"n":18446744073709551615}}"#,
        r#"{"_json_filter":{"n":9223372036854775807}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    let values = [
        Some(4_000_000_000_000_000_400),
        Some(4_000_000_000_000_000_512),
        Some(36_028_797_018_963_972),
        Some(73_786_976_294_838_206_460),
        Some(36_893_488_147_419_103_228),
        None,
    ];
    check(
        &records,
        &values,
        &[
            (
                "n:1000000000000000100 TO 1000000000000000100".into(),
                vec![0],
            ),
            ("n:9007199254740993 TO 9007199254740993".into(), vec![2]),
            (
                "n:18446744073709551615 TO 18446744073709551615".into(),
                vec![3],
            ),
            ("n=18446744073709551615".into(), vec![3]),
            ("n>9223372036854775807".into(), vec![3]),
        ],
        ColumnType::U64,
    );
}

#[test]
fn decimal_and_mixed_intervals_follow_the_record_oracle() {
    for (mut records, mut values) in [
        (
            vec![
                r#"{"_json_filter":{"n":-1.5}}"#,
                r#"{"_json_filter":{"n":0.25}}"#,
                r#"{"_json_filter":{"n":1.5}}"#,
                r#"{"_json_filter":{"n":2.5}}"#,
                r#"{"_json_filter":{}}"#,
            ],
            vec![Some(-6), Some(1), Some(6), Some(10), None],
        ),
        (
            vec![
                r#"{"_json_filter":{"n":-1}}"#,
                r#"{"_json_filter":{"n":0.25}}"#,
                r#"{"_json_filter":{"n":1}}"#,
                r#"{"_json_filter":{"n":2.5}}"#,
                r#"{"_json_filter":{}}"#,
            ],
            vec![Some(-4), Some(1), Some(4), Some(10), None],
        ),
    ] {
        records.push(r#"{"_json_filter":{"n":9007199254740992.0}}"#);
        values.push(Some(36_028_797_018_963_968));
        let mut cases = intervals(&values);
        cases.push(("n=9007199254740993".into(), vec![]));
        check(&records, &values, &cases, ColumnType::F64);
    }
}

#[test]
fn comparisons_on_integer_columns_preserve_fractional_meaning() {
    let records = [
        r#"{"_json_filter":{"n":-2}}"#,
        r#"{"_json_filter":{"n":-1}}"#,
        r#"{"_json_filter":{"n":0}}"#,
        r#"{"_json_filter":{"n":1}}"#,
        r#"{"_json_filter":{"n":2}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    let values = [Some(-8), Some(-4), Some(0), Some(4), Some(8), None];
    check(
        &records,
        &values,
        &[
            ("n>1.5".into(), vec![4]),
            ("n<=-0.5".into(), vec![0, 1]),
            ("n!=1.5".into(), vec![0, 1, 2, 3, 4, 5]),
            ("n=1.5".into(), vec![]),
        ],
        ColumnType::I64,
    );
}

#[test]
fn decimal_column_compares_large_integer_bounds_without_rounding_them() {
    let records = [
        r#"{"_json_filter":{"n":0.25}}"#,
        r#"{"_json_filter":{"n":9007199254740992.0}}"#,
        r#"{"_json_filter":{"n":9007199254740994.0}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    check(
        &records,
        &[
            Some(1),
            Some(36_028_797_018_963_968),
            Some(36_028_797_018_963_976),
            None,
        ],
        &[
            ("n:9007199254740993 TO 9007199254740993".into(), vec![]),
            ("n>9007199254740993".into(), vec![2]),
            ("n<=9007199254740993".into(), vec![0, 1]),
            ("n!=9007199254740993".into(), vec![0, 1, 2, 3]),
        ],
        ColumnType::F64,
    );
}

#[test]
fn signed_integer_type_limits_and_outside_intervals_are_exact() {
    let records = [
        r#"{"_json_filter":{"n":-9223372036854775808}}"#,
        r#"{"_json_filter":{"n":0}}"#,
        r#"{"_json_filter":{"n":9223372036854775807}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    check(
        &records,
        &[
            Some(-36_893_488_147_419_103_232),
            Some(0),
            Some(36_893_488_147_419_103_228),
            None,
        ],
        &[
            (
                "n:-9223372036854775808 TO -9223372036854775808".into(),
                vec![0],
            ),
            (
                "n:9223372036854775807 TO 9223372036854775807".into(),
                vec![2],
            ),
            (
                "n:9223372036854775808 TO 18446744073709551615".into(),
                vec![],
            ),
            ("n:-1e100 TO -1e99".into(), vec![]),
            ("n:1e99 TO 1e100".into(), vec![]),
            ("n<-9223372036854775808".into(), vec![]),
            ("n>9223372036854775807".into(), vec![]),
        ],
        ColumnType::I64,
    );
}

#[test]
fn missing_numeric_field_keeps_main_comparison_and_not_semantics() {
    let records = [
        r#"{"_json_filter":{"n":-1}}"#,
        r#"{"_json_filter":{"n":2}}"#,
        r#"{"_json_filter":{}}"#,
    ];
    let cases = [
        ("n=2", vec![1]),
        ("n!=2", vec![0, 2]),
        ("n>2", vec![]),
        ("n>=2", vec![1]),
        ("n<2", vec![0]),
        ("n<=2", vec![0, 1]),
        ("n:2 TO 2", vec![1]),
    ];
    let mut paired = Vec::new();
    for (text, expected) in cases {
        let complement = (0..records.len())
            .filter(|id| !expected.contains(id))
            .collect();
        paired.push((text.to_owned(), expected));
        paired.push((format!("NOT ({text})"), complement));
    }
    check(
        &records,
        &[Some(-4), Some(8), None],
        &paired,
        ColumnType::I64,
    );
}
