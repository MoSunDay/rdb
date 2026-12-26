//! Pipelined 256 KiB streaming I/O for large S3 objects (`>= 256 KiB`) (`19-4`).
//!
//! - Streaming GET / Range GET (`stream_file_to_sock`): single `spawn_blocking`
//!   reader overlaps 256 KiB `pread`/sequential reads with async TCP `write_all`
//!   using a recycled 2-buffer ring (`<= 512 KiB/conn` peak memory), coalescing
//!   HTTP headers + the first chunk in one `writev` (`write_two_slices`).
//! - Streaming PUT (`stream_fixed_to_file`): async TCP 256 KiB reads overlap
//!   with a single `spawn_blocking` writer computing running `Md5::update` +
//!   `write_all` + final `sync_data()` on the same fd (`<= 512 KiB/conn` peak).

use std::fs::File;
use std::io::{self, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

/// Streaming block size (`256 KiB`); 2-buffer ring caps peak memory at `<= 512 KiB/conn`.
pub(crate) const STREAM_CHUNK: usize = 256 * 1024;

/// Vectored two-slice write helper shared with `http.rs`.
pub(crate) async fn write_two_slices(
    sock: &mut TcpStream,
    a: &[u8],
    b: &[u8],
) -> io::Result<()> {
    let mut off_a = 0usize;
    let mut off_b = 0usize;
    while off_a < a.len() || off_b < b.len() {
        let n = if off_a < a.len() && off_b < b.len() {
            let bufs = [IoSlice::new(&a[off_a..]), IoSlice::new(&b[off_b..])];
            sock.write_vectored(&bufs).await?
        } else if off_a < a.len() {
            sock.write(&a[off_a..]).await?
        } else {
            sock.write(&b[off_b..]).await?
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write response",
            ));
        }
        let take_a = n.min(a.len() - off_a);
        off_a += take_a;
        off_b += n - take_a;
    }
    Ok(())
}

/// Stream HTTP response headers + `[offset, offset + len)` of a regular file.
///
/// Small files (`<= STREAM_CHUNK`) read in a single `spawn_blocking` hop and
/// ship headers + body in one `writev`. Larger files pipeline 256 KiB reads
/// against TCP writes with a recycled 2-buffer ring (`<= 512 KiB` peak RAM).
pub(crate) async fn stream_file_to_sock(
    sock: &mut TcpStream,
    head: &[u8],
    path: &Path,
    offset: u64,
    len: u64,
    write_timeout: Duration,
) -> io::Result<()> {
    let path_buf: PathBuf = path.to_path_buf();
    if len == 0 {
        // Still validate regular file before replying.
        let p = path_buf.clone();
        tokio::task::spawn_blocking(move || validate_regular_file(&p))
            .await
            .map_err(join_err)??;
        return write_all_timed(sock, head, write_timeout).await;
    }

    if len <= STREAM_CHUNK as u64 {
        let p = path_buf.clone();
        let want = len as usize;
        let data = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
            validate_regular_file(&p)?;
            let mut file = File::open(&p)?;
            if offset > 0 {
                file.seek(SeekFrom::Start(offset))?;
            }
            let mut buf = vec![0u8; want];
            let n = read_up_to(&mut file, &mut buf)?;
            buf.truncate(n);
            Ok(buf)
        })
        .await
        .map_err(join_err)??;
        return tokio::time::timeout(write_timeout, write_two_slices(sock, head, &data))
            .await
            .map_err(|_| timed_out("write timed out"))?;
    }

    // Double-buffered 256 KiB pipeline: max 2 buffers alive (`<= 512 KiB`).
    let (data_tx, mut data_rx) = mpsc::channel::<io::Result<Vec<u8>>>(1);
    let (free_tx, mut free_rx) = mpsc::channel::<Vec<u8>>(2);
    let _ = free_tx.try_send(Vec::with_capacity(STREAM_CHUNK));
    let _ = free_tx.try_send(Vec::with_capacity(STREAM_CHUNK));

    let reader_task = tokio::task::spawn_blocking(move || {
        if let Err(e) = validate_regular_file(&path_buf) {
            let _ = data_tx.blocking_send(Err(e));
            return;
        }
        let mut file = match File::open(&path_buf) {
            Ok(f) => f,
            Err(e) => {
                let _ = data_tx.blocking_send(Err(e));
                return;
            }
        };
        if offset > 0 {
            if let Err(e) = file.seek(SeekFrom::Start(offset)) {
                let _ = data_tx.blocking_send(Err(e));
                return;
            }
        }
        let mut remaining = len;
        while remaining > 0 {
            let Some(mut buf) = free_rx.blocking_recv() else {
                break;
            };
            let want = (STREAM_CHUNK as u64).min(remaining) as usize;
            buf.resize(want, 0);
            match read_up_to(&mut file, &mut buf) {
                Ok(0) => break, // file truncated underneath us
                Ok(n) => {
                    buf.truncate(n);
                    remaining -= n as u64;
                    if data_tx.blocking_send(Ok(buf)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = data_tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });

    let mut head_sent = false;
    while let Some(chunk_res) = data_rx.recv().await {
        let mut chunk = chunk_res?;
        let res = if !head_sent {
            head_sent = true;
            tokio::time::timeout(write_timeout, write_two_slices(sock, head, &chunk))
                .await
                .map_err(|_| timed_out("write timed out"))
        } else {
            tokio::time::timeout(write_timeout, sock.write_all(&chunk))
                .await
                .map_err(|_| timed_out("write timed out"))
        };
        chunk.clear();
        let _ = free_tx.try_send(chunk);
        res??;
    }
    drop(free_tx);
    let _ = reader_task.await;
    if !head_sent {
        write_all_timed(sock, head, write_timeout).await?;
    }
    Ok(())
}

/// Stream a fixed-length PUT body (`len > 256 KiB`) into `tmp`, overlapping
/// async socket reads with a single `spawn_blocking` `Md5::update` + `write_all`
/// + final `sync_data()` task (`<= 512 KiB/conn` peak memory).
pub(crate) async fn stream_fixed_to_file(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    len: u64,
    tmp: &Path,
    body_timeout: Duration,
) -> io::Result<(String, [u8; 16])> {
    let deadline = tokio::time::Instant::now() + body_timeout;
    let tmp_path = tmp.to_path_buf();

    // 2-buffer ring (2 x 256 KiB = 512 KiB max) overlaps socket reads with MD5+write.
    let (data_tx, mut data_rx) = mpsc::channel::<Vec<u8>>(1);
    let (free_tx, mut free_rx) = mpsc::channel::<Vec<u8>>(2);
    let _ = free_tx.try_send(Vec::with_capacity(STREAM_CHUNK));
    let _ = free_tx.try_send(Vec::with_capacity(STREAM_CHUNK));

    let writer_task = tokio::task::spawn_blocking(move || -> io::Result<(String, [u8; 16])> {
        let mut file = File::create(&tmp_path)?;
        let mut hasher = Md5::new();
        while let Some(mut buf) = data_rx.blocking_recv() {
            hasher.update(&buf);
            file.write_all(&buf)?;
            buf.clear();
            let _ = free_tx.try_send(buf);
        }
        file.sync_data()?;
        let digest: [u8; 16] = hasher.finalize().into();
        let etag = format!("\"{}\"", hex::encode(digest));
        Ok((etag, digest))
    });

    let mut remaining = len;
    let mut read_err: Option<io::Error> = None;

    // Drain any already-buffered request bytes first.
    if !leftover.is_empty() && remaining > 0 {
        let take = leftover.len().min(remaining as usize);
        let mut off = 0usize;
        while off < take {
            let Some(mut buf) = free_rx.recv().await else {
                read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "s3 writer aborted"));
                break;
            };
            let chunk_n = (take - off).min(STREAM_CHUNK);
            buf.extend_from_slice(&leftover[off..off + chunk_n]);
            off += chunk_n;
            remaining -= chunk_n as u64;
            if data_tx.send(buf).await.is_err() {
                read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "s3 writer aborted"));
                break;
            }
        }
        leftover.drain(..take);
    }

    while remaining > 0 && read_err.is_none() {
        let Some(mut buf) = free_rx.recv().await else {
            read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "s3 writer aborted"));
            break;
        };
        let target = (STREAM_CHUNK as u64).min(remaining) as usize;
        buf.resize(target, 0);
        let mut filled = 0usize;
        while filled < target {
            match tokio::time::timeout_at(deadline, sock.read(&mut buf[filled..target])).await {
                Ok(Ok(0)) => {
                    read_err = Some(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated request body",
                    ));
                    break;
                }
                Ok(Ok(n)) => filled += n,
                Ok(Err(e)) => {
                    read_err = Some(e);
                    break;
                }
                Err(_) => {
                    read_err = Some(timed_out("body read timed out"));
                    break;
                }
            }
        }
        if read_err.is_some() {
            break;
        }
        buf.truncate(filled);
        remaining -= filled as u64;
        if data_tx.send(buf).await.is_err() {
            read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "s3 writer aborted"));
            break;
        }
    }

    drop(data_tx);
    let writer_res = writer_task.await.map_err(join_err)?;
    if let Some(e) = read_err {
        return Err(e);
    }
    writer_res
}

fn validate_regular_file(path: &Path) -> io::Result<()> {
    let md = std::fs::symlink_metadata(path)?;
    if !md.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to serve non-regular file",
        ));
    }
    Ok(())
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

async fn write_all_timed(sock: &mut TcpStream, bytes: &[u8], timeout: Duration) -> io::Result<()> {
    tokio::time::timeout(timeout, sock.write_all(bytes))
        .await
        .map_err(|_| timed_out("write timed out"))?
}

fn timed_out(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, msg)
}

fn join_err(e: tokio::task::JoinError) -> io::Error {
    io::Error::other(format!("s3 stream task failed: {e}"))
}
