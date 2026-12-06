//! Which settings changes require existing records to be rewritten.
use super::*;

fn faceting(facets: &[&str]) -> IndexSettings {
    IndexSettings {
        attributes_for_faceting: facets.iter().map(|facet| facet.to_string()).collect(),
        ..Default::default()
    }
}

fn languages(languages: &[&str]) -> IndexSettings {
    IndexSettings {
        index_languages: languages
            .iter()
            .map(|language| language.to_string())
            .collect(),
        ..Default::default()
    }
}

/// `to_tantivy` used to store a record field `F` when a facet was `F` or
/// started with `F.`. The shared set must keep storing exactly those fields,
/// or dotted and hierarchical facets lose their stored paths.
#[test]
fn stored_facet_attributes_are_the_fields_dotted_facets_store() {
    let fields = [
        "",
        "a",
        "a.b",
        "a.b.c",
        "author",
        "author.name",
        "categories",
        "categories.lvl0",
        "brand",
        "x",
        "b",
    ];
    for facets in [
        vec!["author.name"],
        vec!["categories.lvl0", "categories.lvl1"],
        vec!["searchable(a.b.c)"],
        vec!["brand", "filterOnly(x)"],
        vec!["a.b"],
        vec![".a", "a..b"],
        vec![""],
    ] {
        let settings = faceting(&facets);
        let configured = settings.facet_set();
        let stored = settings.stored_facet_attributes();
        for field in fields {
            let stored_before = configured.contains(field)
                || configured
                    .iter()
                    .any(|facet| facet.starts_with(&format!("{field}.")));
            assert_eq!(
                stored.contains(field),
                stored_before,
                "facets {facets:?}, record field {field:?}"
            );
        }
    }
}

/// Narrowing a dotted or hierarchical facet only drops paths records already
/// store, so nothing has to be rewritten.
#[test]
fn narrowing_dotted_and_hierarchical_facets_needs_no_rewrite() {
    for (previous, next) in [
        (vec!["author.name"], vec!["author"]),
        (
            vec!["categories.lvl0", "categories.lvl1"],
            vec!["categories.lvl0"],
        ),
        (vec!["a.b.c"], vec!["a.b"]),
        (vec!["a.b"], vec!["searchable(a)"]),
    ] {
        assert!(
            !faceting(&next).requires_record_rewrite_from(&faceting(&previous)),
            "{previous:?} -> {next:?}"
        );
    }
}

/// The rule reads names through the one modifier parser, so a nested wrapper is
/// a modifier change like any other: it names the same stored attribute and
/// rewrites nothing in either direction.
#[test]
fn nested_modifier_wrappers_name_the_same_stored_attribute() {
    for (previous, next) in [
        (vec!["afterDistinct(searchable(brand))"], vec!["brand"]),
        (
            vec!["searchable(afterDistinct(brand))"],
            vec!["filterOnly(brand)"],
        ),
        (vec!["afterDistinct(searchable(a.b))"], vec!["a.b"]),
    ] {
        assert_eq!(
            faceting(&previous).stored_facet_attributes(),
            faceting(&next).stored_facet_attributes(),
            "{previous:?} vs {next:?}"
        );
        assert!(
            !faceting(&next).requires_record_rewrite_from(&faceting(&previous)),
            "{previous:?} -> {next:?}"
        );
        assert!(
            !faceting(&previous).requires_record_rewrite_from(&faceting(&next)),
            "{next:?} -> {previous:?}"
        );
    }
}

/// Widening a dotted facet can store a path records lack (a record may have a
/// literal top-level key such as `a.b`), and the first recognised language
/// picks the stemmer, so these all rewrite.
#[test]
fn widening_dotted_facets_and_reordering_languages_need_a_rewrite() {
    for (previous, next) in [
        (vec!["a"], vec!["a.b"]),
        (vec!["a.b"], vec!["a.b.c"]),
        (vec!["author"], vec!["author", "author.name"]),
        (
            vec!["categories.lvl0"],
            vec!["categories.lvl0", "categories.lvl1"],
        ),
    ] {
        assert!(
            faceting(&next).requires_record_rewrite_from(&faceting(&previous)),
            "{previous:?} -> {next:?}"
        );
    }
    assert!(languages(&["fr", "en"]).requires_record_rewrite_from(&languages(&["en", "fr"])));
}

/// Camel-case splitting and decompounding change the text a record stores,
/// so adding, removing or changing either rewrites; a reorder of the
/// camel-case list and an empty decompound map standing for none do not.
#[test]
fn camel_case_and_decompound_changes_need_a_rewrite() {
    let camel = |attributes: &[&str]| IndexSettings {
        camel_case_attributes: attributes.iter().map(|name| name.to_string()).collect(),
        ..Default::default()
    };
    let decompound = |map: Option<&[(&str, &[&str])]>| IndexSettings {
        decompounded_attributes: map.map(|map| {
            map.iter()
                .map(|(language, names)| {
                    (
                        language.to_string(),
                        names.iter().map(|name| name.to_string()).collect(),
                    )
                })
                .collect()
        }),
        ..Default::default()
    };
    for (previous, next) in [
        (camel(&["title"]), camel(&[])),
        (camel(&[]), camel(&["title"])),
        (camel(&["title"]), camel(&["body"])),
        (decompound(Some(&[("de", &["title"])])), decompound(None)),
        (decompound(None), decompound(Some(&[("de", &["title"])]))),
        (
            decompound(Some(&[("de", &["title"])])),
            decompound(Some(&[("de", &["body"])])),
        ),
    ] {
        assert!(
            next.requires_record_rewrite_from(&previous),
            "{:?}/{:?} -> {:?}/{:?}",
            previous.camel_case_attributes,
            previous.decompounded_attributes,
            next.camel_case_attributes,
            next.decompounded_attributes
        );
    }
    assert!(!camel(&["a", "b"]).requires_record_rewrite_from(&camel(&["b", "a"])));
    assert!(!decompound(Some(&[])).requires_record_rewrite_from(&decompound(None)));
    // Tokenizer character lists: order, repeats and kept-diacritic case are no change.
    let separators = |list: &str| IndexSettings {
        separators_to_index: list.into(),
        ..Default::default()
    };
    let kept = |list: &str| IndexSettings {
        keep_diacritics_on_characters: list.into(),
        ..Default::default()
    };
    assert!(!separators("#+").requires_record_rewrite_from(&separators("+##")));
    assert!(!kept("Ö").requires_record_rewrite_from(&kept("öö")));
}
