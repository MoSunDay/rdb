//! Client-side optional binary framing (`application/x-rdb-bin`, `RDBB` v1)
//! for `rdb-sql-client` UDS transport with transparent JSON fallback (`17-5`).

use rdb::sql::hrana::bin_codec::{
    decode_pipeline_resp, encode_pipeline_req, CONTENT_TYPE_RDB_BIN, MAGIC,
};
use rdb::sql::hrana::proto::{PipelineReq, PipelineResp};

use crate::hrana_http_codec::decode_hrana_http_typed;
use crate::types::RdbError;

pub const RDB_BIN_CONTENT_TYPE: &str = CONTENT_TYPE_RDB_BIN;

/// Encode a `PipelineReq` into compact `RDBB` v1 binary bytes (zero JSON).
#[inline]
pub fn encode_uds_pipeline_req(req: &PipelineReq) -> Vec<u8> {
    encode_pipeline_req(req)
}

/// Decode a `PipelineResp` automatically detecting `RDBB` v1 binary framing or
/// transparently falling back to JSON for legacy servers.
pub fn decode_pipeline_resp_auto(status: u16, body: &[u8]) -> Result<PipelineResp, RdbError> {
    if (200..300).contains(&status) && body.len() >= 4 && &body[..4] == MAGIC {
        return decode_pipeline_resp(body).map_err(RdbError::Protocol);
    }
    decode_hrana_http_typed(status, body)
}


/// Synchronous persistent `RDBP` v1 binary UnixSocket connection (`17-5`).
/// Eliminates Tokio `block_on` thread-hopping, HTTP/1.1 header framing, and JSON
/// for C-ABI / sync `rdb-sqlite-proxy` calls over `unix://`.
#[cfg(unix)]
pub struct SyncUdsRdbpConn {
    path: std::path::PathBuf,
    token: String,
    database: Option<String>,
    stream: Option<std::os::unix::net::UnixStream>,
    req_buf: Vec<u8>,
    resp_buf: Vec<u8>,
}

#[cfg(unix)]
impl SyncUdsRdbpConn {
    pub fn new(path: std::path::PathBuf, token: String, database: Option<String>) -> Self {
        Self {
            path,
            token,
            database,
            stream: None,
            req_buf: Vec::with_capacity(512),
            resp_buf: Vec::with_capacity(512),
        }
    }

    pub fn close_stream(&mut self) {
        self.stream = None;
    }

    pub fn send_pipeline(&mut self, req: &PipelineReq) -> Result<PipelineResp, RdbError> {
        use std::io::{Read, Write};
        let rdbb = encode_pipeline_req(req);
        let tok_b = self.token.as_bytes();
        let db_b = self.database.as_deref().unwrap_or("").as_bytes();
        let payload_len = 2 + tok_b.len() + 2 + db_b.len() + rdbb.len();

        self.req_buf.clear();
        self.req_buf.reserve(8 + payload_len);
        self.req_buf.extend_from_slice(b"RDBP");
        self.req_buf.extend_from_slice(&(payload_len as u32).to_le_bytes());
        self.req_buf.extend_from_slice(&(tok_b.len() as u16).to_le_bytes());
        self.req_buf.extend_from_slice(tok_b);
        self.req_buf.extend_from_slice(&(db_b.len() as u16).to_le_bytes());
        self.req_buf.extend_from_slice(db_b);
        self.req_buf.extend_from_slice(&rdbb);

        for attempt in 0..2 {
            let mut stream = match self.stream.take() {
                Some(s) => s,
                None => {
                    let s = std::os::unix::net::UnixStream::connect(&self.path)
                        .map_err(|e| RdbError::Io(format!("unix connect {:?}: {e}", self.path)))?;
                    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(30)));
                    let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(30)));
                    s
                }
            };
            let io_res: std::io::Result<(u16, usize)> = (|| {
                stream.write_all(&self.req_buf)?;
                let mut hdr = [0u8; 10];
                stream.read_exact(&mut hdr)?;
                if &hdr[..4] != b"RDBP" {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "bad RDBP reply magic",
                    ));
                }
                let status = u16::from_le_bytes([hdr[4], hdr[5]]);
                let body_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                if body_len > 16 * 1024 * 1024 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "RDBP reply too large",
                    ));
                }
                self.resp_buf.resize(body_len, 0);
                if body_len > 0 {
                    stream.read_exact(&mut self.resp_buf)?;
                }
                Ok((status, body_len))
            })();
            match io_res {
                Ok((status, _)) => {
                    self.stream = Some(stream);
                    return decode_pipeline_resp_auto(status, &self.resp_buf);
                }
                Err(_) if attempt == 0 => continue,
                Err(e) => return Err(RdbError::Io(format!("unix RDBP io: {e}"))),
            }
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdb::sql::hrana::proto::{
        ColMetaResp, HranaError, HranaValue, StmtReq, StmtResult, StreamReq, StreamResp,
        StreamResult,
    };

    #[test]
    fn binary_req_and_resp_roundtrip_all_value_types() {
        let req = PipelineReq {
            baton: Some("b-123".into()),
            requests: vec![
                StreamReq::Execute {
                    stmt: StmtReq {
                        sql: Some("SELECT ?, ?, ?, ?, ?".into()),
                        args: vec![
                            HranaValue::Null,
                            HranaValue::Integer { value: -42 },
                            HranaValue::Float { value: 3.125 },
                            HranaValue::Text { value: "hello".into() },
                            HranaValue::Blob { base64: vec![0, 1, 2, 255] },
                        ],
                        ..Default::default()
                    },
                },
                StreamReq::Close,
            ],
        };
        let encoded = encode_uds_pipeline_req(&req);
        assert_eq!(&encoded[..4], MAGIC);
        let decoded = rdb::sql::hrana::bin_codec::decode_pipeline_req(&encoded).unwrap();
        assert_eq!(decoded.baton, req.baton);
        assert_eq!(decoded.requests.len(), 2);

        let resp = PipelineResp {
            baton: Some("b-456".into()),
            base_url: None,
            results: vec![
                StreamResult::Ok {
                    response: StreamResp::Execute {
                        result: StmtResult {
                            cols: vec![ColMetaResp { name: Some("v".into()), decltype: Some("BLOB".into()) }],
                            rows: vec![vec![HranaValue::Blob { base64: vec![9, 8, 7] }]],
                            affected_row_count: 1,
                            last_insert_rowid: Some("77".into()),
                            ..Default::default()
                        },
                    },
                },
                StreamResult::Error {
                    error: HranaError { code: "SQLITE_BUSY".into(), message: "busy".into() },
                },
            ],
        };
        let resp_bytes = rdb::sql::hrana::bin_codec::encode_pipeline_resp(&resp);
        let out = decode_pipeline_resp_auto(200, &resp_bytes).unwrap();
        assert_eq!(out.baton.as_deref(), Some("b-456"));
        assert_eq!(out.results.len(), 2);

        // Transparent JSON fallback
        let json_bytes = serde_json::to_vec(&resp).unwrap();
        let out_j = decode_pipeline_resp_auto(200, &json_bytes).unwrap();
        assert_eq!(out_j.baton.as_deref(), Some("b-456"));
    }
}
