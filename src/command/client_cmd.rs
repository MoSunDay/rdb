//! `HELLO`, `AUTH` (post-auth), and `CLIENT` (`ID`/`SETNAME`/`GETNAME`/`INFO`/
//! `LIST`/`SETINFO`) handlers plus active-client registry (04-1).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use crate::command::Ctx;
use crate::resp::codec::{append_bulk_string, append_error, append_int, append_string};
use crate::resp::resp3;
use crate::state::{Mode, Shared};
use crate::tx::session::ConnState;

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
struct ClientEntry {
    addr: String,
    name: String,
    proto: u8,
}

fn registry() -> &'static RwLock<BTreeMap<u64, ClientEntry>> {
    static REG: OnceLock<RwLock<BTreeMap<u64, ClientEntry>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(BTreeMap::new()))
}

/// Allocate a unique connection id (`>= 1`) and register it in `CLIENT LIST`.
pub fn register_client(addr: String) -> u64 {
    let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = registry().write() {
        map.insert(
            id,
            ClientEntry {
                addr,
                name: String::new(),
                proto: 2,
            },
        );
    }
    id
}

/// Update tracked metadata when a connection changes name or RESP protocol version.
pub fn sync_client(conn: &ConnState) {
    if conn.client_id == 0 {
        return;
    }
    if let Ok(mut map) = registry().write() {
        if let Some(entry) = map.get_mut(&conn.client_id) {
            entry.name = conn.client_name.clone().unwrap_or_default();
            entry.proto = conn.proto_ver;
        }
    }
}

/// Remove a closed connection from `CLIENT LIST`.
pub fn unregister_client(id: u64) {
    if id == 0 {
        return;
    }
    if let Ok(mut map) = registry().write() {
        map.remove(&id);
    }
}

/// Parsed options from `HELLO [protover [AUTH [user] pass] [SETNAME name]]`.
#[derive(Debug, PartialEq, Eq)]
pub struct HelloArgs {
    pub proto: Option<u8>,
    pub auth_token: Option<Vec<u8>>,
    pub setname: Option<String>,
}

/// Validate client name per Redis rules (no ASCII whitespace/control chars).
pub fn valid_client_name(name: &str) -> bool {
    !name.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// Parse `HELLO` argument tail (`argv[1..]`). Returns `Err(redis_error_msg)` on syntax/NOPROTO.
pub fn parse_hello_args(args: &[Vec<u8>]) -> Result<HelloArgs, String> {
    if args.is_empty() {
        return Ok(HelloArgs {
            proto: None,
            auth_token: None,
            setname: None,
        });
    }
    let ver_str = std::str::from_utf8(&args[0])
        .map_err(|_| "ERR Protocol version is not an integer or out of range".to_string())?;
    let ver = ver_str
        .parse::<i64>()
        .map_err(|_| "ERR Protocol version is not an integer or out of range".to_string())?;
    if ver != 2 && ver != 3 {
        return Err("NOPROTO unsupported protocol version".to_string());
    }
    let mut parsed = HelloArgs {
        proto: Some(ver as u8),
        auth_token: None,
        setname: None,
    };
    let mut i = 1usize;
    while i < args.len() {
        let opt = args[i].to_ascii_uppercase();
        match opt.as_slice() {
            b"AUTH" => {
                let remaining = args.len() - (i + 1);
                let next_is_setname =
                    remaining >= 2 && args[i + 2].eq_ignore_ascii_case(b"SETNAME");
                if remaining >= 2 && !next_is_setname {
                    parsed.auth_token = Some(args[i + 2].clone());
                    i += 3;
                } else if remaining >= 1 {
                    parsed.auth_token = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    return Err("ERR Syntax error in HELLO option 'AUTH'".to_string());
                }
            }
            b"SETNAME" => {
                let Some(raw) = args.get(i + 1) else {
                    return Err("ERR Syntax error in HELLO option 'SETNAME'".to_string());
                };
                let name = String::from_utf8_lossy(raw).into_owned();
                if !valid_client_name(&name) {
                    return Err(
                        "ERR Client names cannot contain spaces, newlines or special characters."
                            .to_string(),
                    );
                }
                parsed.setname = Some(name);
                i += 2;
            }
            _ => {
                return Err(format!(
                    "ERR Syntax error in HELLO option '{}'",
                    String::from_utf8_lossy(&args[i])
                ));
            }
        }
    }
    Ok(parsed)
}

/// Apply validated `HELLO` options to connection state and emit the handshake map.
pub fn apply_hello(shared: &Shared, conn: &mut ConnState, parsed: HelloArgs, out: &mut Vec<u8>) {
    if let Some(p) = parsed.proto {
        conn.proto_ver = p;
    }
    if let Some(name) = parsed.setname {
        conn.client_name = if name.is_empty() { None } else { Some(name) };
    }
    sync_client(conn);
    let is_cluster = !shared.conf.keyspace_layout.is_ordered_native()
        && shared
            .topology
            .read()
            .map(|t| t.stable_addrs.len() > 1)
            .unwrap_or(false);
    let is_replica = shared.mode == Mode::Backup;
    resp3::append_hello_reply(out, conn.proto_ver, conn.client_id, is_cluster, is_replica);
}

/// Post-auth `HELLO [2|3] [AUTH ...] [SETNAME ...]`.
pub async fn hello(ctx: &mut Ctx<'_>) {
    let parsed = match parse_hello_args(&ctx.args) {
        Ok(p) => p,
        Err(msg) => {
            append_error(ctx.out, &msg);
            return;
        }
    };
    if let Some(ref tok) = parsed.auth_token {
        if !crate::utils::ct_eq(tok, ctx.shared.conf.raft_token.as_bytes()) {
            append_error(
                ctx.out,
                "WRONGPASS invalid username-password pair or user is disabled.",
            );
            return;
        }
    }
    apply_hello(ctx.shared, ctx.conn, parsed, ctx.out);
}

/// Post-auth `AUTH <pass>` or `AUTH <user> <pass>`.
pub async fn auth_cmd(ctx: &mut Ctx<'_>) {
    let token = match ctx.args.len() {
        1 => &ctx.args[0],
        2 => &ctx.args[1],
        _ => {
            append_error(ctx.out, "ERR wrong number of arguments for 'auth' command");
            return;
        }
    };
    if crate::utils::ct_eq(token, ctx.shared.conf.raft_token.as_bytes()) {
        append_string(ctx.out, "OK");
    } else {
        append_error(
            ctx.out,
            "WRONGPASS invalid username-password pair or user is disabled.",
        );
    }
}

fn format_info_line(id: u64, addr: &str, name: &str, proto: u8, multi: i64) -> String {
    format!("id={id} addr={addr} name={name} db=0 sub=0 psub=0 multi={multi} resp={proto}\n")
}

/// `CLIENT ID|SETNAME|GETNAME|INFO|LIST|SETINFO`.
pub async fn client(ctx: &mut Ctx<'_>) {
    let Some(sub_raw) = ctx.args.first() else {
        append_error(
            ctx.out,
            "ERR wrong number of arguments for 'client' command",
        );
        return;
    };
    let sub = sub_raw.to_ascii_lowercase();
    match sub.as_slice() {
        b"id" if ctx.args.len() == 1 => {
            append_int(ctx.out, ctx.conn.client_id as i64);
        }
        b"setname" if ctx.args.len() == 2 => {
            let name = String::from_utf8_lossy(&ctx.args[1]).into_owned();
            if !valid_client_name(&name) {
                append_error(
                    ctx.out,
                    "ERR Client names cannot contain spaces, newlines or special characters.",
                );
                return;
            }
            ctx.conn.client_name = if name.is_empty() { None } else { Some(name) };
            sync_client(ctx.conn);
            append_string(ctx.out, "OK");
        }
        b"getname" if ctx.args.len() == 1 => match &ctx.conn.client_name {
            Some(n) => append_bulk_string(ctx.out, n),
            None => crate::resp::codec::append_null(ctx.out),
        },
        b"info" if ctx.args.len() == 1 => {
            let multi = ctx
                .conn
                .multi
                .as_ref()
                .map_or(-1, |m| m.queued.len() as i64);
            let line = format_info_line(
                ctx.conn.client_id,
                &ctx.conn.peer_addr,
                ctx.conn.client_name.as_deref().unwrap_or(""),
                ctx.conn.proto_ver,
                multi,
            );
            append_bulk_string(ctx.out, &line);
        }
        b"list" => {
            let mut body = String::new();
            if let Ok(map) = registry().read() {
                for (&id, e) in map.iter() {
                    body.push_str(&format_info_line(id, &e.addr, &e.name, e.proto, -1));
                }
            }
            if body.is_empty() {
                body = format_info_line(
                    ctx.conn.client_id,
                    &ctx.conn.peer_addr,
                    ctx.conn.client_name.as_deref().unwrap_or(""),
                    ctx.conn.proto_ver,
                    -1,
                );
            }
            append_bulk_string(ctx.out, &body);
        }
        b"setinfo" if ctx.args.len() == 3 => {
            let attr = ctx.args[1].to_ascii_uppercase();
            if attr == b"LIB-NAME" || attr == b"LIB-VER" {
                append_string(ctx.out, "OK");
            } else {
                append_error(
                    ctx.out,
                    &format!(
                        "ERR Unrecognized option '{}'",
                        String::from_utf8_lossy(&ctx.args[1])
                    ),
                );
            }
        }
        _ => {
            append_error(
                ctx.out,
                &format!(
                    "ERR unknown subcommand or wrong number of arguments for 'client|{}' command",
                    String::from_utf8_lossy(sub_raw)
                ),
            );
        }
    }
}
