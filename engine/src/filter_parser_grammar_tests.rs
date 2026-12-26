//! Grammar contract of `parse_filter`: every form accepted before dotted names and
//! unquoted `-`/`.` values were allowed keeps its predicate, the new forms parse,
//! and the named limits keep refusing.
use super::*;

fn eq(field: &str, value: &str) -> Filter {
    Filter::Equals {
        field: field.into(),
        value: FieldValue::Text(value.into()),
    }
}

fn range(field: &str, min: f64, max: f64) -> Filter {
    // Existing grammar rows spell whole bounds as integers.
    let number = |v: f64| {
        if v.fract() == 0.0 {
            NumericValue::I64(v as i64)
        } else {
            v.to_string().parse().unwrap()
        }
    };
    Filter::NumericInterval {
        field: field.into(),
        min: number(min),
        max: number(max),
    }
}

fn not(inner: Filter) -> Filter {
    Filter::Not(Box::new(inner))
}

fn int(value: i64) -> FieldValue {
    FieldValue::Integer(value)
}

/// Each string here parsed before this grammar change; the predicate must not move; interval bounds now retain their lexical type.
#[test]
fn forms_valid_before_keep_their_exact_tree() {
    let cases: Vec<(&str, Filter)> = vec![
        ("a:b", eq("a", "b")),
        ("a : b", eq("a", "b")),
        ("a:b_c", eq("a", "b_c")),
        ("a:café", eq("a", "café")),
        ("catégorie:x", eq("catégorie", "x")),
        ("a:10", eq("a", "10")),
        ("a:1e5", eq("a", "1e5")),
        ("a:true", eq("a", "true")),
        ("a:TO", eq("a", "TO")),
        ("a:ORANGE", eq("a", "ORANGE")),
        ("NOTa:b", eq("NOTa", "b")),
        ("_tags:x", eq("_tags", "x")),
        (r#"a:"b c""#, eq("a", "b c")),
        (r#"a:"b:c""#, eq("a", "b:c")),
        (r#"a:"x (y) AND z""#, eq("a", "x (y) AND z")),
        (r#"a:"non-fiction 4.5""#, eq("a", "non-fiction 4.5")),
        ("a:1 TO 2", range("a", 1.0, 2.0)),
        ("a:1 to 2", range("a", 1.0, 2.0)),
        ("a:-5 TO 5", range("a", -5.0, 5.0)),
        ("a:1.5 TO 2.5", range("a", 1.5, 2.5)),
        (
            "a>-1",
            Filter::GreaterThan {
                field: "a".into(),
                value: int(-1),
            },
        ),
        (
            "a >= 3",
            Filter::GreaterThanOrEqual {
                field: "a".into(),
                value: int(3),
            },
        ),
        (
            "a<=3",
            Filter::LessThanOrEqual {
                field: "a".into(),
                value: int(3),
            },
        ),
        (
            "a<3",
            Filter::LessThan {
                field: "a".into(),
                value: int(3),
            },
        ),
        (
            "a!=3",
            Filter::NotEquals {
                field: "a".into(),
                value: int(3),
            },
        ),
        (
            "a=-2.5",
            Filter::numeric_comparison("a".into(), NumericOperator::Equal, "-2.5".parse().unwrap()),
        ),
        (
            "a>1e3",
            Filter::numeric_comparison(
                "a".into(),
                NumericOperator::Greater,
                "1e3".parse().unwrap(),
            ),
        ),
        ("NOT a:b", not(eq("a", "b"))),
        ("not a:b", not(eq("a", "b"))),
        ("NOT NOT a:b", not(not(eq("a", "b")))),
        ("NOT a:1 TO 2", not(range("a", 1.0, 2.0))),
        (
            "NOT (a:b OR c:d)",
            not(Filter::Or(vec![eq("a", "b"), eq("c", "d")])),
        ),
        (
            "a:b OR c:d AND e:f",
            Filter::Or(vec![
                eq("a", "b"),
                Filter::And(vec![eq("c", "d"), eq("e", "f")]),
            ]),
        ),
        (
            "a:b or c:d and e:f",
            Filter::Or(vec![
                eq("a", "b"),
                Filter::And(vec![eq("c", "d"), eq("e", "f")]),
            ]),
        ),
        (
            "(a:b OR c:d) AND e:f",
            Filter::And(vec![
                Filter::Or(vec![eq("a", "b"), eq("c", "d")]),
                eq("e", "f"),
            ]),
        ),
        (
            "a:b AND(c:d)",
            Filter::And(vec![eq("a", "b"), eq("c", "d")]),
        ),
        ("(a:b)OR(c:d)", Filter::Or(vec![eq("a", "b"), eq("c", "d")])),
        (
            "a:b AND NOT c:d",
            Filter::And(vec![eq("a", "b"), not(eq("c", "d"))]),
        ),
        (
            "a:1 TO 2 AND b:c",
            Filter::And(vec![range("a", 1.0, 2.0), eq("b", "c")]),
        ),
        ("((a:b))", eq("a", "b")),
        ("( a:b )", eq("a", "b")),
        (r#"a:"(((""#, eq("a", "(((")),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_filter(input), Ok(expected), "{input}");
    }
}

/// Each string here was refused before and must still be refused.
#[test]
fn forms_refused_before_stay_refused() {
    for input in [
        "-a:b",
        "a:b:c",
        "brand:Apple<score=2>",
        "a:b c:d",
        "a:b)",
        "a:'b'",
        "a:it's",
        r#"a:"""#,
        "a:b AND",
        "a:b AND -c:d",
        "a:b OR.c:d",
        "NOT(a:b)",
        "a:1 TO 2abc",
        "a:1 TO",
        "a:b(c",
        "a:b=c",
        "a:b!c",
        "a:b\"c",
    ] {
        assert!(parse_filter(input).is_err(), "{input} must stay refused");
    }
}

/// Algolia quotes only for spaces, keywords and quote characters
/// (`_tags:non-fiction` is its own example), so these unquoted values now parse.
#[test]
fn unquoted_values_run_to_whitespace_or_close_paren() {
    let cases: Vec<(&str, Filter)> = vec![
        ("_tags:non-fiction", eq("_tags", "non-fiction")),
        ("category:mens-shoes", eq("category", "mens-shoes")),
        ("sku:AB-123", eq("sku", "AB-123")),
        ("rating:4.5", eq("rating", "4.5")),
        ("date:2024-01-01", eq("date", "2024-01-01")),
        ("name:Ann-Marie", eq("name", "Ann-Marie")),
        ("brand:AC/DC", eq("brand", "AC/DC")),
        ("a:-5", eq("a", "-5")),
        (
            "(category:mens-shoes OR rating:4.5)",
            Filter::Or(vec![eq("category", "mens-shoes"), eq("rating", "4.5")]),
        ),
        (
            "NOT sku:AB-123 AND date:2024-01-01",
            Filter::And(vec![not(eq("sku", "AB-123")), eq("date", "2024-01-01")]),
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_filter(input), Ok(expected), "{input}");
    }
}

#[test]
fn attribute_names_hold_dots_dashes_and_letters_beyond_ascii() {
    let cases: Vec<(&str, Filter)> = vec![
        ("author.name:Ann", eq("author.name", "Ann")),
        (r#"author.name:"Ann""#, eq("author.name", "Ann")),
        ("a.b.c:v", eq("a.b.c", "v")),
        ("categories.lvl0:A", eq("categories.lvl0", "A")),
        ("north-west:x", eq("north-west", "x")),
        (
            "catégorie.sous-catégorie:x",
            eq("catégorie.sous-catégorie", "x"),
        ),
        ("not.x:y", eq("not.x", "y")),
        ("not-x:y", eq("not-x", "y")),
        ("NOT not.x:y", not(eq("not.x", "y"))),
        (
            "a:b OR not-x:y",
            Filter::Or(vec![eq("a", "b"), eq("not-x", "y")]),
        ),
        (
            "author.age=30",
            Filter::Equals {
                field: "author.age".into(),
                value: int(30),
            },
        ),
        (
            "a.b>=3",
            Filter::GreaterThanOrEqual {
                field: "a.b".into(),
                value: int(3),
            },
        ),
        (
            "price.gross < 2.0",
            Filter::numeric_comparison(
                "price.gross".into(),
                NumericOperator::Less,
                "2.0".parse().unwrap(),
            ),
        ),
        ("a.b:1 TO 2", range("a.b", 1.0, 2.0)),
        (
            r#"prices.warehouse:"north" AND prices.amount=100000"#,
            Filter::And(vec![
                eq("prices.warehouse", "north"),
                Filter::Equals {
                    field: "prices.amount".into(),
                    value: int(100000),
                },
            ]),
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_filter(input), Ok(expected), "{input}");
    }
}

/// Named limits: each keeps its answer from before this change.
#[test]
fn named_limits_keep_refusing() {
    // `NOT` before a numeric comparison (Algolia documents NOT on facets, booleans and ranges).
    assert!(parse_filter("NOT price>10").is_err());
    assert!(parse_filter("NOT author.age=30").is_err());
    // Quoted attribute names.
    assert!(parse_filter(r#""brand":Acme"#).is_err());
    assert!(parse_filter(r#""my brand":Acme"#).is_err());
    // A name still starts with a letter, digit or `_`.
    assert!(parse_filter(".a:b").is_err());
}

#[test]
fn decimal_rule_conditions_keep_existing_equality_implication() {
    let condition = parse_filter("price=1.5").unwrap();
    assert!(filter_implies(
        &condition,
        &parse_filter("price=1.50").unwrap()
    ));
    assert!(!filter_implies(
        &condition,
        &parse_filter("price=2.5").unwrap()
    ));
    assert!(!filter_implies(
        &condition,
        &parse_filter("price>1.5").unwrap()
    ));
    assert!(!filter_implies(
        &condition,
        &parse_filter("NOT (price=1.5)").unwrap()
    ));
}
