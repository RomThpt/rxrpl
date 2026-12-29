use std::collections::VecDeque;
use std::sync::Arc;

use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_config::ServerConfig;
use rxrpl_ledger::Ledger;
use rxrpl_protocol::keylet;
use rxrpl_rpc_server::{NetworkValidatedSnapshot, RpcServerError, ServerContext, handlers};
use rxrpl_tx_engine::{FeeSettings, TransactorRegistry, TxEngine};
use serde_json::json;
use tokio::sync::RwLock;

const GENESIS_ADDR: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

fn make_engine() -> TxEngine {
    let mut registry = TransactorRegistry::new();
    rxrpl_tx_engine::handlers::register_phase_a(&mut registry);
    TxEngine::new_without_sig_check(registry)
}

fn genesis_funded_ledger() -> Ledger {
    let mut genesis = Ledger::genesis();

    let account_id = decode_account_id(GENESIS_ADDR).unwrap();
    let key = keylet::account(&account_id);

    let account = json!({
        "LedgerEntryType": "AccountRoot",
        "Account": GENESIS_ADDR,
        "Balance": genesis.header.drops.to_string(),
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": 0,
    });
    let data = serde_json::to_vec(&account).unwrap();
    genesis.put_state(key, data).unwrap();
    genesis.close(0, 0).unwrap();

    Ledger::new_open(&genesis)
}

fn test_ctx_with_ledger() -> Arc<ServerContext> {
    let ledger = genesis_funded_ledger();
    let engine = make_engine();
    let fees = FeeSettings::default();

    let mut closed = VecDeque::new();
    // Add the genesis as a closed ledger
    let genesis_closed = {
        let mut g = Ledger::genesis();
        let account_id = decode_account_id(GENESIS_ADDR).unwrap();
        let key = keylet::account(&account_id);
        let account = json!({
            "LedgerEntryType": "AccountRoot",
            "Account": GENESIS_ADDR,
            "Balance": g.header.drops.to_string(),
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        let data = serde_json::to_vec(&account).unwrap();
        g.put_state(key, data).unwrap();
        g.close(0, 0).unwrap();
        g
    };
    closed.push_back(genesis_closed);

    ServerContext::with_node_state(
        ServerConfig::default(),
        Arc::new(RwLock::new(ledger)),
        Arc::new(RwLock::new(closed)),
        Arc::new(engine),
        Arc::new(fees),
        None,
        None,
        None,
    )
}

// -- account_info tests --

#[tokio::test]
async fn account_info_existing_account() {
    let ctx = test_ctx_with_ledger();
    let params = json!({ "account": GENESIS_ADDR });

    let result = rxrpl_rpc_server::handlers::account_info(params, &ctx)
        .await
        .unwrap();

    assert!(result["account_data"]["Balance"].as_str().is_some());
    assert_eq!(result["account_data"]["Account"], GENESIS_ADDR);
    assert_eq!(result["ledger_current_index"], 2);
}

#[tokio::test]
async fn account_info_nonexistent_account() {
    use rxrpl_rpc_server::RpcServerError;
    let ctx = test_ctx_with_ledger();
    let params = json!({ "account": "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe" });

    let err = rxrpl_rpc_server::handlers::account_info(params, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, RpcServerError::AccountNotFound));
    assert_eq!(err.token(), "actNotFound");
    assert_eq!(err.numeric_code(), 19);
}

#[tokio::test]
#[allow(non_snake_case)]
async fn account_info_malformed_account_returns_token_actMalformed() {
    use rxrpl_rpc_server::RpcServerError;
    let ctx = test_ctx_with_ledger();
    let params = json!({ "account": "not_a_valid_address" });

    let err = rxrpl_rpc_server::handlers::account_info(params, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, RpcServerError::AccountMalformed));
    assert_eq!(err.token(), "actMalformed");
    assert_eq!(err.numeric_code(), 35);
}

#[tokio::test]
async fn account_info_missing_param() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::account_info(params, &ctx).await;
    assert!(result.is_err());
}

// -- ledger tests --

#[tokio::test]
async fn ledger_current() {
    let ctx = test_ctx_with_ledger();
    let params = json!({ "ledger_index": "current" });

    let result = rxrpl_rpc_server::handlers::ledger(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["ledger"]["ledger_index"], 2);
    assert_eq!(result["ledger"]["closed"], false);
}

#[tokio::test]
async fn ledger_closed() {
    let ctx = test_ctx_with_ledger();
    let params = json!({ "ledger_index": "closed" });

    let result = rxrpl_rpc_server::handlers::ledger(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["ledger"]["ledger_index"], 1);
    assert_eq!(result["ledger"]["closed"], true);
}

#[tokio::test]
async fn ledger_by_index() {
    let ctx = test_ctx_with_ledger();
    let params = json!({ "ledger_index": "1" });

    let result = rxrpl_rpc_server::handlers::ledger(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["ledger"]["ledger_index"], 1);
}

#[tokio::test]
async fn ledger_not_found() {
    use rxrpl_rpc_server::RpcServerError;
    let ctx = test_ctx_with_ledger();
    let params = json!({ "ledger_index": "999" });

    let err = rxrpl_rpc_server::handlers::ledger(params, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, RpcServerError::LedgerNotFound));
    assert_eq!(err.token(), "lgrNotFound");
}

#[tokio::test]
async fn ledger_not_found_with_numeric_index() {
    use rxrpl_rpc_server::RpcServerError;
    let ctx = test_ctx_with_ledger();
    // rippled accepts ledger_index as a JSON number; rxrpl must as well
    // and must error rather than silently fall back to current.
    let params = json!({ "ledger_index": 999_999_999u64 });

    let err = rxrpl_rpc_server::handlers::ledger(params, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, RpcServerError::LedgerNotFound));
}

// -- ledger_closed tests --

#[tokio::test]
async fn ledger_closed_handler() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::ledger_closed(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["ledger_index"], 1);
    assert!(result["ledger_hash"].as_str().is_some());
}

// -- fee tests --

#[tokio::test]
async fn fee_handler() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::fee(params, &ctx).await.unwrap();

    assert_eq!(result["drops"]["base_fee"], "10");
    assert_eq!(result["ledger_current_index"], 2);
}

// -- server_info tests --

#[tokio::test]
async fn server_info_with_ledger() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::server_info(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["info"]["complete_ledgers"], "1-1");
    assert_eq!(result["info"]["ledger_current_index"], 2);
}

/// Reproduces the kurtosis-observed pattern: catchup adopts only the tip at
/// each cycle, leaving the closed_ledgers deque sparse. The RPC must report
/// the real holes instead of pretending we have a continuous range.
#[tokio::test]
async fn server_info_complete_ledgers_reports_real_holes() {
    let ledger = genesis_funded_ledger();
    let engine = make_engine();
    let fees = FeeSettings::default();

    let mut closed = VecDeque::new();
    for seq in [1u32, 3, 5, 7, 8, 9, 11, 12, 15] {
        let mut l = Ledger::genesis();
        l.header.sequence = seq;
        l.close(0, 0).unwrap();
        closed.push_back(l);
    }

    let ctx = ServerContext::with_node_state(
        ServerConfig::default(),
        Arc::new(RwLock::new(ledger)),
        Arc::new(RwLock::new(closed)),
        Arc::new(engine),
        Arc::new(fees),
        None,
        None,
        None,
    );

    let result = rxrpl_rpc_server::handlers::server_info(json!({}), &ctx)
        .await
        .unwrap();

    assert_eq!(
        result["info"]["complete_ledgers"],
        "1-1,3-3,5-5,7-9,11-12,15-15"
    );
}

// -- network-validated ledger selection --

async fn network_ctx() -> (Arc<ServerContext>, NetworkValidatedSnapshot) {
    let mut ctx = test_ctx_with_ledger();
    let snapshot = {
        let closed = ctx.closed_ledgers.as_ref().unwrap().read().await;
        let header = &closed.back().unwrap().header;
        NetworkValidatedSnapshot {
            seq: header.sequence,
            hash: header.hash,
            close_time: header.close_time,
        }
    };
    ctx.attach_network_id(21337);
    ctx.attach_network_validated(Arc::new(std::sync::RwLock::new(snapshot)));
    (ctx, snapshot)
}

async fn assert_validated_unavailable(ctx: &Arc<ServerContext>) {
    let params = json!({"ledger_index": "validated"});
    for result in [
        handlers::ledger(params.clone(), ctx).await,
        handlers::ledger_info(params, ctx).await,
    ] {
        assert!(matches!(result, Err(RpcServerError::LedgerNotFound)));
    }
}

async fn assert_network_status(
    ctx: &Arc<ServerContext>,
    expected: Option<NetworkValidatedSnapshot>,
    complete: &str,
) {
    let server = handlers::server_info(json!({}), ctx).await.unwrap();
    let consensus = handlers::consensus_info(json!({}), ctx).await.unwrap();
    let info = &server["info"];
    assert_eq!(info["network_id"], 21337);
    assert_eq!(consensus["info"]["network_id"], 21337);
    assert_eq!(info["complete_ledgers"], complete);
    assert_eq!(
        consensus["info"]["validated_ledger"],
        expected.map_or(0, |s| s.seq)
    );
    if let Some(tip) = expected {
        assert_eq!(info["validated_ledger"]["seq"], tip.seq);
        assert_eq!(info["validated_ledger"]["hash"], tip.hash.to_string());
    } else {
        assert!(info.get("validated_ledger").is_none());
    }
}

#[tokio::test]
async fn network_startup_does_not_validate_local_close() {
    let mut ctx = test_ctx_with_ledger();
    ctx.attach_network_id(21337);
    ctx.attach_network_validated(Arc::new(std::sync::RwLock::default()));
    assert_network_status(&ctx, None, "empty").await;
    assert_validated_unavailable(&ctx).await;
    let closed = handlers::ledger(json!({"ledger_index": "closed"}), &ctx)
        .await
        .unwrap();
    assert_eq!(closed["ledger"]["ledger_index"], 1);
}

#[tokio::test]
async fn network_validated_tip_can_trail_the_latest_local_close() {
    let (ctx, tip) = network_ctx().await;
    let mut open = ctx.ledger.as_ref().unwrap().write().await;
    open.close(10, 0).unwrap();
    ctx.closed_ledgers
        .as_ref()
        .unwrap()
        .write()
        .await
        .push_back(open.clone());
    *open = Ledger::new_open(&open);
    drop(open);

    assert_network_status(&ctx, Some(tip), "1-1").await;
    for (selector, seq) in [("validated", 1), ("closed", 2), ("current", 3)] {
        let params = json!({"ledger_index": selector});
        for result in [
            handlers::ledger(params.clone(), &ctx).await.unwrap(),
            handlers::ledger_info(params, &ctx).await.unwrap(),
        ] {
            assert_eq!(result["ledger"]["ledger_index"], seq);
            if selector == "validated" {
                assert_eq!(result["ledger"]["ledger_hash"], tip.hash.to_string());
            }
        }
    }
}

#[tokio::test]
async fn network_validated_rejects_same_sequence_with_different_hash() {
    let (ctx, tip) = network_ctx().await;
    let history = ctx.closed_ledgers.as_ref().unwrap();
    let mut closed = history.write().await;
    let matching = closed.back().unwrap().clone();
    closed.back_mut().unwrap().header.hash = rxrpl_primitives::Hash256([0x42; 32]);
    drop(closed);

    assert_network_status(&ctx, Some(tip), "empty").await;
    assert_validated_unavailable(&ctx).await;

    // A competing local close at the same sequence must not hide a match.
    history.write().await.push_front(matching);
    assert_network_status(&ctx, Some(tip), "1-1").await;
    let result = handlers::ledger(json!({"ledger_index": "validated"}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["ledger"]["ledger_hash"], tip.hash.to_string());
}

#[tokio::test]
async fn network_validated_requires_the_matching_sequence_in_local_history() {
    let (ctx, tip) = network_ctx().await;
    let history = ctx.closed_ledgers.as_ref().unwrap();
    history.write().await.back_mut().unwrap().header.sequence += 1;
    assert_network_status(&ctx, Some(tip), "empty").await;
    assert_validated_unavailable(&ctx).await;

    history.write().await.clear();
    assert_network_status(&ctx, Some(tip), "empty").await;
    assert_validated_unavailable(&ctx).await;
}

#[tokio::test]
async fn standalone_validated_uses_local_close_even_with_network_id() {
    let mut ctx = test_ctx_with_ledger();
    ctx.attach_network_id(0);
    let result = handlers::ledger(json!({"ledger_index": "validated"}), &ctx)
        .await
        .unwrap();
    let server = handlers::server_info(json!({}), &ctx).await.unwrap();
    let consensus = handlers::consensus_info(json!({}), &ctx).await.unwrap();
    assert_eq!(result["ledger"]["ledger_index"], 1);
    assert_eq!(server["info"]["network_id"], 0);
    assert_eq!(server["info"]["validated_ledger"]["seq"], 1);
    assert_eq!(consensus["info"]["validated_ledger"], 1);
}

#[tokio::test]
async fn reporting_validated_uses_latest_stored_header() {
    use rxrpl_storage::{InMemoryLedgerStore, LedgerStore};

    let store = Arc::new(InMemoryLedgerStore::new());
    store.store_ledger(17, &[0xab; 32], &[]).unwrap();
    let ctx = ServerContext::for_reporting(ServerConfig::default(), String::new(), store);
    let result = handlers::ledger(json!({"ledger_index": "validated"}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["ledger"]["ledger_index"], 17);
    assert_eq!(result["ledger"]["ledger_hash"], "ab".repeat(32));
}

// -- ledger_current tests --

#[tokio::test]
async fn ledger_current_handler() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::ledger_current(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["ledger_current_index"], 2);
}

// -- tx tests --

#[tokio::test]
async fn tx_not_found() {
    let ctx = test_ctx_with_ledger();
    let hash = "0".repeat(64);
    let params = json!({ "transaction": hash });

    let result = rxrpl_rpc_server::handlers::tx(params, &ctx).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn tx_invalid_hash() {
    use rxrpl_rpc_server::RpcServerError;
    let ctx = test_ctx_with_ledger();
    let params = json!({ "transaction": "not-a-hash" });

    let err = rxrpl_rpc_server::handlers::tx(params, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, RpcServerError::InvalidParams(_)));
    assert_eq!(err.token(), "invalidParams");
}

// -- domain attestation RPC tests (F-B4) --

#[tokio::test]
async fn server_info_includes_domain_verification_when_attached() {
    let mut ctx = test_ctx_with_ledger();
    let snap = Arc::new(RwLock::new(json!({
        "local": {
            "verified": true,
            "domain": "xrpl.example.com",
            "status": "verified",
            "last_check": 1700000000u64
        },
        "validators": []
    })));
    ctx.attach_domain_attestation_status(snap);
    let result = rxrpl_rpc_server::handlers::server_info(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["info"]["domain_verification"]["status"], "verified");
    assert_eq!(
        result["info"]["domain_verification"]["domain"],
        "xrpl.example.com"
    );
}

#[tokio::test]
async fn server_info_omits_domain_verification_when_unattached() {
    let ctx = test_ctx_with_ledger();
    let result = rxrpl_rpc_server::handlers::server_info(json!({}), &ctx)
        .await
        .unwrap();
    assert!(result["info"].get("domain_verification").is_none());
}

#[tokio::test]
async fn validators_exposes_validator_domains_array() {
    let mut ctx = test_ctx_with_ledger();
    let snap = Arc::new(RwLock::new(json!({
        "local": {},
        "validators": [
            {
                "public_key": "ED1234",
                "domain": "v1.example.com",
                "verification_status": "verified",
                "last_verified": 1700000000u64
            }
        ]
    })));
    ctx.attach_domain_attestation_status(snap);
    let result = rxrpl_rpc_server::handlers::validators(json!({}), &ctx)
        .await
        .unwrap();
    let arr = result["validator_domains"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["public_key"], "ED1234");
    assert_eq!(arr[0]["verification_status"], "verified");
}

#[tokio::test]
async fn validators_returns_empty_domains_when_unattached() {
    let ctx = test_ctx_with_ledger();
    let result = rxrpl_rpc_server::handlers::validators(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["validator_domains"], json!([]));
}

// -- peers handler tests --

#[tokio::test]
async fn peers_returns_shape() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::peers(params, &ctx)
        .await
        .unwrap();

    // Required fields per rippled `peers` response contract.
    assert!(result["peers"].is_array(), "peers must be an array");
    assert!(
        result["peer_count"].is_u64() || result["peer_count"].is_number(),
        "peer_count must be numeric"
    );
}

// -- validators handler tests --

#[tokio::test]
async fn validators_returns_shape() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::validators(params, &ctx)
        .await
        .unwrap();

    // Required fields per rippled `validators` response contract.
    assert!(result["validation_quorum"].is_number());
    assert!(result["trusted_validator_keys"].is_array());
    assert!(result["publisher_lists"].is_array());
    // New: surface the configured quorum status block.
    assert!(result["validator_list"].is_object());
}

// -- ledger_info handler tests --

#[tokio::test]
async fn ledger_info_returns_age_and_txn_count() {
    let ctx = test_ctx_with_ledger();
    let params = json!({});

    let result = rxrpl_rpc_server::handlers::ledger_info(params, &ctx)
        .await
        .unwrap();

    assert!(result["ledger"].is_object());
    let l = &result["ledger"];
    assert_eq!(l["ledger_index"], 2);
    assert!(l["ledger_hash"].is_string());
    assert!(l["parent_hash"].is_string());
    assert!(l["age_seconds"].is_number(), "must report age_seconds");
    assert!(
        l["transaction_count"].is_number(),
        "must report transaction_count"
    );
    assert!(l["closed"].is_boolean());
}

#[tokio::test]
async fn ledger_info_validated_variant() {
    let ctx = test_ctx_with_ledger();
    let params = json!({ "ledger_index": "validated" });

    let result = rxrpl_rpc_server::handlers::ledger_info(params, &ctx)
        .await
        .unwrap();

    let l = &result["ledger"];
    assert_eq!(l["ledger_index"], 1);
    assert_eq!(l["closed"], true);
}

// -- manifest tests (B5) --

fn make_ctx_with_local_manifest_snapshot()
-> (Arc<ServerContext>, rxrpl_rpc_server::LocalManifestSnapshot) {
    let snapshot = rxrpl_rpc_server::LocalManifestSnapshot {
        master_public_key: vec![0xED; 33],    // ed25519 prefix
        ephemeral_public_key: vec![0x02; 33], // secp256k1 compressed prefix
        sequence: 7,
        domain: Some("b5.example.com".into()),
        raw_bytes: vec![0xCA, 0xFE, 0xBA, 0xBE],
        last_rotated_unix: 1_700_000_000,
    };
    let ctx = test_ctx_with_ledger();
    ctx.set_local_manifest(snapshot.clone()).expect("set once");
    (ctx, snapshot)
}

#[tokio::test]
async fn manifest_returns_local_manifest_when_master_pubkey_matches() {
    let (ctx, snapshot) = make_ctx_with_local_manifest_snapshot();
    let master_hex = hex::encode(&snapshot.master_public_key);

    let params = json!({ "public_key": master_hex });
    let result = rxrpl_rpc_server::handlers::manifest(params, &ctx)
        .await
        .unwrap();

    assert_eq!(result["details"]["seq"], 7, "manifest sequence returned");
    assert_eq!(result["details"]["domain"], "b5.example.com");
    assert!(
        result["manifest"].as_str().is_some(),
        "manifest base64 string returned"
    );
}

#[tokio::test]
async fn manifest_returns_local_manifest_when_signing_pubkey_matches() {
    let (ctx, snapshot) = make_ctx_with_local_manifest_snapshot();
    let signing_hex = hex::encode(&snapshot.ephemeral_public_key);

    let params = json!({ "public_key": signing_hex });
    let result = rxrpl_rpc_server::handlers::manifest(params, &ctx)
        .await
        .unwrap();

    assert!(
        result["manifest"].as_str().is_some(),
        "lookup by ephemeral pubkey also returns the manifest"
    );
}

#[tokio::test]
async fn manifest_returns_null_when_pubkey_does_not_match() {
    let (ctx, _) = make_ctx_with_local_manifest_snapshot();

    let params = json!({ "public_key": "01".repeat(33) });
    let result = rxrpl_rpc_server::handlers::manifest(params, &ctx)
        .await
        .unwrap();

    assert!(
        result["manifest"].is_null(),
        "manifest must be null for unknown public_key"
    );
}

#[tokio::test]
async fn manifest_returns_null_when_no_local_manifest_configured() {
    let ctx = test_ctx_with_ledger(); // no local manifest set
    let params = json!({ "public_key": "00".repeat(33) });
    let result = rxrpl_rpc_server::handlers::manifest(params, &ctx)
        .await
        .unwrap();
    assert!(result["manifest"].is_null());
}

// -- validator_info tests (B7a) --

#[tokio::test]
async fn validator_info_returns_not_configured_without_identity() {
    let ctx = test_ctx_with_ledger();
    let result = rxrpl_rpc_server::handlers::validator_info(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["validator"]["status"], "not_configured");
}

#[tokio::test]
async fn validator_info_returns_full_snapshot_when_configured() {
    let (ctx, snapshot) = make_ctx_with_local_manifest_snapshot();
    let result = rxrpl_rpc_server::handlers::validator_info(json!({}), &ctx)
        .await
        .unwrap();
    let v = &result["validator"];
    assert_eq!(v["status"], "active");
    assert_eq!(v["seq"], 7);
    assert_eq!(v["domain"], "b5.example.com");
    assert_eq!(v["master_key"], hex::encode(&snapshot.master_public_key));
    assert_eq!(
        v["signing_key"],
        hex::encode(&snapshot.ephemeral_public_key)
    );
    assert_ne!(v["master_key"], v["signing_key"]);
    assert!(v["master_key_n"].as_str().unwrap().starts_with('n'));
    assert!(v["signing_key_n"].as_str().unwrap().starts_with('n'));
    assert!(!v["manifest"].as_str().unwrap().is_empty());
    assert_eq!(v["last_rotated_unix"], 1_700_000_000u64);
}

#[tokio::test]
async fn validator_info_does_not_leak_seeds_or_private_keys() {
    let (ctx, _) = make_ctx_with_local_manifest_snapshot();
    let result = rxrpl_rpc_server::handlers::validator_info(json!({}), &ctx)
        .await
        .unwrap();
    let serialized = serde_json::to_string(&result).unwrap();
    for forbidden in [
        "master_secret",
        "ephemeral_seed",
        "private_key",
        "secret_key",
        "seed",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "validator_info response leaked '{forbidden}': {serialized}",
        );
    }
}

#[tokio::test]
async fn validator_info_master_key_n_matches_rippled_base58() {
    let entropy = rxrpl_codec::address::seed::decode_seed("sneWFZcEqA8TUA5BmJ38xsqaR7dFb")
        .expect("known-good family seed must decode")
        .0;
    let seed = rxrpl_crypto::Seed::from_bytes(entropy);
    let id = rxrpl_overlay::identity::NodeIdentity::from_seed(&seed);
    let master_pub = id.public_key_bytes().to_vec();

    let snapshot = rxrpl_rpc_server::LocalManifestSnapshot {
        master_public_key: master_pub,
        ephemeral_public_key: vec![0x02; 33],
        sequence: 1,
        domain: None,
        raw_bytes: vec![0xAA],
        last_rotated_unix: 0,
    };
    let ctx = test_ctx_with_ledger();
    ctx.set_local_manifest(snapshot).unwrap();

    let result = rxrpl_rpc_server::handlers::validator_info(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        result["validator"]["master_key_n"],
        "n9LXMXFTeVL6o9fxdFHfeVZWf6YzWCBzt7YyeK1HV7wZ4ZFRNgUV",
    );
}

#[tokio::test]
async fn validator_info_returns_revoked_when_seq_is_u32_max() {
    let snapshot = rxrpl_rpc_server::LocalManifestSnapshot {
        master_public_key: vec![0xED; 33],
        ephemeral_public_key: vec![0x02; 33],
        sequence: u32::MAX,
        domain: None,
        raw_bytes: vec![0xBB],
        last_rotated_unix: 0,
    };
    let ctx = test_ctx_with_ledger();
    ctx.set_local_manifest(snapshot).unwrap();

    let result = rxrpl_rpc_server::handlers::validator_info(json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["validator"]["status"], "revoked");
}
