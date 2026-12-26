//! RESP `PUBLISH` & `PUBSUB` command handlers plus Redis glob matcher (`13-3`).

use crate::command::Ctx;
use crate::resp::codec::{append_array, append_bulk, append_error, append_int};
use std::sync::atomic::Ordering;

use crate::resp::pubsub::{encode_message_frame, encode_pmessage_frame, PubSubHub};

/// Zero-copy broadcast of `payload` to exact channel & matching pattern subscribers (`19-3`).
pub fn publish_message(hub: &PubSubHub, channel: &[u8], payload: &[u8]) -> i64 {
    let mut delivered = 0i64;
    let mut any_dead = false;
    if let Some(list) = hub.channels.get(channel) {
        if !list.is_empty() {
            let frame = encode_message_frame(channel, payload);
            for e in list.iter() {
                if e.tx.send(frame.clone()).is_ok() {
                    delivered += 1;
                } else {
                    any_dead = true;
                }
            }
        }
    }
    if any_dead {
        if let Some(mut list) = hub.channels.get_mut(channel) {
            list.retain(|e| !e.tx.is_closed());
            if list.is_empty() {
                drop(list);
                hub.channels.remove_if(channel, |_, v| v.is_empty());
            }
        }
    }
    if hub.pattern_subs.load(Ordering::Acquire) == 0 {
        return delivered;
    }
    let mut empty_pats = Vec::new();
    for mut entry in hub.patterns.iter_mut() {
        let pat = entry.key().clone();
        if !glob_match(&pat, channel) {
            continue;
        }
        if entry.value().is_empty() {
            empty_pats.push(pat);
            continue;
        }
        let frame = encode_pmessage_frame(&pat, channel, payload);
        entry.value_mut().retain(|e| {
            let ok = e.tx.send(frame.clone()).is_ok();
            if ok {
                delivered += 1;
            }
            ok
        });
        if entry.value().is_empty() {
            empty_pats.push(pat);
        }
    }
    for pat in empty_pats {
        hub.patterns.remove_if(&pat, |_, v| v.is_empty());
    }
    delivered
}

/// Redis `PUBLISH channel message` command handler.
pub async fn cmd_publish(ctx: &mut Ctx<'_>) {
    if ctx.args.len() != 2 {
        append_error(ctx.out, "ERR wrong number of arguments for 'publish' command");
        return;
    }
    let n = publish_message(&ctx.shared.wait_hub.pubsub, &ctx.args[0], &ctx.args[1]);
    append_int(ctx.out, n);
}

/// Redis `PUBSUB CHANNELS [pattern] | NUMSUB [ch ...] | NUMPAT` command handler.
pub async fn cmd_pubsub(ctx: &mut Ctx<'_>) {
    let Some(sub_b) = ctx.args.first() else {
        append_error(ctx.out, "ERR wrong number of arguments for 'pubsub' command");
        return;
    };
    let sub = String::from_utf8_lossy(sub_b).to_ascii_uppercase();
    let hub = &ctx.shared.wait_hub.pubsub;
    match sub.as_str() {
        "CHANNELS" => {
            let pat = ctx.args.get(1).map(Vec::as_slice);
            let mut chans: Vec<Vec<u8>> = hub
                .channels
                .iter()
                .filter(|e| !e.value().is_empty() && pat.is_none_or(|p| glob_match(p, e.key())))
                .map(|e| e.key().clone())
                .collect();
            chans.sort();
            append_array(ctx.out, chans.len());
            for ch in chans {
                append_bulk(ctx.out, &ch);
            }
        }
        "NUMSUB" => {
            let names = &ctx.args[1..];
            append_array(ctx.out, names.len() * 2);
            for ch in names {
                let cnt = hub.channels.get(ch).map(|v| v.len()).unwrap_or(0);
                append_bulk(ctx.out, ch);
                append_int(ctx.out, cnt as i64);
            }
        }
        "NUMPAT" => {
            let total: usize = hub.patterns.iter().map(|e| e.value().len()).sum();
            append_int(ctx.out, total as i64);
        }
        _ => append_error(ctx.out, &format!("ERR Unknown subcommand '{sub}' for PUBSUB")),
    }
}

/// Redis-compatible glob pattern matcher (`*`, `?`, `[abc]`, `[^a]`, `\x`).
pub fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < text.len() {
        if pi < pat.len() && pat[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if pi < pat.len() && pat[pi] == b'?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'\\' && pi + 1 < pat.len() {
            if pat[pi + 1] == text[ti] {
                pi += 2;
                ti += 1;
            } else if let Some(sp) = star_p {
                pi = sp + 1;
                star_t += 1;
                ti = star_t;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == b'[' {
            if let Some((matched, next_p)) = match_bracket(&pat[pi + 1..], text[ti]) {
                if matched {
                    pi = pi + 1 + next_p;
                    ti += 1;
                    continue;
                }
            }
            if let Some(sp) = star_p {
                pi = sp + 1;
                star_t += 1;
                ti = star_t;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_bracket(rest: &[u8], ch: u8) -> Option<(bool, usize)> {
    let mut i = 0;
    let negate = if rest.first() == Some(&b'^') {
        i += 1;
        true
    } else {
        false
    };
    let mut matched = false;
    while i < rest.len() {
        if rest[i] == b']' {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        if i + 2 < rest.len() && rest[i + 1] == b'-' && rest[i + 2] != b']' {
            if ch >= rest[i] && ch <= rest[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if rest[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }
    None
}
