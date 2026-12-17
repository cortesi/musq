//! Integration tests for musq.

mod support;

#[cfg(test)]
mod tests {
    use musq_macros::*;

    use crate::{support::connection, test_type};

    #[cfg(feature = "json")]
    #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize, Json)]
    struct JsonType {
        a: String,
        b: i32,
    }

    #[cfg(feature = "json")]
    #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize, Json)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum JsonEnum {
        Unit,
        Tuple { value: String },
    }

    #[derive(Debug, PartialEq, Codec)]
    enum PlainEnum {
        Foo,
        FooBar,
    }

    #[derive(Debug, PartialEq, Codec)]
    #[musq(rename_all = "verbatim")]
    enum VerbatimEnum {
        Foo,
        FooBar,
    }

    #[derive(Debug, PartialEq, Codec)]
    #[musq(rename_all = "lower_case")]
    enum LowerCaseEnum {
        Foo,
        FooBar,
    }

    #[derive(Debug, PartialEq, Codec)]
    #[musq(repr = "u32")]
    enum ReprEnum {
        Foo = 1,
        Bar = 2,
    }

    #[derive(Debug, PartialEq, Codec)]
    struct NewtypeStruct(i32);

    #[derive(Debug, PartialEq, FromRow)]
    pub struct Flattened {
        f: String,
        g: u32,
    }

    #[derive(Debug, PartialEq, FromRow)]
    pub struct FromRowPlain {
        a: String,
        b: u32,
        c: NewtypeStruct,
        d: ReprEnum,
        e: LowerCaseEnum,
        #[musq(flatten)]
        f: Flattened,
        #[musq(flatten, prefix = "prefix_")]
        g: Flattened,
    }

    #[tokio::test]
    async fn it_derives_fromrow_plain() -> anyhow::Result<()> {
        let conn = connection().await?;
        let row: FromRowPlain = musq::query_as(
            r"
            SELECT
            ? AS a,
            ? as b,
            ? as c,
            ? as d,
            ? as e,
            ? as f,
            ? as g,
            ? as prefix_f,
            ? as prefix_g
        ",
        )
        .bind("one")
        .bind(2)
        .bind(3)
        .bind(1)
        .bind("foobar")
        .bind("foo")
        .bind(4)
        .bind("nest")
        .bind(5)
        .fetch_one(&conn)
        .await?;
        assert_eq!(
            row,
            FromRowPlain {
                a: "one".into(),
                b: 2,
                c: NewtypeStruct(3),
                d: ReprEnum::Foo,
                e: LowerCaseEnum::FooBar,
                f: Flattened {
                    f: "foo".into(),
                    g: 4,
                },
                g: Flattened {
                    f: "nest".into(),
                    g: 5,
                },
            }
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct Address {
        street: String,
        city: String,
        country: String,
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct UserOpt {
        id: i32,
        name: String,
        #[musq(flatten)]
        address: Option<Address>,
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct UserOptPref {
        id: i32,
        name: String,
        #[musq(flatten, prefix = "addr_")]
        address: Option<Address>,
    }

    #[tokio::test]
    async fn flatten_option_all_null() -> anyhow::Result<()> {
        let conn = connection().await?;
        let user: UserOpt = musq::query_as(
            "SELECT ? as id, ? as name, NULL as street, NULL as city, NULL as country",
        )
        .bind(1i32)
        .bind("Bob")
        .fetch_one(&conn)
        .await?;
        assert_eq!(user.address, None);
        Ok(())
    }

    #[tokio::test]
    async fn flatten_option_some() -> anyhow::Result<()> {
        let conn = connection().await?;
        let user: UserOpt =
            musq::query_as("SELECT ? as id, ? as name, ? as street, ? as city, ? as country")
                .bind(1i32)
                .bind("Bob")
                .bind("Main")
                .bind("NYC")
                .bind("US")
                .fetch_one(&conn)
                .await?;
        assert_eq!(
            user.address,
            Some(Address {
                street: "Main".into(),
                city: "NYC".into(),
                country: "US".into(),
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn flatten_option_prefix_all_null() -> anyhow::Result<()> {
        let conn = connection().await?;
        let user: UserOptPref = musq::query_as(
            "SELECT ? as id, ? as name, NULL as addr_street, NULL as addr_city, NULL as addr_country",
        )
        .bind(1i32)
        .bind("Bob")
        .fetch_one(&conn)
        .await?;
        assert_eq!(user.address, None);
        Ok(())
    }

    #[tokio::test]
    async fn flatten_option_prefix_some() -> anyhow::Result<()> {
        let conn = connection().await?;
        let user: UserOptPref = musq::query_as(
            "SELECT ? as id, ? as name, ? as addr_street, ? as addr_city, ? as addr_country",
        )
        .bind(1i32)
        .bind("Bob")
        .bind("Main")
        .bind("NYC")
        .bind("US")
        .fetch_one(&conn)
        .await?;
        assert_eq!(
            user.address,
            Some(Address {
                street: "Main".into(),
                city: "NYC".into(),
                country: "US".into(),
            })
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, FromRow)]
    #[musq(rename_all = "camel_case")]
    struct RenamedField {
        user_id: i32,
        #[musq(rename = "explicitName")]
        other_id: i32,
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct RawIdent {
        r#type: String,
    }

    #[tokio::test]
    async fn from_row_rename_precedence_and_raw_identifier() -> anyhow::Result<()> {
        let conn = connection().await?;
        let row: RenamedField = musq::query_as("SELECT ? as userId, ? as explicitName")
            .bind(1i32)
            .bind(2i32)
            .fetch_one(&conn)
            .await?;
        assert_eq!(
            row,
            RenamedField {
                user_id: 1,
                other_id: 2,
            }
        );

        let raw: RawIdent = musq::query_as("SELECT ? as \"type\"")
            .bind("x")
            .fetch_one(&conn)
            .await?;
        assert_eq!(raw, RawIdent { r#type: "x".into() });
        Ok(())
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct NestedLeaf {
        code: i32,
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct NestedMid {
        #[musq(flatten)]
        direct: NestedLeaf,
        #[musq(flatten, prefix = "inner_")]
        prefixed: NestedLeaf,
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct NestedOuter {
        #[musq(flatten, prefix = "outer_")]
        mid: Option<NestedMid>,
    }

    #[tokio::test]
    async fn nested_flatten_composes_enclosing_prefix() -> anyhow::Result<()> {
        let conn = connection().await?;
        let populated: NestedOuter =
            musq::query_as("SELECT 1 as outer_code, 2 as outer_inner_code")
                .fetch_one(&conn)
                .await?;
        assert_eq!(
            populated,
            NestedOuter {
                mid: Some(NestedMid {
                    direct: NestedLeaf { code: 1 },
                    prefixed: NestedLeaf { code: 2 },
                }),
            }
        );

        let all_null: NestedOuter =
            musq::query_as("SELECT NULL as outer_code, NULL as outer_inner_code")
                .fetch_one(&conn)
                .await?;
        assert_eq!(all_null, NestedOuter { mid: None });
        Ok(())
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct TryFromDefault {
        id: i32,
        #[musq(try_from = "i64", default)]
        count: u8,
    }

    #[tokio::test]
    async fn try_from_with_default_gives_the_default_for_a_missing_column() -> anyhow::Result<()> {
        let conn = connection().await?;
        let missing: TryFromDefault = musq::query_as("SELECT 1 as id").fetch_one(&conn).await?;
        assert_eq!(missing, TryFromDefault { id: 1, count: 0 });

        let present: TryFromDefault = musq::query_as("SELECT 1 as id, 7 as count")
            .fetch_one(&conn)
            .await?;
        assert_eq!(present, TryFromDefault { id: 1, count: 7 });

        // The default stands in for a missing column, not for a value that
        // does not convert.
        let overflow = musq::query_as::<TryFromDefault>("SELECT 1 as id, 300 as count")
            .fetch_one(&conn)
            .await;
        assert!(
            matches!(overflow, Err(musq::Error::ColumnDecode { .. })),
            "{overflow:?}"
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, FromRow)]
    struct ParameterNames {
        prefix: String,
        row: String,
        number: i32,
    }

    #[tokio::test]
    async fn fields_may_share_the_names_of_the_from_row_parameters() -> anyhow::Result<()> {
        let conn = connection().await?;
        let fields: ParameterNames =
            musq::query_as("SELECT 'p' as prefix, 'r' as row, 7 as number")
                .fetch_one(&conn)
                .await?;
        assert_eq!(
            fields,
            ParameterNames {
                prefix: "p".into(),
                row: "r".into(),
                number: 7,
            }
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, musq::Codec)]
    #[musq(rename_all = "lower_case")]
    enum VariantRenamedEnum {
        #[musq(rename = "explicit-foo")]
        Foo,
        r#Type,
    }

    test_type!(variant_renamed_enum<VariantRenamedEnum>(
        "'explicit-foo'" == VariantRenamedEnum::Foo,
        "'type'" == VariantRenamedEnum::r#Type,
    ));

    test_type!(plain_enum<PlainEnum>(
        "'foo'" == PlainEnum::Foo,
        "'foo_bar'" == PlainEnum::FooBar,
    ));

    test_type!(verbatim_enum<VerbatimEnum>(
        "'Foo'" == VerbatimEnum::Foo,
        "'FooBar'" == VerbatimEnum::FooBar,
    ));

    test_type!(lowercase_enum<LowerCaseEnum>(
        "'foo'" == LowerCaseEnum::Foo,
        "'foobar'" == LowerCaseEnum::FooBar,
    ));

    test_type!(origin_enum<ReprEnum>(
        "1" == ReprEnum::Foo,
        "2" == ReprEnum::Bar,
    ));

    test_type!(newtype_struct<NewtypeStruct>(
        "1" == NewtypeStruct(1),
    ));

    #[cfg(feature = "json")]
    mod json_types {
        use super::*;

        test_type!(json_type<JsonType>(
            r#"'{"a":"1","b":1}'"# == JsonType {
                a: "1".into(),
                b: 1,
            },
        ));

        test_type!(json_enum<JsonEnum>(
            r#"'{"kind":"unit"}'"# == JsonEnum::Unit,
            r#"'{"kind":"tuple","value":"data"}'"# == JsonEnum::Tuple {
                value: "data".into(),
            },
        ));
    }
}
