//! AMQP 0-9-1 TCP listener, heartbeat loop, multi-channel frame assembly & method dispatch (04-4).

use std::collections::{BTreeMap, BTreeSet};
use std::io::IoSlice;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{self, UnboundedSender};

use super::broker::{self, AmqpRuntime};
use super::codec::{decode_frame, encode_heartbeat_frame, Frame};
use super::dispatch::{dispatch_method, finish_publish, PendingPublish};
use super::handshake::{self, ConnParams};
use super::methods::{decode_client_method, ClientMethod};
use super::methods_enc::{encode_connection_close, encode_empty_ok};
use super::{AmqpError, FRAME_END, PROTOCOL_HEADER, REPLY_FRAME_ERROR};
use crate::state::{self, Shared};

const MAX_AMQP_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Bind the AMQP 0-9-1 TCP listener.
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Accept loop for AMQP 0-9-1 connections over `StoragePort::LogPort` + `CF_MQ_META`.
pub async fn serve(listener: TcpListener, shared: Arc<Shared>) -> ! {
    let port = state::storage_port(&shared);
    let rt = broker::new_runtime_server(port);
    broker::publish_runtime(&rt);
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let _ = sock.set_nodelay(true);
                let rt_c = Arc::clone(&rt);
                let token = shared.conf.amqp_token.clone();
                tokio::spawn(async move {
                    handle_conn(sock, rt_c, token).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn read_raw_frame<R: AsyncReadExt + Unpin>(
    rd: &mut R,
    max_frame: usize,
) -> Result<Option<Frame>, AmqpError> {
    let mut hdr = [0u8; 7];
    match rd.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(_) => return Ok(None),
    }
    let kind = hdr[0];
    let channel = u16::from_be_bytes([hdr[1], hdr[2]]);
    let size = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
    if size > max_frame.max(MAX_AMQP_FRAME_BYTES) {
        return Err(super::conn_err(
            REPLY_FRAME_ERROR,
            "frame exceeds frame_max",
            0,
            0,
        ));
    }
    let mut payload = vec![0u8; size + 1];
    if rd.read_exact(&mut payload).await.is_err() {
        return Ok(None);
    }
    if payload[size] != FRAME_END {
        return Err(super::conn_err(
            REPLY_FRAME_ERROR,
            "invalid frame-end octet (expected 0xCE)",
            0,
            0,
        ));
    }
    payload.truncate(size);
    decode_frame(kind, channel, &payload)
        .map(Some)
        .map_err(|e| super::conn_err(REPLY_FRAME_ERROR, e, 0, 0))
}

async fn handle_conn(mut sock: TcpStream, rt: Arc<AmqpRuntime>, expected_token: String) {
    let mut proto = [0u8; 8];
    if sock.read_exact(&mut proto).await.is_err() {
        return;
    }
    if proto != PROTOCOL_HEADER {
        let _ = sock.write_all(&PROTOCOL_HEADER).await;
        return;
    }
    let params = match run_handshake(&mut sock, &expected_token).await {
        Some(p) => p,
        None => return,
    };
    let conn_id = broker::next_conn_id(&rt);
    let (rd_raw, mut wr) = sock.into_split();
    let mut rd = tokio::io::BufReader::with_capacity(64 * 1024, rd_raw);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let hb_secs = params.heartbeat_secs;
    let writer = tokio::spawn(async move {
        let mut hb = (hb_secs > 0).then(|| {
            let secs = (hb_secs / 2).max(1) as u64;
            tokio::time::interval(Duration::from_secs(secs))
        });
        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(32);
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(bytes) => {
                        batch.clear();
                        let mut queued_bytes = bytes.len();
                        batch.push(bytes);
                        while batch.len() < 32 && queued_bytes < 128 * 1024 {
                            match rx.try_recv() {
                                Ok(more) => {
                                    queued_bytes += more.len();
                                    batch.push(more);
                                }
                                Err(_) => break,
                            }
                        }
                        if write_vectored_batch(&mut wr, &batch).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = async {
                    if let Some(ref mut iv) = hb {
                        iv.tick().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if wr.write_all(&encode_heartbeat_frame()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut open_channels: BTreeSet<u16> = BTreeSet::new();
    let mut closing_channels: BTreeSet<u16> = BTreeSet::new();
    let mut pending: BTreeMap<u16, PendingPublish> = BTreeMap::new();
    let idle_limit = (hb_secs > 0).then(|| Duration::from_secs((hb_secs as u64) * 3));

    loop {
        let next = match idle_limit {
            Some(dur) => {
                match tokio::time::timeout(dur, read_raw_frame(&mut rd, params.frame_max as usize))
                    .await
                {
                    Ok(res) => res,
                    Err(_) => break,
                }
            }
            None => read_raw_frame(&mut rd, params.frame_max as usize).await,
        };
        let frame = match next {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(err) => {
                let _ = tx.send(encode_connection_close(
                    err.code,
                    &err.text,
                    err.class_id,
                    err.method_id,
                ));
                break;
            }
        };
        if !handle_frame(
            frame,
            conn_id,
            &params,
            &rt,
            &tx,
            &mut open_channels,
            &mut closing_channels,
            &mut pending,
        )
        .await
        {
            break;
        }
    }

    drop(tx);
    let _ = writer.await;
    broker::cleanup_connection(&rt, conn_id);
}

async fn run_handshake(sock: &mut TcpStream, expected_token: &str) -> Option<ConnParams> {
    if sock
        .write_all(&handshake::build_start_frame())
        .await
        .is_err()
    {
        return None;
    }
    let mut params = ConnParams::default();
    let mut authed = false;
    let mut tuned = false;
    loop {
        let frame = match read_raw_frame(sock, 131_072).await {
            Ok(Some(f)) => f,
            Ok(None) => return None,
            Err(e) => {
                let _ = sock
                    .write_all(&encode_connection_close(
                        e.code,
                        &e.text,
                        e.class_id,
                        e.method_id,
                    ))
                    .await;
                return None;
            }
        };
        let Frame::Method {
            channel: 0,
            class_id,
            method_id,
            args,
        } = frame
        else {
            continue;
        };
        let Ok(m) = decode_client_method(class_id, method_id, &args) else {
            return None;
        };
        match m {
            ClientMethod::ConnectionStartOk {
                mechanism,
                response,
            } => match handshake::verify_auth(&mechanism, &response, expected_token) {
                Ok(user) => {
                    params.user = user;
                    authed = true;
                    if sock
                        .write_all(&handshake::build_tune_frame())
                        .await
                        .is_err()
                    {
                        return None;
                    }
                }
                Err(e) => {
                    let _ = sock
                        .write_all(&encode_connection_close(
                            e.code,
                            &e.text,
                            e.class_id,
                            e.method_id,
                        ))
                        .await;
                    return None;
                }
            },
            ClientMethod::ConnectionTuneOk {
                channel_max,
                frame_max,
                heartbeat,
            } if authed => {
                let (ch, fm, hb) = handshake::negotiate_tune(channel_max, frame_max, heartbeat);
                params.channel_max = ch;
                params.frame_max = fm;
                params.heartbeat_secs = hb;
                tuned = true;
            }
            ClientMethod::ConnectionOpen { vhost } if authed && tuned => {
                params.vhost = handshake::normalize_vhost(&vhost);
                if sock
                    .write_all(&handshake::build_open_ok_frame())
                    .await
                    .is_err()
                {
                    return None;
                }
                return Some(params);
            }
            ClientMethod::ConnectionClose { .. } => {
                let _ = sock.write_all(&encode_empty_ok(0, 10, 51)).await;
                return None;
            }
            _ => return None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_frame(
    frame: Frame,
    conn_id: u64,
    params: &ConnParams,
    rt: &Arc<AmqpRuntime>,
    tx: &UnboundedSender<Vec<u8>>,
    open_channels: &mut BTreeSet<u16>,
    closing_channels: &mut BTreeSet<u16>,
    pending: &mut BTreeMap<u16, PendingPublish>,
) -> bool {
    match frame {
        Frame::Heartbeat => true,
        Frame::Header {
            channel,
            body_size,
            props,
            ..
        } => {
            if let Some(p) = pending.get_mut(&channel) {
                p.props = Some(*props);
                p.expected_size = body_size;
                if body_size == 0 {
                    if let Some(done) = pending.remove(&channel) {
                        finish_publish(
                            rt,
                            conn_id,
                            channel,
                            params.frame_max,
                            done,
                            tx,
                            open_channels,
                            closing_channels,
                        )
                        .await;
                    }
                }
            }
            true
        }
        Frame::Body { channel, payload } => {
            let ready = if let Some(p) = pending.get_mut(&channel) {
                p.body.extend_from_slice(&payload);
                p.body.len() as u64 >= p.expected_size
            } else {
                false
            };
            if ready {
                if let Some(done) = pending.remove(&channel) {
                    finish_publish(
                        rt,
                        conn_id,
                        channel,
                        params.frame_max,
                        done,
                        tx,
                        open_channels,
                        closing_channels,
                    )
                    .await;
                }
            }
            true
        }
        Frame::Method {
            channel,
            class_id,
            method_id,
            args,
        } => {
            let method = match decode_client_method(class_id, method_id, &args) {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(encode_connection_close(
                        REPLY_FRAME_ERROR,
                        &e,
                        class_id,
                        method_id,
                    ));
                    return false;
                }
            };
            dispatch_method(
                channel,
                method,
                conn_id,
                params,
                rt,
                tx,
                open_channels,
                closing_channels,
                pending,
            )
            .await
        }
    }
}

/// Zero-copy scatter-gather batch write for queued AMQP delivery/confirm frames (`21-5`).
async fn write_vectored_batch<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    frames: &[Vec<u8>],
) -> std::io::Result<()> {
    if frames.len() == 1 {
        return wr.write_all(&frames[0]).await;
    }
    let mut idx = 0usize;
    let mut off = 0usize;
    while idx < frames.len() {
        let mut slices = [IoSlice::new(&[]); 32];
        let mut cnt = 0usize;
        for (j, f) in frames[idx..].iter().enumerate().take(32) {
            let slice = if j == 0 { &f[off..] } else { f.as_slice() };
            if !slice.is_empty() {
                slices[cnt] = IoSlice::new(slice);
                cnt += 1;
            }
        }
        if cnt == 0 {
            break;
        }
        let n = wr.write_vectored(&slices[..cnt]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "amqp vectored write returned 0",
            ));
        }
        let mut rem = n;
        while idx < frames.len() && rem > 0 {
            let avail = frames[idx].len() - off;
            if rem >= avail {
                rem -= avail;
                idx += 1;
                off = 0;
            } else {
                off += rem;
                rem = 0;
            }
        }
    }
    Ok(())
}
