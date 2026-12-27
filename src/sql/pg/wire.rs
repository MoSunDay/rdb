//! PostgreSQL v3 binary framing, startup/SSL negotiation, Cleartext & MD5
//! constant-time authentication, and backend message writers (pure functions).

use std::collections::HashMap;
use std::io::{self, Read};

use bytes::{BufMut, BytesMut};
use md5::{Digest, Md5};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::utils::ct_eq;

/// Hard per-message frame size cap (16 MiB) preventing OOM on malformed frames.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const SSL_REQUEST_CODE: u32 = 80_877_103;
const GSS_REQUEST_CODE: u32 = 80_877_104;
const CANCEL_REQUEST_CODE: u32 = 80_877_102;
const PROTOCOL_V3_0: u32 = 196_608;

/// Decoded client startup packet (pre-authentication phase).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupFrame {
    SslRequest,
    GssEncRequest,
    CancelRequest { pid: i32, secret: i32 },
    Startup { params: HashMap<String, String> },
    UnsupportedVersion(u32),
}

/// Decoded regular PGv3 frontend message (`tag` + payload without length header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientMsg {
    pub tag: u8,
    pub payload: Vec<u8>,
}

/// Column header metadata for a `RowDescription ('T')` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgColDesc {
    pub name: String,
    pub oid: i32,
    pub type_len: i16,
    pub format: i16,
}

/// Read one untagged startup packet (`[i32 len][i32 code][body]`) with strict
/// 16 MiB bound. Returns `Ok(None)` on clean EOF before any byte.
pub async fn read_startup<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<StartupFrame>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let total_len = u32::from_be_bytes(len_buf) as usize;
    if !(8..=MAX_FRAME_BYTES).contains(&total_len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid startup frame length {total_len}"),
        ));
    }
    let mut body = vec![0u8; total_len - 4];
    reader.read_exact(&mut body).await?;
    let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    match code {
        SSL_REQUEST_CODE if body.len() == 4 => Ok(Some(StartupFrame::SslRequest)),
        GSS_REQUEST_CODE if body.len() == 4 => Ok(Some(StartupFrame::GssEncRequest)),
        CANCEL_REQUEST_CODE if body.len() >= 12 => Ok(Some(StartupFrame::CancelRequest {
            pid: i32::from_be_bytes([body[4], body[5], body[6], body[7]]),
            secret: i32::from_be_bytes([body[8], body[9], body[10], body[11]]),
        })),
        PROTOCOL_V3_0 => Ok(Some(StartupFrame::Startup {
            params: parse_startup_params(&body[4..]),
        })),
        other => Ok(Some(StartupFrame::UnsupportedVersion(other))),
    }
}

/// Read one tagged PGv3 frontend message (`[u8 tag][i32 len][payload]`).
/// Returns `Ok(None)` on clean EOF.
pub async fn read_client_msg<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<ClientMsg>> {
    let mut head = [0u8; 5];
    let n = reader.read(&mut head[..1]).await?;
    if n == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut head[1..]).await?;
    let tag = head[0];
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(4..=MAX_FRAME_BYTES).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PG frame length {len} for tag 0x{tag:02x}"),
        ));
    }
    let mut payload = vec![0u8; len - 4];
    reader.read_exact(&mut payload).await?;
    Ok(Some(ClientMsg { tag, payload }))
}

/// Zero-allocation variant of [`read_client_msg`] reusing caller's `payload` buffer (`21-2`).
pub async fn read_client_msg_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    payload: &mut Vec<u8>,
) -> io::Result<Option<u8>> {
    let mut head = [0u8; 5];
    let n = reader.read(&mut head[..1]).await?;
    if n == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut head[1..]).await?;
    let tag = head[0];
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(4..=MAX_FRAME_BYTES).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PG frame length {len} for tag 0x{tag:02x}"),
        ));
    }
    let body = len - 4;
    payload.resize(body, 0);
    if body > 0 {
        reader.read_exact(payload).await?;
    }
    Ok(Some(tag))
}

/// Parse null-terminated `key\0value\0...\0` startup parameters.
pub fn parse_startup_params(buf: &[u8]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut pos = 0;
    while pos < buf.len() {
        let Some((k, next)) = read_cstr(buf, pos) else {
            break;
        };
        if k.is_empty() {
            break;
        }
        let Some((v, after)) = read_cstr(buf, next) else {
            break;
        };
        out.insert(k.to_string(), v.to_string());
        pos = after;
    }
    out
}

/// Read a NUL-terminated UTF-8 string starting at `pos`, returning `(str, next_pos)`.
pub fn read_cstr(buf: &[u8], pos: usize) -> Option<(&str, usize)> {
    let rel = buf.get(pos..)?.iter().position(|&b| b == 0)?;
    let s = std::str::from_utf8(&buf[pos..pos + rel]).ok()?;
    Some((s, pos + rel + 1))
}

/// Generate a 4-byte random salt for `AuthenticationMD5Password`.
pub fn random_salt() -> [u8; 4] {
    let mut salt = [0u8; 4];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut salt))
        .is_err()
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u32)
            .unwrap_or(0x5a5a_a5a5);
        salt = nanos.to_be_bytes();
    }
    salt
}

/// Standard PostgreSQL MD5 password digest:
/// `"md5" + hex(md5(hex(md5(password + user)) + salt))`.
pub fn md5_password_hash(user: &str, password: &str, salt: [u8; 4]) -> String {
    let mut h1 = Md5::new();
    h1.update(password.as_bytes());
    h1.update(user.as_bytes());
    let inner = hex::encode(h1.finalize());

    let mut h2 = Md5::new();
    h2.update(inner.as_bytes());
    h2.update(salt);
    format!("md5{}", hex::encode(h2.finalize()))
}

/// Constant-time password verification supporting both MD5-hashed (`md5<hex>`)
/// and Cleartext responses without short-circuit timing leaks.
pub fn verify_password(user: &str, expected: &str, salt: Option<[u8; 4]>, received: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let clear_ok = ct_eq(received.as_bytes(), expected.as_bytes());
    match salt {
        Some(s) => {
            let md5_expected = md5_password_hash(user, expected, s);
            let md5_ok = ct_eq(received.as_bytes(), md5_expected.as_bytes());
            md5_ok | clear_ok
        }
        None => clear_ok,
    }
}

pub async fn write_ssl_reject<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    w.write_all(b"N").await?;
    w.flush().await
}

pub async fn write_auth_ok<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'R', &0i32.to_be_bytes()).await
}

pub async fn write_auth_cleartext<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'R', &3i32.to_be_bytes()).await
}

pub async fn write_auth_md5<W: AsyncWrite + Unpin>(w: &mut W, salt: [u8; 4]) -> io::Result<()> {
    let mut buf = [0u8; 8];
    buf[..4].copy_from_slice(&5i32.to_be_bytes());
    buf[4..8].copy_from_slice(&salt);
    write_frame(w, b'R', &buf).await
}

pub async fn write_param_status<W: AsyncWrite + Unpin>(
    w: &mut W,
    key: &str,
    val: &str,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(key.len() + val.len() + 2);
    buf.extend_from_slice(key.as_bytes());
    buf.push(0);
    buf.extend_from_slice(val.as_bytes());
    buf.push(0);
    write_frame(w, b'S', &buf).await
}

pub async fn write_backend_key<W: AsyncWrite + Unpin>(
    w: &mut W,
    pid: i32,
    secret: i32,
) -> io::Result<()> {
    let mut buf = [0u8; 8];
    buf[..4].copy_from_slice(&pid.to_be_bytes());
    buf[4..8].copy_from_slice(&secret.to_be_bytes());
    write_frame(w, b'K', &buf).await
}

pub async fn write_ready_for_query<W: AsyncWrite + Unpin>(w: &mut W, status: u8) -> io::Result<()> {
    write_frame(w, b'Z', &[status]).await
}

pub async fn write_parse_complete<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'1', &[]).await
}

pub async fn write_bind_complete<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'2', &[]).await
}

pub async fn write_close_complete<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'3', &[]).await
}

pub async fn write_no_data<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'n', &[]).await
}

pub async fn write_empty_query<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b'I', &[]).await
}

pub async fn write_portal_suspended<W: AsyncWrite + Unpin>(w: &mut W) -> io::Result<()> {
    write_frame(w, b's', &[]).await
}

pub async fn write_command_complete<W: AsyncWrite + Unpin>(w: &mut W, tag: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(tag.len() + 1);
    buf.extend_from_slice(tag.as_bytes());
    buf.push(0);
    write_frame(w, b'C', &buf).await
}

pub async fn write_param_description<W: AsyncWrite + Unpin>(
    w: &mut W,
    oids: &[i32],
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2 + oids.len() * 4);
    buf.extend_from_slice(&(oids.len() as i16).to_be_bytes());
    for &oid in oids {
        buf.extend_from_slice(&oid.to_be_bytes());
    }
    write_frame(w, b't', &buf).await
}

pub async fn write_row_description<W: AsyncWrite + Unpin>(
    w: &mut W,
    cols: &[PgColDesc],
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2 + cols.len() * 28);
    buf.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for c in cols {
        buf.extend_from_slice(c.name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&0i32.to_be_bytes()); // table OID
        buf.extend_from_slice(&0i16.to_be_bytes()); // column attr num
        buf.extend_from_slice(&c.oid.to_be_bytes());
        buf.extend_from_slice(&c.type_len.to_be_bytes());
        buf.extend_from_slice(&(-1i32).to_be_bytes()); // type modifier
        buf.extend_from_slice(&c.format.to_be_bytes());
    }
    write_frame(w, b'T', &buf).await
}

pub async fn write_data_row<W: AsyncWrite + Unpin>(
    w: &mut W,
    cells: &[Option<Vec<u8>>],
) -> io::Result<()> {
    let payload_est: usize = cells
        .iter()
        .map(|c| 4 + c.as_ref().map_or(0, Vec::len))
        .sum();
    let mut buf = Vec::with_capacity(2 + payload_est);
    buf.extend_from_slice(&(cells.len() as i16).to_be_bytes());
    for cell in cells {
        match cell {
            None => buf.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(bytes) => {
                buf.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                buf.extend_from_slice(bytes);
            }
        }
    }
    write_frame(w, b'D', &buf).await
}

pub async fn write_error<W: AsyncWrite + Unpin>(
    w: &mut W,
    severity: &str,
    sqlstate: &str,
    message: &str,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(severity.len() * 2 + sqlstate.len() + message.len() + 12);
    for (field, val) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', sqlstate),
        (b'M', message),
    ] {
        buf.push(field);
        buf.extend_from_slice(val.as_bytes());
        buf.push(0);
    }
    buf.push(0);
    write_frame(w, b'E', &buf).await
}

/// Reusable `BytesMut` chunk flush threshold (`10-5` T18).
pub const PG_OUT_FLUSH_THRESHOLD: usize = 32 * 1024;

/// Append a `RowDescription ('T')` frame into reusable `buf` (zero intermediate Vec).
pub fn push_row_description(buf: &mut BytesMut, cols: &[PgColDesc]) {
    let start = buf.len();
    buf.put_u8(b'T');
    buf.put_u32(0);
    buf.put_i16(cols.len() as i16);
    for c in cols {
        buf.extend_from_slice(c.name.as_bytes());
        buf.put_u8(0);
        buf.put_i32(0);
        buf.put_i16(0);
        buf.put_i32(c.oid);
        buf.put_i16(c.type_len);
        buf.put_i32(-1);
        buf.put_i16(c.format);
    }
    let frame_len = (buf.len() - start - 1) as u32;
    buf[start + 1..start + 5].copy_from_slice(&frame_len.to_be_bytes());
}

/// Append one `DataRow ('D')` frame directly into reusable `buf` without allocating
/// per-row frame or cell-list `Vec`s (`10-5` T18).
pub fn push_data_row(buf: &mut BytesMut, row: &[crate::sql::storage::schema::Value], fmts: &[i16]) {
    use crate::sql::storage::schema::Value;
    let start = buf.len();
    buf.put_u8(b'D');
    buf.put_u32(0);
    buf.put_i16(row.len() as i16);
    for (i, val) in row.iter().enumerate() {
        let fmt = super::params::result_fmt_for(fmts, i);
        if fmt == 0 {
            match val {
                Value::Null => {
                    buf.put_i32(-1);
                    continue;
                }
                Value::Int(v) => {
                    let mut tmp = [0u8; 24];
                    let mut n = v.unsigned_abs();
                    let mut pos = tmp.len();
                    loop {
                        pos -= 1;
                        tmp[pos] = b'0' + (n % 10) as u8;
                        n /= 10;
                        if n == 0 {
                            break;
                        }
                    }
                    if *v < 0 {
                        pos -= 1;
                        tmp[pos] = b'-';
                    }
                    let slice = &tmp[pos..];
                    buf.put_i32(slice.len() as i32);
                    buf.extend_from_slice(slice);
                    continue;
                }
                Value::Str(s) => {
                    buf.put_i32(s.len() as i32);
                    buf.extend_from_slice(s.as_bytes());
                    continue;
                }
                Value::Bool(b) => {
                    buf.put_i32(1);
                    buf.put_u8(if *b { b't' } else { b'f' });
                    continue;
                }
                _ => {}
            }
        }
        match super::types::encode_pg_value(val, fmt) {
            None => buf.put_i32(-1),
            Some(bytes) => {
                buf.put_i32(bytes.len() as i32);
                buf.extend_from_slice(&bytes);
            }
        }
    }
    let frame_len = (buf.len() - start - 1) as u32;
    buf[start + 1..start + 5].copy_from_slice(&frame_len.to_be_bytes());
}

/// Append a `CommandComplete ('C')` frame directly into reusable `buf`.
pub fn push_command_complete(buf: &mut BytesMut, tag: &str) {
    let len = (4 + tag.len() + 1) as u32;
    buf.put_u8(b'C');
    buf.put_u32(len);
    buf.extend_from_slice(tag.as_bytes());
    buf.put_u8(0);
}

/// Append a `PortalSuspended ('s')` frame directly into reusable `buf`.
pub fn push_portal_suspended(buf: &mut BytesMut) {
    buf.put_u8(b's');
    buf.put_u32(4);
}

/// Append a `ParseComplete ('1')` frame into reusable `buf`.
pub fn push_parse_complete(buf: &mut BytesMut) {
    buf.extend_from_slice(&[b'1', 0, 0, 0, 4]);
}

/// Append a `BindComplete ('2')` frame into reusable `buf`.
pub fn push_bind_complete(buf: &mut BytesMut) {
    buf.extend_from_slice(&[b'2', 0, 0, 0, 4]);
}

/// Append a `CloseComplete ('3')` frame into reusable `buf`.
pub fn push_close_complete(buf: &mut BytesMut) {
    buf.extend_from_slice(&[b'3', 0, 0, 0, 4]);
}

/// Append a `NoData ('n')` frame into reusable `buf`.
pub fn push_no_data(buf: &mut BytesMut) {
    buf.extend_from_slice(&[b'n', 0, 0, 0, 4]);
}

/// Append a `ReadyForQuery ('Z')` frame into reusable `buf`.
pub fn push_ready_for_query(buf: &mut BytesMut, status: u8) {
    buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, status]);
}

/// Append a `ParameterDescription ('t')` frame into reusable `buf`.
pub fn push_param_description(buf: &mut BytesMut, oids: &[i32]) {
    let len = (4 + 2 + oids.len() * 4) as u32;
    buf.put_u8(b't');
    buf.put_u32(len);
    buf.put_i16(oids.len() as i16);
    for &oid in oids {
        buf.put_i32(oid);
    }
}

/// Append an `ErrorResponse ('E')` frame into reusable `buf`.
pub fn push_error(buf: &mut BytesMut, severity: &str, sqlstate: &str, message: &str) {
    let start = buf.len();
    buf.put_u8(b'E');
    buf.put_u32(0);
    for (field, val) in [(b'S', severity), (b'V', severity), (b'C', sqlstate), (b'M', message)] {
        buf.put_u8(field);
        buf.extend_from_slice(val.as_bytes());
        buf.put_u8(0);
    }
    buf.put_u8(0);
    let frame_len = (buf.len() - start - 1) as u32;
    buf[start + 1..start + 5].copy_from_slice(&frame_len.to_be_bytes());
}

/// Flush `buf` only when accumulated frames reach [`PG_OUT_FLUSH_THRESHOLD`].
pub async fn maybe_flush_out_buf<W: AsyncWrite + Unpin>(
    w: &mut W,
    buf: &mut BytesMut,
) -> io::Result<()> {
    if buf.len() >= PG_OUT_FLUSH_THRESHOLD {
        flush_out_buf(w, buf).await?;
    }
    Ok(())
}

/// Flush accumulated frames from `buf` to `w`, preserving allocated capacity.
pub async fn flush_out_buf<W: AsyncWrite + Unpin>(w: &mut W, buf: &mut BytesMut) -> io::Result<()> {
    if !buf.is_empty() {
        w.write_all(buf).await?;
        buf.clear();
    }
    Ok(())
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = (4 + payload.len()) as u32;
    let mut head = [0u8; 5];
    head[0] = tag;
    head[1..5].copy_from_slice(&len.to_be_bytes());
    w.write_all(&head).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    Ok(())
}
