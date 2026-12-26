//! rcache HTTP GET / Raft join / depart / voter membership handlers (`18-4` split).

use super::*;

/// Go `doGet`: empty key -> zero-byte body; token mismatch -> "\n";
/// otherwise the live FSM value + "\n" (both-empty tokens pass).
pub(super) fn do_get(kv: &KvMap, token: &str, params: &[(String, String)]) -> String {
    let key = first_param(params, "key");
    if key.is_empty() {
        eprintln!("doGet() error, get nil key");
        return String::new();
    }
    let mut ret = String::new();
    if utils::ct_eq(
        first_param(params, "raft-token").as_bytes(),
        token.as_bytes(),
    ) {
        ret = kv
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
            .unwrap_or_default();
    }
    format!("{ret}\n")
}

/// Response pair (status line + body) shared by the membership-mutating
/// routes so a wrong token can answer 401 instead of the Go original's
/// fake "ok".
type RouteResponse = (&'static str, String);

/// Go `doJoin`, with two deviations from the Go bug set: a wrong token
/// answers `401 unauthorized` instead of a fake "ok", and the mux-held
/// section is bounded by [`MEMBERSHIP_TIMEOUT`].
pub(super) async fn do_join(
    raft: &RdbRaft,
    mux: &MembershipMux,
    token: &str,
    params: &[(String, String)],
) -> RouteResponse {
    let peer = first_param(params, "peerAddress");
    if peer.is_empty() {
        eprintln!("invalid PeerAddress");
        return ("200 OK", "invalid peerAddress\n".to_string());
    }
    if !utils::ct_eq(
        first_param(params, "raft-token").as_bytes(),
        token.as_bytes(),
    ) {
        eprintln!("join cluster failed");
        return ("401 Unauthorized", "unauthorized\n".to_string());
    }
    // Hold the membership mux across the WHOLE add_learner -> read
    // voters -> change_membership sequence (not just change_membership):
    // the voter snapshot must not change under the caller. add_learner
    // blocks until the learner catches up, so an unreachable peer would
    // hold the mux forever; the timeout releases it and answers the same
    // internal-error body as a failed membership change.
    let joined = tokio::time::timeout(MEMBERSHIP_TIMEOUT, async {
        let _membership = mux.lock().await;
        add_voter(raft, peer).await
    })
    .await;
    match joined {
        Ok(Ok(())) => ("200 OK", "ok".to_string()),
        Ok(Err(e)) => {
            eprintln!("Error joining peer to raft, peeraddress:{peer}, err:{e}, code:500");
            ("200 OK", "internal error\n".to_string())
        }
        Err(_) => {
            eprintln!(
                "Error joining peer to raft, peeraddress:{peer}, \
                 err:membership change timed out after {}s, code:500",
                MEMBERSHIP_TIMEOUT.as_secs()
            );
            ("200 OK", "internal error\n".to_string())
        }
    }
}

/// Go `doDepart`; same skeleton as `doJoin` (same 401-on-wrong-token and
/// mux timeout deviations).
pub(super) async fn do_depart(
    raft: &RdbRaft,
    mux: &MembershipMux,
    token: &str,
    params: &[(String, String)],
) -> RouteResponse {
    let peer = first_param(params, "peerAddress");
    if peer.is_empty() {
        eprintln!("invalid PeerAddress");
        return ("200 OK", "invalid peerAddress\n".to_string());
    }
    if !utils::ct_eq(
        first_param(params, "raft-token").as_bytes(),
        token.as_bytes(),
    ) {
        eprintln!("join cluster failed");
        return ("401 Unauthorized", "unauthorized\n".to_string());
    }
    // Same serialization as `/join`: a departing peer must not be
    // computed from a voter snapshot a concurrent join is replacing.
    // change_membership can also stall (e.g. a lost leader), so this
    // mux-held section is bounded just like `/join`'s.
    let departed = tokio::time::timeout(MEMBERSHIP_TIMEOUT, async {
        let _membership = mux.lock().await;
        remove_voter(raft, peer).await
    })
    .await;
    match departed {
        Ok(Ok(())) => ("200 OK", "ok".to_string()),
        Ok(Err(e)) => {
            eprintln!("Error depart peer to raft, peeraddress:{peer}, err:{e}, code:500");
            ("200 OK", "internal error\n".to_string())
        }
        Err(_) => {
            eprintln!(
                "Error depart peer to raft, peeraddress:{peer}, \
                 err:membership change timed out after {}s, code:500",
                MEMBERSHIP_TIMEOUT.as_secs()
            );
            ("200 OK", "internal error\n".to_string())
        }
    }
}

/// Go `AddVoter(id, addr, 0, 0)`: add as non-blocking learner first, wait
/// explicitly for replication catch-up (openraft 0.9.25's `add_learner(..., true)`
/// silently ignores wait timeouts and returns `Ok`), and rollback the learner
/// instead of promoting an unreachable peer to voter (which would poison a
/// 1-node cluster's quorum permanently).
async fn add_voter(raft: &RdbRaft, peer: &str) -> Result<(), String> {
    add_voter_with_timeout(raft, peer, LEARNER_CATCHUP_TIMEOUT).await
}

pub(super) async fn add_voter_with_timeout(
    raft: &RdbRaft,
    peer: &str,
    catchup_timeout: Duration,
) -> Result<(), String> {
    let id = transport::node_id_of(peer);
    let (self_id, already_voter) = {
        let m = raft.metrics().borrow().clone();
        let is_voter = m.membership_config.voter_ids().any(|v| v == id)
            && m.membership_config
                .membership()
                .get_node(&id)
                .map(String::as_str)
                == Some(peer);
        (m.id, is_voter)
    };
    if already_voter {
        return Ok(());
    }
    let resp = raft
        .add_learner(id, peer.to_string(), false)
        .await
        .map_err(|e| e.to_string())?;
    if id != self_id {
        let target_log_id = resp.log_id;
        let mut rx = raft.metrics();
        let caught_up = tokio::time::timeout(catchup_timeout, async {
            loop {
                let matched = {
                    let m = rx.borrow_and_update();
                    m.replication
                        .as_ref()
                        .and_then(|r| r.get(&id))
                        .and_then(|opt| *opt)
                        .is_some_and(|log_id| log_id >= target_log_id)
                };
                if matched {
                    return Ok::<(), &'static str>(());
                }
                if rx.changed().await.is_err() {
                    return Err("raft shut down");
                }
            }
        })
        .await;
        if !matches!(caught_up, Ok(Ok(()))) {
            let rollback = openraft::ChangeMembers::RemoveNodes(BTreeSet::from([id]));
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                raft.change_membership(rollback, false),
            )
            .await;
            return Err(format!(
                "learner {peer} did not catch up within {}ms",
                catchup_timeout.as_millis()
            ));
        }
    }
    let mut members: BTreeSet<NodeId> = raft
        .metrics()
        .borrow()
        .membership_config
        .voter_ids()
        .collect();
    members.insert(id);
    raft.change_membership(members, true)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Go `RemoveServer(id, 0, 0)`: voters minus the peer. Rejects removing the
/// sole remaining voter (would brick the cluster), and also allows removing
/// a lingering non-voter learner.
async fn remove_voter(raft: &RdbRaft, peer: &str) -> Result<(), String> {
    let id = transport::node_id_of(peer);
    let (voters, is_node) = {
        let m = raft.metrics().borrow().clone();
        let voters: BTreeSet<NodeId> = m.membership_config.voter_ids().collect();
        let is_node = m.membership_config.membership().get_node(&id).is_some();
        (voters, is_node)
    };
    if voters.contains(&id) {
        if voters.len() <= 1 {
            return Err("cannot remove the last voter".to_string());
        }
        let members: BTreeSet<NodeId> = voters.into_iter().filter(|v| *v != id).collect();
        // retain=false: the removed voter must leave the cluster entirely;
        // openraft's retain=true would keep it as a learner forever, so a
        // departed node could never really rejoin.
        raft.change_membership(members, false)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if is_node {
        let remove = openraft::ChangeMembers::RemoveNodes(BTreeSet::from([id]));
        raft.change_membership(remove, false)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    Err(format!("peer {peer} not found in configuration"))
}

/// Go `http.ResponseWriter` defaults: text/plain, explicit Content-Length,
/// Connection: close (one request per connection).
pub(super) async fn write_response(stream: &mut TcpStream, status: &str, body: &str) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.flush().await?;
        stream.shutdown().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "http write timeout"))?
}

