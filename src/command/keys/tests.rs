//! Handler-level tests for `command::keys`: crate-wide store lock, fresh
//! Shared per test, current-thread tokio runtime per call.

use super::*;
use crate::command::test_ctx;
use crate::state::{testutil, Shared};

const PREFIX: &[u8] = b"70/";

pub(super) fn shared_for(bind: &str) -> (std::sync::MutexGuard<'static, ()>, Shared) {
    let guard = crate::command::string::TEST_STORE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut conf = testutil::test_config();
    conf.bind = bind.to_string();
    (guard, testutil::shared_with(conf))
}

fn call(shared: &Shared, handler: crate::command::Handler, args: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    let argv: Vec<Vec<u8>> = args.iter().map(|a| a.to_vec()).collect();
    let mut ctx = test_ctx(shared, PREFIX.to_vec(), argv, &mut out);
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(handler(&mut ctx));
    out
}

fn set_raw(shared: &Shared, key: &[u8], val: &[u8]) {
    crate::store::set(&shared.store, PREFIX, key, val).expect("raw set");
}

use crate::resp::codec::test_reader::{self, Frame};

fn int_of(reply: &[u8]) -> i64 {
    let text = String::from_utf8(reply.to_vec()).unwrap();
    text.trim_start_matches(':').trim_end().parse().unwrap()
}

#[test]
fn type_exists_and_del_roundtrip() {
    let (_g, s) = shared_for("127.0.0.1:40201");
    set_raw(&s, b"k", b"v");
    assert_eq!(
        call(&s, |c| Box::pin(type_(c)), &[b"k"]),
        b"+string\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"k"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(call(&s, |c| Box::pin(del(c)), &[b"k"]), b":1\r\n".to_vec());
    assert_eq!(
        call(&s, |c| Box::pin(type_(c)), &[b"k"]),
        b"+none\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"k"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(call(&s, |c| Box::pin(del(c)), &[b"k"]), b":0\r\n".to_vec());

    // Typed records TYPE by their kind: write a hash meta directly.
    // Multi-key EXISTS/DEL need same-slot keys, hence the {x} tag.
    let meta = crate::ds::codec::data_key(PREFIX, crate::ds::codec::KIND_HASH_META, b"{x}h");
    crate::store::ops::batch_write(&s.store, {
        let mut b = crate::store::WriteBatch::default();
        b.put(&meta, crate::ds::codec::encode_envelope(0, b"1"));
        b
    })
    .expect("batch");
    assert_eq!(
        call(&s, |c| Box::pin(type_(c)), &[b"{x}h"]),
        b"+hash\r\n".to_vec()
    );
    // EXISTS counts multiple keys; DEL counts only real deletions.
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"{x}h", b"{x}nope"]),
        b":1\r\n".to_vec()
    );
    set_raw(&s, b"{x}j", b"w");
    assert_eq!(
        call(&s, |c| Box::pin(del(c)), &[b"{x}h", b"{x}j", b"{x}gone"]),
        b":2\r\n".to_vec()
    );
}

#[test]
fn expire_flag_matrix() {
    let (_g, s) = shared_for("127.0.0.1:40202");
    set_raw(&s, b"k", b"v");
    // NX: first set wins, second refused.
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"100", b"NX"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"50", b"NX"]),
        b":0\r\n".to_vec()
    );
    // GT: only strictly larger deadlines (>=1s margin beats clock jitter).
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"101", b"GT"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"500", b"GT"]),
        b":1\r\n".to_vec()
    );
    // LT: only strictly smaller.
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"500", b"LT"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"99", b"LT"]),
        b":1\r\n".to_vec()
    );
    // XX on a no-TTL key is refused; case-insensitive flags work.
    set_raw(&s, b"w", b"v");
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"w", b"100", b"xx"]),
        b":0\r\n".to_vec()
    );
    // Unknown flag and non-integer values error out.
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"100", b"ZZ"]),
        b"-ERR Unsupported option: supported options are NX, XX, GT and LT\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"k", b"abc"]),
        b"-ERR value is not an integer or out of range\r\n".to_vec()
    );
    // Missing key: 0 for every variant.
    assert_eq!(
        call(&s, |c| Box::pin(expire(c)), &[b"nope", b"100"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(pexpire(c)), &[b"nope", b"100"]),
        b":0\r\n".to_vec()
    );
}

#[test]
fn ttl_pttl_persist_flow() {
    let (_g, s) = shared_for("127.0.0.1:40203");
    set_raw(&s, b"k", b"v");
    assert_eq!(call(&s, |c| Box::pin(ttl(c)), &[b"k"]), b":-1\r\n".to_vec());
    assert_eq!(
        call(&s, |c| Box::pin(ttl(c)), &[b"gone"]),
        b":-2\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(pexpire(c)), &[b"k", b"60000"]),
        b":1\r\n".to_vec()
    );
    let ms = int_of(&call(&s, |c| Box::pin(pttl(c)), &[b"k"]));
    assert!(ms > 0 && ms <= 60_000, "pttl {ms}");
    let secs = int_of(&call(&s, |c| Box::pin(ttl(c)), &[b"k"]));
    assert!((59..=60).contains(&secs), "ttl {secs}");
    assert_eq!(
        call(&s, |c| Box::pin(persist(c)), &[b"k"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(call(&s, |c| Box::pin(ttl(c)), &[b"k"]), b":-1\r\n".to_vec());
    assert_eq!(
        call(&s, |c| Box::pin(persist(c)), &[b"k"]),
        b":0\r\n".to_vec()
    );
    // PERSIST on a never-expiring raw key and on a missing key: both 0.
    assert_eq!(
        call(&s, |c| Box::pin(persist(c)), &[b"k"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(persist(c)), &[b"gone"]),
        b":0\r\n".to_vec()
    );
}

#[test]
fn expire_in_past_deletes_and_expireat_absolute() {
    let (_g, s) = shared_for("127.0.0.1:40204");
    set_raw(&s, b"k", b"v");
    // Absolute deadline in 1970: immediately due -> key deleted.
    assert_eq!(
        call(&s, |c| Box::pin(pexpireat(c)), &[b"k", b"1"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"k"]),
        b":0\r\n".to_vec()
    );
    // EXPIREAT a few seconds out reports the remaining seconds (floored).
    // The +5s window (assert 3..=5) tolerates scheduler delays of up to
    // ~2s between the deadline computation and the TTL read -- a +3s
    // window flaked under full-suite parallel load (seen 2026-09-26).
    set_raw(&s, b"k2", b"v");
    let deadline = (crate::ds::expire::now_ms() as i64 / 1000 + 5).to_string();
    assert_eq!(
        call(&s, |c| Box::pin(expireat(c)), &[b"k2", deadline.as_bytes()]),
        b":1\r\n".to_vec()
    );
    let secs = int_of(&call(&s, |c| Box::pin(ttl(c)), &[b"k2"]));
    assert!((3..=5).contains(&secs), "ttl {secs}");
}

#[test]
fn ttl_rounds_half_up_like_redis() {
    let (_g, s) = shared_for("127.0.0.1:40231");
    set_raw(&s, b"k", b"v");
    // Bug fix: TTL used to floor the remaining ms; Redis rounds half up
    // ((ttl_ms+500)/1000). ~14.9s left must answer 15, not 14; ~15.9s
    // must answer 16. Margins are wide enough for scheduler jitter.
    assert_eq!(
        call(&s, |c| Box::pin(pexpire(c)), &[b"k", b"14900"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(call(&s, |c| Box::pin(ttl(c)), &[b"k"]), b":15\r\n".to_vec());
    let ms = int_of(&call(&s, |c| Box::pin(pttl(c)), &[b"k"]));
    assert!((14_800..=14_900).contains(&ms), "pttl {ms}");
    assert_eq!(
        call(&s, |c| Box::pin(pexpire(c)), &[b"k", b"15900"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(call(&s, |c| Box::pin(ttl(c)), &[b"k"]), b":16\r\n".to_vec());
}

#[test]
fn scan_pages_match_count_and_errors() {
    let (_g, s) = shared_for("127.0.0.1:40205");
    for i in 0..5u8 {
        set_raw(&s, format!("k{i}").as_bytes(), b"v");
    }
    // Full iteration through COUNT 2 pages returns every key exactly once.
    let mut cursor = b"0".to_vec();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    loop {
        let reply = call(&s, |c| Box::pin(scan(c)), &[&cursor, b"COUNT", b"2"]);
        let page = test_reader::parse(&reply);
        cursor = test_reader::bulk(&page[0]);
        let Frame::Array(keys) = &page[1] else {
            panic!("key array")
        };
        seen.extend(keys.iter().map(test_reader::bulk));
        if cursor == b"0" {
            break;
        }
    }
    seen.sort();
    let want: Vec<Vec<u8>> = (0..5).map(|i| format!("k{i}").into_bytes()).collect();
    assert_eq!(seen, want);

    // MATCH filters; empty result is still a valid page with cursor "0".
    let reply = call(&s, |c| Box::pin(scan(c)), &[b"0", b"MATCH", b"k[23]"]);
    let page = test_reader::parse(&reply);
    let keys: Vec<Vec<u8>> = match &page[1] {
        Frame::Array(ks) => ks.iter().map(test_reader::bulk).collect(),
        _ => panic!("key array"),
    };
    assert_eq!(keys, vec![b"k2".to_vec(), b"k3".to_vec()]);
    assert_eq!(
        call(&s, |c| Box::pin(scan(c)), &[b"0", b"MATCH", b"zz*"]),
        b"*2\r\n$1\r\n0\r\n*0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(scan(c)), &[b"not-hex!"]),
        b"-ERR invalid cursor\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(scan(c)), &[b"0", b"BOGUS", b"x"]),
        b"-ERR syntax error\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(scan(c)), &[b"0", b"COUNT", b"0"]),
        b"-ERR value is not an integer or out of range\r\n".to_vec()
    );
}

#[test]
fn keys_pattern_and_randomkey() {
    let (_g, s) = shared_for("127.0.0.1:40206");
    assert_eq!(
        call(&s, |c| Box::pin(keys_cmd(c)), &[b"*"]),
        b"*0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(randomkey(c)), &[]),
        b"$-1\r\n".to_vec()
    );
    set_raw(&s, b"alpha", b"1");
    set_raw(&s, b"beta", b"2");
    assert_eq!(
        call(&s, |c| Box::pin(keys_cmd(c)), &[b"a*"]),
        b"*1\r\n$5\r\nalpha\r\n".to_vec()
    );
    let rk = call(&s, |c| Box::pin(randomkey(c)), &[]);
    assert!(rk == b"$5\r\nalpha\r\n".to_vec() || rk == b"$4\r\nbeta\r\n".to_vec());
}

#[test]
fn rename_moves_raw_and_ttl_records() {
    // RENAME moves across two keys: all of them share the {r} slot tag.
    let (_g, s) = shared_for("127.0.0.1:40207");
    set_raw(&s, b"{r}a", b"1");
    set_raw(&s, b"{r}b", b"2");
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}a", b"{r}c"]),
        b"+OK\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"{r}a"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(crate::command::string::get(c)), &[b"{r}c"]),
        b"$1\r\n1\r\n".to_vec()
    );
    // Plain RENAME overwrites the destination.
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}c", b"{r}b"]),
        b"+OK\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(crate::command::string::get(c)), &[b"{r}b"]),
        b"$1\r\n1\r\n".to_vec()
    );
    // RENAMENX refuses when the destination exists; works when not.
    set_raw(&s, b"{r}d", b"9");
    assert_eq!(
        call(&s, |c| Box::pin(renamenx(c)), &[b"{r}d", b"{r}b"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(renamenx(c)), &[b"{r}d", b"{r}e"]),
        b":1\r\n".to_vec()
    );
    // Missing source, and self-rename of an existing key.
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}nope", b"{r}x"]),
        b"-ERR no such key\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}e", b"{r}e"]),
        b"+OK\r\n".to_vec()
    );
    // TTL travels with the renamed record.
    assert_eq!(
        call(&s, |c| Box::pin(pexpire(c)), &[b"{r}e", b"60000"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}e", b"{r}f"]),
        b"+OK\r\n".to_vec()
    );
    let ms = int_of(&call(&s, |c| Box::pin(pttl(c)), &[b"{r}f"]));
    assert!(ms > 0 && ms <= 60_000, "pttl {ms}");
    assert_eq!(
        call(&s, |c| Box::pin(pttl(c)), &[b"{r}e"]),
        b":-2\r\n".to_vec()
    );
}

/// RENAME of a typed family moves EVERY record: meta, each field and the
/// expire index entry (guards the scan-error propagation refactor in
/// `keys_core::move_family` -- a partial record set must never commit).
#[test]
fn rename_moves_whole_typed_family() {
    let (_g, s) = shared_for("127.0.0.1:40208");
    // build a real 3-field hash, then give it a TTL
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_cmd::hset(c)),
            &[b"{r}h", b"f1", b"v1", b"f2", b"v2", b"f3", b"v3"]
        ),
        b":3\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(pexpire(c)), &[b"{r}h", b"60000"]),
        b":1\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}h", b"{r}h2"]),
        b"+OK\r\n".to_vec()
    );
    // all three fields + values travelled, in physical order
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_scan::hgetall(c)),
            &[b"{r}h2"]
        ),
        b"*6\r\n$2\r\nf1\r\n$2\r\nv1\r\n$2\r\nf2\r\n$2\r\nv2\r\n$2\r\nf3\r\n$2\r\nv3\r\n".to_vec()
    );
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_cmd::hget(c)),
            &[b"{r}h2", b"f2"]
        ),
        b"$2\r\nv2\r\n".to_vec()
    );
    // the TTL moved with the family; the source family is fully gone
    let ms = int_of(&call(&s, |c| Box::pin(pttl(c)), &[b"{r}h2"]));
    assert!(ms > 0 && ms <= 60_000, "pttl {ms}");
    assert_eq!(
        call(&s, |c| Box::pin(crate::command::keys::type_(c)), &[b"{r}h"]),
        b"+none\r\n".to_vec()
    );
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_scan::hgetall(c)),
            &[b"{r}h"]
        ),
        b"*0\r\n".to_vec()
    );
    // the expire index entry moved with the root: it points at dst now
    let meta_src = crate::ds::codec::data_key(PREFIX, crate::ds::codec::KIND_HASH_META, b"{r}h");
    let meta_dst = crate::ds::codec::data_key(PREFIX, crate::ds::codec::KIND_HASH_META, b"{r}h2");
    let dst_expire = expire_at(&s, &meta_dst);
    assert!(dst_expire > 0, "TTL envelope moved with the family");
    assert!(crate::store::ops::get_physical(
        &s.store,
        &crate::ds::codec::expire_index_key(PREFIX, dst_expire, &meta_dst)
    )
    .unwrap()
    .is_some());
    assert_eq!(
        crate::store::ops::get_physical(&s.store, &meta_src).unwrap(),
        None,
        "src meta gone"
    );
    // renaming over an existing typed family replaces it wholesale
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_cmd::hset(c)),
            &[b"{r}z", b"g", b"w"]
        ),
        b":1\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}h2", b"{r}z"]),
        b"+OK\r\n".to_vec()
    );
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_cmd::hget(c)),
            &[b"{r}z", b"f1"]
        ),
        b"$2\r\nv1\r\n".to_vec()
    );
    assert_eq!(
        call(
            &s,
            |c| Box::pin(crate::command::hash_cmd::hget(c)),
            &[b"{r}z", b"g"]
        ),
        b"$-1\r\n".to_vec(),
        "the overwritten dst family's own field is gone"
    );
}

/// Expire deadline currently encoded in a root record's envelope.
fn expire_at(shared: &Shared, root: &[u8]) -> u64 {
    let val = crate::store::ops::get_physical(&shared.store, root)
        .expect("root read")
        .expect("root exists");
    crate::ds::codec::decode_envelope(&val).0
}

#[test]
fn arity_errors_for_every_handler() {
    let (_g, s) = shared_for("127.0.0.1:40208");
    // Through the registry, like the wire path; randomkey/expire take one
    // arg so their handlers see a non-empty-but-short argv.
    let no_args: &[&[u8]] = &[];
    let one_arg: &[&[u8]] = &[b"k"];
    for (name, args) in [
        ("type", no_args),
        ("exists", no_args),
        ("del", no_args),
        ("expire", one_arg),
        ("ttl", no_args),
        ("persist", no_args),
        ("scan", no_args),
        ("keys", no_args),
        ("randomkey", one_arg),
        ("rename", one_arg),
    ] {
        let handler = crate::command::lookup(name).expect("registered");
        let reply = call(&s, handler, args);
        let expect = format!("-ERR wrong number of arguments for '{name}' command\r\n");
        assert_eq!(reply, expect.into_bytes(), "cmd {name}");
    }
}

/// CROSSSLOT error text shared with the set/zset/list algebra commands.
const CROSSSLOT_REPLY: &[u8] = b"-ERR CROSSSLOT Keys in request don't hash to the same slot\r\n";

#[test]
fn del_and_exists_crossslot_replied_error() {
    let (_g, s) = shared_for("127.0.0.1:40211");
    set_raw(&s, b"k", b"v");
    // Untagged keys land in different slots: both commands refuse and
    // leave the keyspace untouched.
    assert_eq!(
        call(&s, |c| Box::pin(del(c)), &[b"k", b"other"]),
        CROSSSLOT_REPLY.to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"k", b"other"]),
        CROSSSLOT_REPLY.to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"k"]),
        b":1\r\n".to_vec()
    );
    // Same-slot keys (shared {x} tag) go through: DEL counts both real
    // keys, EXISTS sees the survivors.
    set_raw(&s, b"{x}a", b"1");
    set_raw(&s, b"{x}b", b"2");
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"{x}a", b"{x}b", b"{x}c"]),
        b":2\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(del(c)), &[b"{x}a", b"{x}b", b"{x}c"]),
        b":2\r\n".to_vec()
    );
    // UNLINK shares the DEL handler and its CROSSSLOT rule.
    let unlink = crate::command::lookup("unlink").expect("unlink registered");
    assert_eq!(call(&s, unlink, &[b"k", b"{x}a"]), CROSSSLOT_REPLY.to_vec());
}

#[test]
fn rename_crossslot_dst_not_created() {
    let (_g, s) = shared_for("127.0.0.1:40212");
    set_raw(&s, b"src", b"v");
    // Different slots: both RENAME and RENAMENX refuse outright -- the
    // destination is never created and the source survives.
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"src", b"dst"]),
        CROSSSLOT_REPLY.to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(renamenx(c)), &[b"src", b"dst"]),
        CROSSSLOT_REPLY.to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"dst"]),
        b":0\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"src"]),
        b":1\r\n".to_vec()
    );
    // Same-slot rename still moves the value.
    set_raw(&s, b"{r}src", b"v");
    assert_eq!(
        call(&s, |c| Box::pin(rename(c)), &[b"{r}src", b"{r}dst"]),
        b"+OK\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(exists(c)), &[b"{r}dst"]),
        b":1\r\n".to_vec()
    );
}

/// Bug fix/feature: SCAN's Redis `TYPE <type>` filter -- filtering after
/// the pattern match, only returned keys counting towards COUNT.
#[test]
fn scan_type_filter_and_syntax_errors() {
    let (_g, s) = shared_for("127.0.0.1:40233");
    set_raw(&s, b"str", b"v");
    call(
        &s,
        |c| Box::pin(crate::command::hash_cmd::hset(c)),
        &[b"h", b"f", b"v"],
    );
    call(
        &s,
        |c| Box::pin(crate::command::zset_cmd::zadd(c)),
        &[b"z", b"1", b"m"],
    );
    let keys_of = |args: &[&[u8]]| -> Vec<Vec<u8>> {
        let reply = call(&s, |c| Box::pin(scan(c)), args);
        let page = test_reader::parse(&reply);
        match &page[1] {
            Frame::Array(ks) => ks.iter().map(test_reader::bulk).collect(),
            _ => panic!("key array"),
        }
    };
    // A large COUNT page returns ONLY the requested type's key.
    assert_eq!(
        keys_of(&[b"0", b"COUNT", b"100", b"TYPE", b"hash"]),
        vec![b"h".to_vec()]
    );
    assert_eq!(
        keys_of(&[b"0", b"COUNT", b"100", b"TYPE", b"string"]),
        vec![b"str".to_vec()]
    );
    assert_eq!(
        keys_of(&[b"0", b"COUNT", b"100", b"TYPE", b"ZSET"]),
        vec![b"z".to_vec()]
    );
    // The keyword and value are case-insensitive; unknown names and a
    // missing value are syntax errors (Redis rejects them outright).
    assert_eq!(keys_of(&[b"0", b"type", b"hash"]), vec![b"h".to_vec()]);
    assert_eq!(
        call(&s, |c| Box::pin(scan(c)), &[b"0", b"TYPE", b"bogus"]),
        b"-ERR syntax error\r\n".to_vec()
    );
    assert_eq!(
        call(&s, |c| Box::pin(scan(c)), &[b"0", b"TYPE"]),
        b"-ERR syntax error\r\n".to_vec()
    );
}

#[test]
fn rename_stream_moves_offset_ledger() {
    // Lite streams live under the PARENT-derived slot prefix with the
    // full `parent/child` name as the user key; the handler-level
    // routing into that window is `tests_stream.rs`, so the storage-level
    // move is driven directly with the stream's real prefix.
    let (_g, s) = shared_for("127.0.0.1:40234");
    let prefix = crate::hash::slot_with_prefix(b"t").1;
    let (src, dst, group) = (b"t/q0".as_slice(), b"t/q9".as_slice(), b"g1".as_slice());
    let mut batch = crate::store::WriteBatch::default();
    batch.put(
        crate::lite::model::meta_key(&prefix, src),
        crate::lite::model::encode_meta_at(
            &crate::lite::model::MetaPayload {
                len: 1,
                ..Default::default()
            },
            0,
        ),
    );
    batch.put(
        crate::lite::model::entry_key(&prefix, src, crate::lite::model::EntryId { ms: 1, seq: 0 }),
        crate::lite::model::encode_entry(&[(b"f", b"v")]),
    );
    // A kafka committed-offset ledger row (kind 0x20) keyed by the full
    // stream name -- the family span 0x0C..=0x0F misses it, so
    // `move_family` must fold the window explicitly.
    crate::kafka::ledger::put_rows(
        &mut batch,
        &[crate::kafka::ledger::LedgerRow {
            stream: src.to_vec(),
            group: group.to_vec(),
            prefix: prefix.clone(),
            committed_ordinal: 7,
            generation: 3,
            leader: "m-1".into(),
        }],
    );
    crate::store::ops::batch_write(&s.store, batch).expect("seed stream + ledger");

    let moved = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(keys_core::rename_stream(&s, &prefix, src, dst, false, 0));
    assert_eq!(moved, Ok(RenameOutcome::Moved));

    // The ledger row travelled with the stream family, value intact.
    let row = crate::kafka::ledger::load(&s.store, &prefix, dst, group)
        .expect("load dst ledger")
        .expect("ledger row moved to dst");
    assert_eq!(row.committed_ordinal, 7);
    // Nothing stays behind at the old name: no ledger row, no meta,
    // no entry (the stream family itself keeps moving as before).
    assert_eq!(
        crate::kafka::ledger::load(&s.store, &prefix, src, group).expect("load src ledger"),
        None
    );
    let gone = |k: Vec<u8>| {
        crate::store::ops::get_physical(&s.store, &k)
            .unwrap()
            .is_none()
    };
    assert!(gone(crate::lite::model::meta_key(&prefix, src)));
    assert!(gone(crate::lite::model::entry_key(
        &prefix,
        src,
        crate::lite::model::EntryId { ms: 1, seq: 0 }
    )));
    assert!(!gone(crate::lite::model::meta_key(&prefix, dst)));
}
