//! Exercise the documentation grammar independently of view installation.
use super::parse;

#[test]
fn comments_bind_to_the_first_result_list() {
    let source = r#"-- unrelated
-- @not-a-directive

-- Public rows
-- including history.
-- @key ("a,b", c)
-- @join ("a,b", c) -> "Target Table"([first], "second") -- One per pair.
CREATE TEMP VIEW "View" AS
WITH RECURSIVE inner_view AS (SELECT 1, -- ignored
    'x; -- @key fake')
SELECT DISTINCT coalesce(1, -- ignored
    2) AS "a,b", -- One.
    2 * 2 AS c -- Two.
UNION ALL SELECT 3, -- ignored
    4;
-- Another
CREATE TEMP VIEW names (
    name, -- Pretty name.
    count
) AS SELECT * FROM private;
"#;
    let docs = parse(source).unwrap();
    let meta = &docs["view"];
    assert_eq!(
        meta.description.as_deref(),
        Some("Public rows\nincluding history.")
    );
    assert_eq!(meta.keys, [["a,b", "c"]]);
    assert_eq!(meta.joins[0].relation, "Target Table");
    assert_eq!(meta.joins[0].description.as_deref(), Some("One per pair."));
    assert_eq!(meta.positions[&0].1, "One.");
    assert_eq!(meta.positions[&1].1, "Two.");
    assert_eq!(docs["names"].positions[&0].1, "Pretty name.");
}

#[test]
fn reject_malformed_and_duplicate_declarations_at_source() {
    for line in [
        "@keys a",
        "@key (a,A)",
        "@key 2",
        "@key (a,)",
        "@key a -- free",
        "@join a -> target(a,b)",
        "@join a -> x",
        "@join (a,b) -> x(a,A)",
        "@join a -> x.a\n-- @join A -> X.A",
        "@key (a,b)\n-- @key (b,a)",
    ] {
        let sql = format!("-- {line}\nCREATE TEMP VIEW v AS SELECT 1 AS a,2 AS b;");
        let error = parse(&sql).unwrap_err().to_string();
        assert!(error.contains(":4:"), "{sql} {error}");
    }
    for sql in [
        "CREATE TEMP VIEW v AS SELECT ALL t.*, -- ambiguous\nx FROM t;",
        "CREATE TEMP VIEW v AS SELECT x, -- ambiguous\n* FROM t;",
        "CREATE TEMP VIEW v (x -- first\n) AS SELECT 1 -- second\n;",
    ] {
        assert!(parse(sql).is_err(), "{sql}");
    }
}
