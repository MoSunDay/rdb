//! AMQP 0-9-1 Exchange/Binding routing engine (direct, fanout, topic `*`/`#`, headers `all`/`any`) (04-4).

use std::collections::BTreeSet;

use super::codec::{field_as_str, FieldTable};
use super::routing_meta::{bind_key, q_key, BIND_NS, Q_NS};
pub use super::routing_meta::{
    clear_all_meta, declare_exchange, declare_queue, delete_exchange, ensure_vhost_defaults,
    is_builtin_exchange, load_persisted, parse_exchange_kind, BindingMeta, ExchangeKind,
    ExchangeMeta, QueueMeta, RoutingState,
};
use super::{chan_err, AmqpError, REPLY_ACCESS_REFUSED, REPLY_NOT_FOUND};
use crate::storage_port::multimodel::{mq_meta_delete, mq_meta_put};
use crate::storage_port::StoragePort;

pub fn bind_queue(
    st: &mut RoutingState,
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    exchange: &str,
    routing_key: &str,
    arguments: &FieldTable,
) -> Result<(), AmqpError> {
    ensure_vhost_defaults(st, vhost);
    if exchange.is_empty() {
        return Err(chan_err(
            REPLY_ACCESS_REFUSED,
            "cannot bind default exchange",
            50,
            20,
        ));
    }
    let Some(ex) = st.exchanges.get(&(vhost.to_string(), exchange.to_string())) else {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no exchange '{exchange}'"),
            50,
            20,
        ));
    };
    let Some(q) = st.queues.get(&(vhost.to_string(), queue.to_string())) else {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            50,
            20,
        ));
    };
    let b = BindingMeta {
        vhost: vhost.to_string(),
        exchange: exchange.to_string(),
        queue: queue.to_string(),
        routing_key: routing_key.to_string(),
        arguments: arguments.clone(),
    };
    if !st.bindings.contains(&b) {
        if ex.durable && q.durable {
            if let Ok(raw) = serde_json::to_vec(&b) {
                let _ = mq_meta_put(port, BIND_NS, &bind_key(&b), &raw);
            }
        }
        st.bindings.push(b);
    }
    Ok(())
}

pub fn unbind_queue(
    st: &mut RoutingState,
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    exchange: &str,
    routing_key: &str,
    arguments: &FieldTable,
) -> Result<(), AmqpError> {
    let target = BindingMeta {
        vhost: vhost.to_string(),
        exchange: exchange.to_string(),
        queue: queue.to_string(),
        routing_key: routing_key.to_string(),
        arguments: arguments.clone(),
    };
    st.bindings.retain(|b| b != &target);
    let _ = mq_meta_delete(port, BIND_NS, &bind_key(&target));
    Ok(())
}

pub fn remove_queue_meta(st: &mut RoutingState, port: &StoragePort, vhost: &str, queue: &str) {
    if let Some(q) = st.queues.remove(&(vhost.to_string(), queue.to_string())) {
        if q.durable {
            let _ = mq_meta_delete(port, Q_NS, &q_key(vhost, queue));
        }
    }
    let removed: Vec<BindingMeta> = st
        .bindings
        .iter()
        .filter(|b| b.vhost == vhost && b.queue == queue)
        .cloned()
        .collect();
    st.bindings
        .retain(|b| !(b.vhost == vhost && b.queue == queue));
    for b in removed {
        let _ = mq_meta_delete(port, BIND_NS, &bind_key(&b));
    }
}

/// Route a published message to all matching unique target queues in `vhost`.
pub fn route_message(
    st: &RoutingState,
    vhost: &str,
    exchange: &str,
    routing_key: &str,
    headers: Option<&FieldTable>,
) -> Result<Vec<String>, AmqpError> {
    let Some(ex) = st.exchanges.get(&(vhost.to_string(), exchange.to_string())) else {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no exchange '{exchange}' in vhost '{vhost}'"),
            60,
            40,
        ));
    };
    if exchange.is_empty() {
        return Ok(
            if st
                .queues
                .contains_key(&(vhost.to_string(), routing_key.to_string()))
            {
                vec![routing_key.to_string()]
            } else {
                Vec::new()
            },
        );
    }
    let mut targets = BTreeSet::new();
    for b in &st.bindings {
        if b.vhost != vhost || b.exchange != exchange {
            continue;
        }
        let matched = match ex.kind {
            ExchangeKind::Direct => b.routing_key == routing_key,
            ExchangeKind::Fanout => true,
            ExchangeKind::Topic => topic_matches(&b.routing_key, routing_key),
            ExchangeKind::Headers => headers_matches(&b.arguments, headers),
        };
        if matched
            && st
                .queues
                .contains_key(&(vhost.to_string(), b.queue.clone()))
        {
            targets.insert(b.queue.clone());
        }
    }
    Ok(targets.into_iter().collect())
}

/// AMQP 0-9-1 `.`-delimited topic wildcard matcher (`*` = 1 word, `#` = 0+ words).
pub fn topic_matches(pattern: &str, routing_key: &str) -> bool {
    let p: Vec<&str> = if pattern.is_empty() {
        vec![]
    } else {
        pattern.split('.').collect()
    };
    let k: Vec<&str> = if routing_key.is_empty() {
        vec![]
    } else {
        routing_key.split('.').collect()
    };
    let (m, n) = (p.len(), k.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if p[i - 1] == "#" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            dp[i][j] = match p[i - 1] {
                "#" => dp[i - 1][j] || dp[i][j - 1],
                "*" => dp[i - 1][j - 1],
                word => word == k[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[m][n]
}

/// AMQP `headers` exchange matching (`x-match`: `"all"` default or `"any"`).
pub fn headers_matches(binding_args: &FieldTable, msg_headers: Option<&FieldTable>) -> bool {
    let match_any = binding_args
        .get("x-match")
        .and_then(field_as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("any"));
    let criteria: Vec<(&String, &super::codec::FieldValue)> = binding_args
        .iter()
        .filter(|(k, _)| !k.starts_with("x-"))
        .collect();
    if criteria.is_empty() {
        return true;
    }
    let Some(hdrs) = msg_headers else {
        return false;
    };
    if match_any {
        criteria.iter().any(|(k, v)| hdrs.get(*k) == Some(*v))
    } else {
        criteria.iter().all(|(k, v)| hdrs.get(*k) == Some(*v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amqp::codec::FieldValue;

    #[test]
    fn topic_wildcard_edge_cases() {
        assert!(topic_matches("#", ""));
        assert!(topic_matches("#", "a.b.c"));
        assert!(topic_matches("a.*", "a.b"));
        assert!(!topic_matches("a.*", "a.b.c"));
        assert!(topic_matches("a.#", "a"));
        assert!(topic_matches("a.#", "a.b.c"));
        assert!(topic_matches("#.c", "c"));
        assert!(topic_matches("#.c", "a.b.c"));
        assert!(topic_matches("*.orange.*", "quick.orange.rabbit"));
        assert!(!topic_matches("*.orange.*", "quick.orange.male.rabbit"));
        assert!(topic_matches("lazy.#", "lazy.pink.rabbit"));
    }

    #[test]
    fn headers_all_and_any_matching() {
        let mut bind_all = FieldTable::new();
        bind_all.insert("x-match".into(), FieldValue::LongString(b"all".to_vec()));
        bind_all.insert("format".into(), FieldValue::LongString(b"pdf".to_vec()));
        bind_all.insert("type".into(), FieldValue::LongString(b"report".to_vec()));

        let mut msg = FieldTable::new();
        msg.insert("format".into(), FieldValue::LongString(b"pdf".to_vec()));
        assert!(!headers_matches(&bind_all, Some(&msg)));
        msg.insert("type".into(), FieldValue::LongString(b"report".to_vec()));
        assert!(headers_matches(&bind_all, Some(&msg)));

        let mut bind_any = bind_all.clone();
        bind_any.insert("x-match".into(), FieldValue::LongString(b"any".to_vec()));
        let mut msg2 = FieldTable::new();
        msg2.insert("type".into(), FieldValue::LongString(b"report".to_vec()));
        assert!(headers_matches(&bind_any, Some(&msg2)));
    }
}
