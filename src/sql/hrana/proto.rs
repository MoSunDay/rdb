//! Hrana HTTP v2/v3 JSON wire data definitions (pure data structs/enums).

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::codec::{base64_decode, base64_encode};

/// Top-level `POST /v2/pipeline` & `POST /v3/pipeline` request body.
#[derive(Debug, Clone, Deserialize)]
pub struct PipelineReq {
    #[serde(default)]
    pub baton: Option<String>,
    pub requests: Vec<StreamReq>,
}

/// Top-level `POST /v2/pipeline` & `POST /v3/pipeline` response body.
#[derive(Debug, Clone, Serialize)]
pub struct PipelineResp {
    pub baton: Option<String>,
    pub base_url: Option<String>,
    pub results: Vec<StreamResult>,
}

/// One request inside a Hrana pipeline.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamReq {
    Execute {
        stmt: StmtReq,
    },
    Batch {
        batch: BatchReq,
    },
    Sequence {
        #[serde(default)]
        sql: Option<String>,
        #[serde(default)]
        sql_id: Option<i32>,
    },
    Describe {
        #[serde(default)]
        sql: Option<String>,
        #[serde(default)]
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
#[derive(Debug, Clone, Deserialize)]
pub struct StmtReq {
    #[serde(default)]
    pub sql: Option<String>,
    #[serde(default)]
    pub sql_id: Option<i32>,
    #[serde(default)]
    pub args: Vec<HranaValue>,
    #[serde(default)]
    pub named_args: Vec<NamedArg>,
    #[serde(default)]
    pub want_rows: Option<bool>,
}

/// One named parameter binding (`:name` / `@name` / `$name`).
#[derive(Debug, Clone, Deserialize)]
pub struct NamedArg {
    pub name: String,
    pub value: HranaValue,
}

/// Conditional statement batch payload.
#[derive(Debug, Clone, Deserialize)]
pub struct BatchReq {
    pub steps: Vec<BatchStep>,
}

/// One step in a Hrana `batch`.
#[derive(Debug, Clone, Deserialize)]
pub struct BatchStep {
    #[serde(default)]
    pub condition: Option<BatchCond>,
    pub stmt: StmtReq,
}

/// Step execution predicate (Hrana v2 + v3 `is_autocommit`).
#[derive(Debug, Clone, Deserialize)]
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
/// precision and decodes flexibly from string or integer; `blob` uses RFC 4648
/// standard base64.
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
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamResult {
    Ok { response: StreamResp },
    Error { error: HranaError },
}

/// Success response payload for one `StreamReq`.
#[derive(Debug, Clone, Serialize)]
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
#[derive(Debug, Clone, Serialize)]
pub struct ColMetaResp {
    pub name: Option<String>,
    pub decltype: Option<String>,
}

/// Execution output for a single statement.
#[derive(Debug, Clone, Serialize)]
pub struct StmtResult {
    pub cols: Vec<ColMetaResp>,
    pub rows: Vec<Vec<HranaValue>>,
    pub affected_row_count: u64,
    pub last_insert_rowid: Option<String>,
    pub replication_index: Option<String>,
    pub rows_read: u64,
    pub rows_written: u64,
    pub query_duration_ms: f64,
}

/// Output of a conditional `batch` request.
#[derive(Debug, Clone, Serialize)]
pub struct BatchResult {
    pub step_results: Vec<Option<StmtResult>>,
    pub step_errors: Vec<Option<HranaError>>,
}

/// Parameter metadata returned by `describe`.
#[derive(Debug, Clone, Serialize)]
pub struct DescribeParam {
    pub name: Option<String>,
}

/// Output of a `describe` request.
#[derive(Debug, Clone, Serialize)]
pub struct DescribeResult {
    pub params: Vec<DescribeParam>,
    pub cols: Vec<ColMetaResp>,
    pub is_explain: bool,
    pub is_readonly: bool,
}

/// Structured Hrana error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HranaError {
    pub message: String,
    pub code: String,
}

/// Construct a [`HranaError`] with code and message.
pub fn hrana_err(code: &str, msg: &str) -> HranaError {
    HranaError {
        message: msg.to_string(),
        code: code.to_string(),
    }
}

fn serialize_i64_str<S: Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&v.to_string())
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
