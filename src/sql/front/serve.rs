//! MySQL listener: TCP accept loop + per-connection shim runner.
//!
//! Mirrors `resp::serve` (one task per connection, 10ms backoff on accept
//! errors). Each connection splits its socket, builds a [`SqlShim`] and
//! hands both halves to `AsyncMysqlIntermediary::run_with_options`, which
//! owns the whole packet loop; this module never touches MySQL packets
//! itself.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use opensrv_mysql::AsyncMysqlIntermediary;
use tokio::io::{AsyncRead, BufWriter, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

use crate::state::Shared;

use super::shim::{intermediary_options, new_shim};

/// Bind a TCP listener on `addr`. Same contract and error text as
/// `resp::bind` ("listen <addr> failed: <err>") so startup output stays
/// uniform.
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Configured login user; an empty `mysql_user` means "root", like the
/// MySQL server default.
pub fn effective_user(mysql_user: &str) -> String {
    if mysql_user.is_empty() {
        "root".to_string()
    } else {
        mysql_user.to_string()
    }
}

/// Accept loop: one task per connection. Accept errors are skipped with a
/// 10ms backoff (same policy as `resp::serve`). Accepted sockets get
/// `TCP_NODELAY`: every result-set packet is its own `write_all`, so with
/// Nagle on, packet #2 waits for the client's delayed ACK of packet #1
/// (~40ms per result set on loopback, measured in batch-14 R5).
const MAX_MYSQL_CONNS: usize = 1024;

pub async fn serve(listener: TcpListener, shared: Arc<Shared>) -> ! {
    let user = effective_user(&shared.conf.mysql_user);
    let password = shared.conf.mysql_password.clone();
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_MYSQL_CONNS));
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    continue;
                };
                sock.set_nodelay(true).ok();
                let shared = shared.clone();
                let user = user.clone();
                let password = password.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(sock, shared, user, password).await;
                });
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        }
    }
}

/// Drive one connection to completion (handshake, queries, disconnect).
/// Connection-level errors (failed auth, reset peer, malformed packet)
/// are logged and dropped: the listener outlives every connection.
async fn handle_conn(sock: TcpStream, shared: Arc<Shared>, user: String, password: String) {
    // Peer host for the session identity (`USER()` renders user@host);
    // an unresolvable peer (already-closed socket) falls back to
    // "unknown" rather than failing the connection.
    let peer_host = sock
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let (read_half, write_half) = sock.into_split();
    let framed_read = SinglePacketReader::new(read_half);
    let buffered_write = BufWriter::with_capacity(64 * 1024, write_half);
    let shim = new_shim::<BufWriter<tokio::net::tcp::OwnedWriteHalf>>(
        Arc::clone(&shared),
        user,
        password,
        conn_seed(),
        peer_host,
    );
    let sess = shim.session_handle();
    let opts = intermediary_options();
    if let Err(e) =
        AsyncMysqlIntermediary::run_with_options(shim, framed_read, buffered_write, &opts).await
    {
        eprintln!("[mysql] connection ended with error: {e}");
    }
    // Connection end: a client that just drops the socket may leave a
    // BEGIN's snapshot registered; release it so the GC watermark never
    // pins on a dead session (staged writes die with it -- nothing was
    // written to the store).
    // Turso sessions need no mirroring cleanup: the pinned engine
    // connection (`sess.turso`) drops together with this session
    // handle and the engine rolls back any open transaction on close.
    let mut sess = sess.lock().await;
    if let Some(txn) = sess.txn.take() {
        crate::sql::tx::rollback(&shared.sql_ts, txn);
    }
}

/// Seed for a new connection's scramble: wall-clock nanos mixed with a
/// process-wide counter, so simultaneous connections on restarts still
/// get distinct salts.
fn conn_seed() -> u64 {
    static CONNS: AtomicU64 = AtomicU64::new(0);
    let n = CONNS.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smoke: the accept loop survives bare connect-and-drop clients
    /// (e2e protocol behavior lives in tests/sql/sql_e2e.rs).
    #[tokio::test]
    async fn serve_accepts_bare_connections() {
        let shared = Arc::new(crate::state::testutil::shared_with(
            crate::state::testutil::test_config(),
        ));
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(serve(listener, shared));

        let first = TcpStream::connect(addr).await.expect("connect 1");
        drop(first);
        // The loop must still be alive after the first conn's EOF path.
        let second = TcpStream::connect(addr).await.expect("connect 2");
        drop(second);
        // Let the spawned handlers run through their error paths.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[test]
    fn bind_error_text_matches_resp_style() {
        let err = bind("999.999.999.999:99").unwrap_err();
        assert!(
            err.starts_with("listen 999.999.999.999:99 failed: "),
            "{err}"
        );
    }

    #[test]
    fn empty_mysql_user_defaults_to_root() {
        assert_eq!(effective_user(""), "root");
        assert_eq!(effective_user("alice"), "alice");
    }

    #[test]
    fn conn_seed_is_fresh_per_call() {
        let a = conn_seed();
        let b = conn_seed();
        assert_ne!(a, b);
    }
}

/// Frame-bounded `AsyncRead` wrapper around the MySQL TCP read half.
///
/// Workaround for a use-after-free in `opensrv-mysql 0.7.0`
/// (`PacketReader::next_async`, `packet_reader.rs:132-141`): when a single
/// `read()` returns bytes belonging to more than one MySQL wire frame
/// (e.g. pipelined `COM_STMT_CLOSE` + `COM_STMT_PREPARE` during driver
/// statement-cache eviction), `opensrv-mysql` replaces `self.bytes` with
/// `rest.to_vec()` while the returned `Packet<'_>` still borrows the old
/// buffer via `slice::from_raw_parts`, corrupting the parsed command.
///
/// By buffering reads internally and never delivering bytes past the end of
/// the current MySQL wire frame (`4 + payload_len`), `opensrv-mysql` always
/// sees `rest.len() == 0` and never triggers the UAF branch.
struct SinglePacketReader<R> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    frame_remaining: Option<usize>,
}

impl<R> SinglePacketReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: vec![0u8; 8192],
            pos: 0,
            filled: 0,
            frame_remaining: None,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for SinglePacketReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        loop {
            let avail = this.filled - this.pos;

            // Mid-frame: deliver up to the end of the current MySQL wire frame.
            if let Some(rem) = this.frame_remaining {
                if avail > 0 {
                    let take = out.remaining().min(avail).min(rem);
                    out.put_slice(&this.buf[this.pos..this.pos + take]);
                    this.pos += take;
                    this.frame_remaining = if take == rem { None } else { Some(rem - take) };
                    return Poll::Ready(Ok(()));
                }
            } else if avail >= 4 {
                // Start of a new MySQL wire frame: 3-byte LE payload length + 1-byte seq.
                let payload_len = u32::from_le_bytes([
                    this.buf[this.pos],
                    this.buf[this.pos + 1],
                    this.buf[this.pos + 2],
                    0,
                ]) as usize;
                let total_frame = 4 + payload_len;
                let take = out.remaining().min(avail).min(total_frame);
                out.put_slice(&this.buf[this.pos..this.pos + take]);
                this.pos += take;
                this.frame_remaining = if take == total_frame {
                    None
                } else {
                    Some(total_frame - take)
                };
                return Poll::Ready(Ok(()));
            }

            // Need more bytes from the underlying TCP stream.
            if this.pos > 0 {
                if avail > 0 {
                    this.buf.copy_within(this.pos..this.filled, 0);
                }
                this.pos = 0;
                this.filled = avail;
            }
            let mut rb = ReadBuf::new(&mut this.buf[this.filled..]);
            match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {
                    let n = rb.filled().len();
                    if n == 0 {
                        // EOF: flush any trailing partial (<4B) bytes so opensrv reports UnexpectedEof.
                        if this.filled > this.pos {
                            let take = out.remaining().min(this.filled - this.pos);
                            out.put_slice(&this.buf[this.pos..this.pos + take]);
                            this.pos += take;
                        }
                        return Poll::Ready(Ok(()));
                    }
                    this.filled += n;
                }
            }
        }
    }
}

#[cfg(test)]
mod frame_reader_tests {
    use super::SinglePacketReader;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn single_packet_reader_never_crosses_mysql_frame_boundary() {
        // Two MySQL frames concatenated in one slice:
        // frame 1 = 5-byte payload (e.g. COM_STMT_CLOSE), frame 2 = 3-byte payload.
        let mut wire = Vec::new();
        wire.extend_from_slice(&[5, 0, 0, 0, 0x19, 1, 0, 0, 0]);
        wire.extend_from_slice(&[3, 0, 0, 0, 0x16, b'S', b'1']);

        let mut reader = SinglePacketReader::new(&wire[..]);
        let mut buf = [0u8; 64];
        let n1 = reader.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n1], &[5, 0, 0, 0, 0x19, 1, 0, 0, 0]);
        let n2 = reader.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n2], &[3, 0, 0, 0, 0x16, b'S', b'1']);
        let n3 = reader.read(&mut buf).await.unwrap();
        assert_eq!(n3, 0);
    }
}
