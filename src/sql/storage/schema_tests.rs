//! Unit tests for `sql::storage::schema` and DECIMAL parsing (`16-4`).

use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// DECIMAL columns/values must round trip through catalog JSON and
    /// keep old (decimal-free) JSON loading: mixed-version clusters
    /// replicate the same payload.
    #[test]
    fn decimal_type_and_value_serde_round_trip() {
        let ty = SqlType::Decimal {
            precision: 12,
            scale: 3,
        };
        let js = serde_json::to_string(&ty).expect("ser");
        assert_eq!(js, r#"{"decimal":{"precision":12,"scale":3}}"#);
        assert_eq!(serde_json::from_str::<SqlType>(&js).unwrap(), ty);
        let v = serde_json::to_value(Value::Decimal(-12345, 3)).expect("ser");
        assert_eq!(
            serde_json::from_value::<Value>(v).unwrap(),
            Value::Decimal(-12345, 3)
        );

        let mut s = demo();
        s.columns.push(ColumnDef {
            name: "amount".into(),
            sql_type: ty,
            nullable: true,
            default: None,
        });
        let js = serde_json::to_string(&s).expect("ser");
        assert!(js.contains(r#""type":{"decimal""#));
        let back: TableSchema = serde_json::from_str(&js).expect("de");
        assert_eq!(back, s);
    }

    fn demo() -> TableSchema {
        TableSchema {
            id: 7,
            name: "t".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "v".into(),
                    sql_type: SqlType::VarChar,
                    nullable: true,
                    default: None,
                },
            ],
            pk: vec!["id".into()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: vec![],
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: false,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        }
    }

    #[test]
    fn catalog_json_round_trip() {
        let js = serde_json::to_string(&demo()).expect("ser");
        let back: TableSchema = serde_json::from_str(&js).expect("de");
        assert_eq!(back, demo());
    }

    #[test]
    fn lookup_is_case_insensitive() {
        let s = demo();
        assert_eq!(s.column_index("V"), Some(1));
        assert_eq!(s.pk_indices(), vec![0]);
        assert_eq!(s.column_index("nope"), None);
    }

    /// Pre-AUTO_INCREMENT catalog JSON (no field) must keep loading as
    /// `None` -- persisted catalogs exist on live clusters.
    #[test]
    fn old_catalog_json_without_auto_increment_loads_none() {
        let js = serde_json::to_string(&demo()).expect("ser");
        // Strip the field the way an old writer's JSON looks.
        let old = js.replace(",\"auto_increment\":null", "");
        let back: TableSchema = serde_json::from_str(&old).expect("de old json");
        assert_eq!(back.auto_increment, None);
        assert_eq!(back, demo());
    }

    /// Pre-Phase-3 catalog JSON (no key_model/distribution fields)
    /// must keep loading as the MySQL model -- persisted catalogs
    /// exist on live clusters, and mixed-version rollout is gated on
    /// exactly this decode (see COMPAT.md).
    #[test]
    fn old_catalog_json_without_key_model_loads_mysql() {
        let mut s = demo();
        s.key_model = KeyModel::Duplicate;
        s.distribution = Some(Distribution {
            columns: vec!["id".into()],
            buckets: 8,
        });
        let js = serde_json::to_string(&s).expect("ser");
        let old = js
            .replace(",\"key_model\":\"duplicate\"", "")
            .replace(",\"distribution\":{\"columns\":[\"id\"],\"buckets\":8}", "");
        let back: TableSchema = serde_json::from_str(&old).expect("de old json");
        assert_eq!(back.key_model, KeyModel::MySql);
        assert_eq!(back.distribution, None);
    }

    /// Old catalog JSON wrote the pk as a bare string; new JSON writes
    /// an array. The string form must keep decoding as the one-element
    /// pk -- persisted catalogs on live clusters carry it.
    #[test]
    fn old_catalog_string_pk_loads_as_single_column_vec() {
        let js = serde_json::to_string(&demo()).expect("ser");
        assert!(js.contains(r#""pk":["id"]"#));
        let old = js.replace(r#""pk":["id"]"#, r#""pk":"id""#);
        let back: TableSchema = serde_json::from_str(&old).expect("de old json");
        assert_eq!(back.pk, vec!["id".to_string()]);
        assert_eq!(back, demo());
    }

    /// Multi-column pk round trips through catalog JSON unchanged
    /// (order is significant: it is the physical key column order).
    #[test]
    fn composite_pk_json_round_trip() {
        let mut s = demo();
        s.columns.push(ColumnDef {
            name: "day".into(),
            sql_type: SqlType::Date,
            nullable: false,
            default: None,
        });
        s.pk = vec!["day".into(), "id".into()];
        let js = serde_json::to_string(&s).expect("ser");
        assert!(js.contains(r#""pk":["day","id"]"#));
        let back: TableSchema = serde_json::from_str(&js).expect("de");
        assert_eq!(back, s);
        assert_eq!(back.pk_indices(), vec![2, 0]);
        assert!(back.is_composite_pk());
        assert_eq!(back.pk_types(), vec![SqlType::Date, SqlType::Int]);
    }

    #[test]
    fn auto_increment_round_trip_and_index() {
        let mut s = demo();
        s.auto_increment = Some("ID".into());
        let js = serde_json::to_string(&s).expect("ser");
        let back: TableSchema = serde_json::from_str(&js).expect("de");
        assert_eq!(back.auto_increment, Some("ID".into()));
        // Name lookup stays case-insensitive for the AI column too.
        assert_eq!(back.auto_increment_index(), Some(0));
        assert_eq!(demo().auto_increment_index(), None);
    }
}

#[cfg(test)]
mod decimal_tests {
    use super::*;

    #[test]
    fn decimal_parse_covers_signs_and_scales() {
        assert_eq!(Value::parse_decimal("0").unwrap(), Value::Decimal(0, 0));
        assert_eq!(
            Value::parse_decimal("-1.23").unwrap(),
            Value::Decimal(-123, 2)
        );
        assert_eq!(
            Value::parse_decimal("+0007.050").unwrap(),
            Value::Decimal(7050, 3)
        );
        assert_eq!(Value::parse_decimal(".5").unwrap(), Value::Decimal(5, 1));
        assert_eq!(Value::parse_decimal("-.5").unwrap(), Value::Decimal(-5, 1));
        assert_eq!(Value::parse_decimal("42.").unwrap(), Value::Decimal(42, 0));
    }

    #[test]
    fn decimal_parse_rejects_malformed() {
        for bad in ["", "+", "-", "1.2.3", "abc", "1e5", " 1", "1 ", "0x10"] {
            assert!(Value::parse_decimal(bad).is_err(), "{bad}");
        }
        // i128::MIN mantissa is in range at scale 0.
        assert_eq!(
            Value::parse_decimal("-170141183460469231731687303715884105728").unwrap(),
            Value::Decimal(i128::MIN, 0)
        );
        // One digit beyond i128 range overflows.
        assert!(Value::parse_decimal("-170141183460469231731687303715884105729").is_err());
        assert!(Value::parse_decimal("170141183460469231731687303715884105728").is_err());
        // Scale cap.
        let deep = format!("0.{}1", "0".repeat(38));
        assert!(Value::parse_decimal(&deep).is_err());
    }

    #[test]
    fn decimal_format_round_trips_parse() {
        for (m, s) in [
            (0i128, 0u8),
            (0, 2),
            (-1, 2),
            (1, 2),
            (123, 2),
            (-123, 2),
            (-5, 9),
            (5, 9),
            (1, 38),
            (-1, 38),
            (i128::MIN, 0),
            (i128::MAX, 3),
        ] {
            let text = format_decimal(m, s);
            assert_eq!(
                Value::parse_decimal(&text).unwrap(),
                Value::Decimal(m, s),
                "{text}"
            );
        }
        assert_eq!(format_decimal(123, 2), "1.23");
        assert_eq!(format_decimal(-123, 2), "-1.23");
        assert_eq!(format_decimal(5, 2), "0.05");
        assert_eq!(format_decimal(-5, 2), "-0.05");
        assert_eq!(format_decimal(120, 2), "1.20");
        assert_eq!(format_decimal(1230, 3), "1.230");
        assert_eq!(format_decimal(7, 0), "7");
        assert_eq!(format_decimal(-7, 0), "-7");
        assert_eq!(format_decimal(0, 4), "0.0000");
    }

    #[test]
    fn decimal_sql_type_reports_nominal_precision() {
        assert_eq!(
            Value::Decimal(-123, 4).sql_type(),
            Some(SqlType::Decimal {
                precision: 38,
                scale: 4
            })
        );
    }
}
