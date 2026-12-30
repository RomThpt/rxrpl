use std::sync::Arc;

use rxrpl_overlay::PeerInfo;
use serde_json::{Value, json};

use crate::context::ServerContext;
use crate::error::RpcServerError;

/// Derive both the rows and the count from the same overlay snapshot.
pub async fn peers(_params: Value, ctx: &Arc<ServerContext>) -> Result<Value, RpcServerError> {
    let peers: Vec<_> = ctx
        .connected_peers()
        .iter()
        .map(|peer| peer_json(peer))
        .collect();
    Ok(json!({
        "peers": peers,
        "peer_count": peers.len(),
        "cluster": {},
    }))
}

fn peer_json(peer: &PeerInfo) -> Value {
    let mut entry = json!({
        "address": peer.address,
        "uptime": peer.connected_at.elapsed().as_secs(),
    });
    if peer.inbound {
        entry["inbound"] = Value::Bool(true);
    }
    if let Some(key) = peer.public_key_base58() {
        entry["public_key"] = Value::String(key);
    }
    if let Some(version) = peer.software.version() {
        entry["version"] = Value::String(version);
    }
    if let Some(ms) = peer.reputation.avg_latency_ms() {
        entry["latency"] = ms.into();
    }
    entry
}
