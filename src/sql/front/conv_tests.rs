use super::*;

fn param(inner: ValueInner<'_>) -> Result<Value, String> {
    inner_to_value(inner, ColumnType::MYSQL_TYPE_LONGLONG)
}

#[test]
fn params_map_to_engine_values() {
    assert_eq!(param(ValueInner::NULL), Ok(Value::Null));
    assert_eq!(param(ValueInner::Int(-5)), Ok(Value::Int(-5)));
    assert_eq!(param(ValueInner::UInt(7)), Ok(Value::Int(7)));
    assert_eq!(param(ValueInner::Double(1.5)), Ok(Value::Double(1.5)));
    assert_eq!(
        param(ValueInner::Bytes(b"txt".as_slice())),
        Ok(Value::Str("txt".to_string()))
    );
    // Invalid UTF-8 stays binary instead of being lossily coerced.
    assert_eq!(
        param(ValueInner::Bytes(&[0xff, 0xfe])),
        Ok(Value::Bytes(vec![0xff, 0xfe]))
    );
}

/// NEWDECIMAL parameters arrive as their fixed-point text and must
/// decode exactly; other column types keep the string passthrough.
#[test]
fn newdecimal_params_parse_exactly() {
    let dec =
        |b: &[u8]| inner_to_value(ValueInner::Bytes(b), ColumnType::MYSQL_TYPE_NEWDECIMAL);
    assert_eq!(dec(b"-12.345"), Ok(Value::Decimal(-12345, 3)));
    assert_eq!(dec(b"0"), Ok(Value::Decimal(0, 0)));
    assert!(dec(b"1.2.3").is_err());
    assert!(dec(&[0xff]).is_err());
    // The same bytes under a non-decimal column stay a string.
    assert_eq!(
        inner_to_value(
            ValueInner::Bytes(b"12.5"),
            ColumnType::MYSQL_TYPE_VAR_STRING
        ),
        Ok(Value::Str("12.5".to_string()))
    );
}

/// Decimal cells ship their fixed-point text on both wire forms.
#[test]
fn decimal_cells_render_fixed_point_text() {
    let dcol = sql_type_column(
        "d",
        "t",
        SqlType::Decimal {
            precision: 10,
            scale: 2,
        },
    );
    let mut buf = Vec::new();
    DecimalCell(123, 2).to_mysql_text(&mut buf).unwrap();
    assert_eq!(buf, b"\x041.23");
    buf.clear();
    DecimalCell(-5, 2).to_mysql_bin(&mut buf, &dcol).unwrap();
    assert_eq!(buf, b"\x05-0.05");
    buf.clear();
    DecimalCell(1230, 3).to_mysql_bin(&mut buf, &dcol).unwrap();
    assert_eq!(buf, b"\x051.230");
    // A non-NEWDECIMAL column rejects the cell (mismatch guard).
    let scol = sql_type_column("s", "t", SqlType::VarChar);
    assert!(DecimalCell(1, 0)
        .to_mysql_bin(&mut Vec::new(), &scol)
        .is_err());
}

#[test]
fn u64_above_i64_max_degrades_to_double() {
    let big = u64::MAX;
    assert_eq!(param(ValueInner::UInt(big)), Ok(Value::Double(big as f64)));
    assert_eq!(
        param(ValueInner::UInt(i64::MAX as u64 + 1)),
        Ok(Value::Double((i64::MAX as u64 + 1) as f64))
    );
    // The boundary itself stays exact.
    assert_eq!(
        param(ValueInner::UInt(i64::MAX as u64)),
        Ok(Value::Int(i64::MAX))
    );
}

#[test]
fn date_params_decode_to_days() {
    // 2024-02-29: u16 LE year, month, day.
    assert_eq!(
        param(ValueInner::Date(&[0xe8, 0x07, 2, 29])),
        Ok(Value::Date(19_782))
    );
    // zero date (length byte 0) is unrepresentable and loud.
    let err = param(ValueInner::Date(&[])).unwrap_err();
    assert!(err.contains("zero DATE/DATETIME"), "{err}");
    // truncations and unexpected payload lengths are malformed.
    assert!(param(ValueInner::Date(&[0xe8, 0x07, 2]))
        .unwrap_err()
        .contains("malformed"));
    assert!(param(ValueInner::Date(&[0xe8, 0x07, 2, 29, 0]))
        .unwrap_err()
        .contains("malformed"));
    // civil-invalid date (Feb 30) is an incorrect value.
    assert!(param(ValueInner::Date(&[0xe8, 0x07, 2, 30]))
        .unwrap_err()
        .contains("Incorrect DATE value"));
}

#[test]
fn datetime_params_decode_to_micros() {
    // 2024-02-29 01:02:03.123456: ymd + hms + u32 LE micros.
    let full = [0xe8, 0x07, 2, 29, 1, 2, 3, 0x40, 0xe2, 0x01, 0x00];
    assert_eq!(
        param(ValueInner::Datetime(&full)),
        Ok(Value::DateTime(1_709_168_523_123_456))
    );
    // 7-byte form (no fraction).
    assert_eq!(
        param(ValueInner::Datetime(&[0xe8, 0x07, 2, 29, 1, 2, 3])),
        Ok(Value::DateTime(1_709_168_523_000_000))
    );
    // 4-byte form is midnight.
    assert_eq!(
        param(ValueInner::Datetime(&[0xe8, 0x07, 2, 29])),
        Ok(Value::DateTime(1_709_164_800_000_000))
    );
    // zero datetime, bad clock and odd lengths reject loudly.
    assert!(param(ValueInner::Datetime(&[]))
        .unwrap_err()
        .contains("zero DATE/DATETIME"));
    assert!(param(ValueInner::Datetime(&[0xe8, 0x07, 2, 29, 24, 0, 0]))
        .unwrap_err()
        .contains("Incorrect DATETIME value"));
    assert!(param(ValueInner::Datetime(&[0xe8, 0x07, 2, 29, 1]))
        .unwrap_err()
        .contains("malformed"));
}

#[test]
fn time_params_stay_rejected() {
    let err = param(ValueInner::Time(&[0u8; 12])).unwrap_err();
    assert!(err.contains("TIME"), "{err}");
    assert!(!err.contains("DATETIME parameters"), "{err}");
}

#[test]
fn temporal_cells_encode_both_protocols() {
    let dcol = sql_type_column("d", "t", SqlType::Date);
    let tcol = sql_type_column("t", "t", SqlType::DateTime);
    let scol = sql_type_column("s", "t", SqlType::VarChar);

    // text: lenenc-prefixed canonical spellings
    let mut buf = Vec::new();
    DateCell(19_782).to_mysql_text(&mut buf).unwrap();
    assert_eq!(buf, b"\x0a2024-02-29".to_vec());
    buf.clear();
    DateTimeCell(1_709_168_523_123_456)
        .to_mysql_text(&mut buf)
        .unwrap();
    assert_eq!(buf, b"\x1a2024-02-29 01:02:03.123456".to_vec());
    buf.clear();
    DateTimeCell(1_709_164_800_000_000)
        .to_mysql_text(&mut buf)
        .unwrap();
    assert_eq!(buf, b"\x132024-02-29 00:00:00".to_vec());

    // binary: date = 4-byte form; datetime = 7/11 by fraction
    buf.clear();
    DateCell(19_782).to_mysql_bin(&mut buf, &dcol).unwrap();
    assert_eq!(buf, vec![4, 0xe8, 0x07, 2, 29]);
    buf.clear();
    DateTimeCell(1_709_164_800_000_000)
        .to_mysql_bin(&mut buf, &tcol)
        .unwrap();
    assert_eq!(buf, vec![7, 0xe8, 0x07, 2, 29, 0, 0, 0]);
    buf.clear();
    DateTimeCell(1_709_168_523_123_456)
        .to_mysql_bin(&mut buf, &tcol)
        .unwrap();
    assert_eq!(
        buf,
        vec![11, 0xe8, 0x07, 2, 29, 1, 2, 3, 0x40, 0xe2, 0x01, 0x00]
    );

    // column-type mismatches and out-of-range day counts error.
    assert!(DateCell(0).to_mysql_bin(&mut Vec::new(), &tcol).is_err());
    assert!(DateTimeCell(0)
        .to_mysql_bin(&mut Vec::new(), &dcol)
        .is_err());
    assert!(DateCell(i64::MAX)
        .to_mysql_bin(&mut Vec::new(), &dcol)
        .is_err());
    assert!(DateTimeCell(i64::MIN)
        .to_mysql_bin(&mut Vec::new(), &tcol)
        .is_err());
    assert!(DateTimeCell(0)
        .to_mysql_bin(&mut Vec::new(), &scol)
        .is_err());
}

#[test]
fn columns_mirror_schema_mapping() {
    // Same per-type expectations as TableSchema::mysql_type.
    let cols = [
        (SqlType::Bool, ColumnType::MYSQL_TYPE_TINY),
        (SqlType::Int, ColumnType::MYSQL_TYPE_LONGLONG),
        (SqlType::Double, ColumnType::MYSQL_TYPE_DOUBLE),
        (
            SqlType::Decimal {
                precision: 10,
                scale: 2,
            },
            ColumnType::MYSQL_TYPE_NEWDECIMAL,
        ),
        (SqlType::VarChar, ColumnType::MYSQL_TYPE_VAR_STRING),
        (SqlType::Blob, ColumnType::MYSQL_TYPE_BLOB),
    ];
    for (t, want) in cols {
        let c = sql_type_column("n", "t", t);
        assert_eq!(c.coltype, want);
        assert_eq!(c.column, "n");
        assert_eq!(c.table, "t");
        // Untyped descriptors (placeholders) stay flag-free.
        assert_eq!(c.colflags, ColumnFlags::empty());
    }
}

#[test]
fn colmetas_carry_schema_flags() {
    // A plain NOT NULL pk column: NOT_NULL | PRI_KEY.
    let metas = vec![
        ColMeta {
            table: "t".into(),
            name: "id".into(),
            sql_type: SqlType::Int,
            nullable: false,
            primary: true,
        },
        // Nullable unkeyed column: no flags overclaimed.
        ColMeta::computed("t", "v", SqlType::VarChar),
    ];
    let cols = colmetas_to_columns(&metas);
    assert_eq!(
        cols[0].colflags,
        ColumnFlags::NOT_NULL_FLAG | ColumnFlags::PRI_KEY_FLAG
    );
    assert_eq!(cols[1].colflags, ColumnFlags::empty());

    // NOT NULL without a key, and a nullable primary (the DUPLICATE
    // model records a "pk" that is not a key) -- each flag maps alone.
    let metas = vec![
        ColMeta {
            table: "t".into(),
            name: "n".into(),
            sql_type: SqlType::Int,
            nullable: false,
            primary: false,
        },
        ColMeta {
            table: "t".into(),
            name: "k".into(),
            sql_type: SqlType::VarChar,
            nullable: true,
            primary: true,
        },
    ];
    let cols = colmetas_to_columns(&metas);
    assert_eq!(cols[0].colflags, ColumnFlags::NOT_NULL_FLAG);
    assert_eq!(cols[1].colflags, ColumnFlags::PRI_KEY_FLAG);
}

#[test]
fn colmetas_build_columns_in_order() {
    let metas = vec![
        ColMeta {
            table: "users".into(),
            name: "id".into(),
            sql_type: SqlType::Int,
            nullable: false,
            primary: true,
        },
        ColMeta::computed("", "count(*)", SqlType::Double),
    ];
    let cols = colmetas_to_columns(&metas);
    assert_eq!(cols.len(), 2);
    assert_eq!(cols[0].table, "users");
    assert_eq!(cols[1].table, "");
    assert_eq!(cols[1].coltype, ColumnType::MYSQL_TYPE_DOUBLE);
}

#[test]
fn placeholder_columns_are_untyped_markers() {
    let cols = placeholder_columns(2);
    assert_eq!(cols.len(), 2);
    assert!(cols.iter().all(|c| c.column == "?"));
}
