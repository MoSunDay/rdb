//! Hrana HTTP v2/v3 JSON wire data definitions (`10-4` T16: bidirectional
//! strongly-typed `Serialize`/`Deserialize` shared by server and client,
//! eliminating intermediate `serde_json::Value` trees).

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::codec::{base64_decode, base64_encode};

/// Top-level `POST /v2/pipeline` & `POST /v3/pipeline` request body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineReq {
    #[serde(default)]
    pub baton: Option<String>,
    pub requests: Vec<StreamReq>,
}

/// Top-level `POST /v2/pipeline` & `POST /v3/pipeline` response body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineResp {
    #[serde(default)]
    pub baton: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub results: Vec<StreamResult>,
}

/// One request inside a Hrana pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamReq {
    Execute {
        stmt: StmtReq,
    },
    Batch {
        batch: BatchReq,
    },
    Sequence {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sql: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sql_id: Option<i32>,
    },
    Describe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sql: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sql_id: Option<i32>,
    },
    StoreSql {
        sql_id: i32,
        sql: String,
    },
    CloseSql {
        sql_id: i32,
    },
    GetAutocommit,
    Close,
}

/// Statement specification for `execute` and `batch` steps.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StmtReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<HranaValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_args: Vec<NamedArg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub want_rows: Option<bool>,
}

/// One named parameter binding (`:name` / `@name` / `$name`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamedArg {
    pub name: String,
    pub value: HranaValue,
}

/// Conditional statement batch payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchReq {
    pub steps: Vec<BatchStep>,
}

/// One step in a Hrana `batch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<BatchCond>,
    pub stmt: StmtReq,
}

/// Step execution predicate (Hrana v2 + v3 `is_autocommit`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BatchCond {
    Ok { step: u32 },
    Error { step: u32 },
    Not { cond: Box<BatchCond> },
    And { conds: Vec<BatchCond> },
    Or { conds: Vec<BatchCond> },
    IsAutocommit,
}

/// Hrana wire typed value: `integer` encodes as decimal string for JS 64-bit
/// precision (stack-formatted, zero heap alloc) and decodes flexibly from
/// string or integer; `blob` uses RFC 4648 standard base64.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HranaValue {
    Null,
    Integer {
        #[serde(
            serialize_with = "serialize_i64_str",
            deserialize_with = "deserialize_i64_flex"
        )]
        value: i64,
    },
    Float {
        value: f64,
    },
    Text {
        value: String,
    },
    Blob {
        #[serde(serialize_with = "serialize_b64", deserialize_with = "deserialize_b64")]
        base64: Vec<u8>,
    },
}

/// Per-request outcome wrapper in `PipelineResp.results`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamResult {
    Ok { response: StreamResp },
    Error { error: HranaError },
}

/// Success response payload for one `StreamReq`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamResp {
    Execute { result: StmtResult },
    Batch { result: BatchResult },
    Sequence,
    Describe { result: DescribeResult },
    StoreSql,
    CloseSql,
    GetAutocommit { is_autocommit: bool },
    Close,
}

/// Column header inside `StmtResult` and `DescribeResult`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ColMetaResp {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub decltype: Option<String>,
}

/// Execution output for a single statement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StmtResult {
    #[serde(default)]
    pub cols: Vec<ColMetaResp>,
    #[serde(default)]
    pub rows: Vec<Vec<HranaValue>>,
    #[serde(default)]
    pub affected_row_count: u64,
    #[serde(default)]
    pub last_insert_rowid: Option<String>,
    #[serde(default)]
    pub replication_index: Option<String>,
    #[serde(default)]
    pub rows_read: u64,
    #[serde(default)]
    pub rows_written: u64,
    #[serde(default)]
    pub query_duration_ms: f64,
}

/// Output of a conditional `batch` request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchResult {
    #[serde(default)]
    pub step_results: Vec<Option<StmtResult>>,
    #[serde(default)]
    pub step_errors: Vec<Option<HranaError>>,
}

/// Parameter metadata returned by `describe`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeParam {
    #[serde(default)]
    pub name: Option<String>,
}

/// Result payload of a `describe` request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DescribeResult {
    #[serde(default)]
    pub params: Vec<DescribeParam>,
    #[serde(default)]
    pub cols: Vec<ColMetaResp>,
    #[serde(default)]
    pub is_explain: bool,
    #[serde(default)]
    pub is_readonly: bool,
}

/// Structured Hrana error payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HranaError {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub code: String,
}

/// Build a [`HranaError`] with code and message.
pub fn hrana_err(code: &str, msg: &str) -> HranaError {
    HranaError {
        message: msg.to_string(),
        code: code.to_string(),
    }
}

fn serialize_i64_str<S: Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    let neg = *v < 0;
    let mut n = v.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    let text = std::str::from_utf8(&buf[pos..]).expect("ascii digits");
    s.serialize_str(text)
}

fn deserialize_i64_flex<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    struct FlexI64;
    impl Visitor<'_> for FlexI64 {
        type Value = i64;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a 64-bit integer or decimal integer string")
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<i64, E> {
            Ok(v)
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<i64, E> {
            i64::try_from(v).map_err(|_| E::custom("integer out of i64 range"))
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<i64, E> {
            v.trim()
                .parse::<i64>()
                .map_err(|e| E::custom(format!("invalid integer '{v}': {e}")))
        }
    }
    d.deserialize_any(FlexI64)
}

fn serialize_b64<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&base64_encode(v))
}

fn deserialize_b64<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let raw = String::deserialize(d)?;
    base64_decode(&raw).map_err(de::Error::custom)
}
