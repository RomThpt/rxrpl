use std::path::PathBuf;

use clap::Parser;
use rxrpl::Wallet;
use rxrpl_cli::{
    Cli, Commands, LogLevel, MetricsExport, RunMode, default_metrics_url, prometheus_to_json,
    resolve_replay_range, resolve_run_mode,
};
use serde_json::Value;

fn setup_logging(level: LogLevel) {
    use tracing_subscriber::EnvFilter;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level.to_string()));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    setup_logging(cli.log_level);

    if let Err(e) = run(cli).await {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

fn parse_key_type(s: &str) -> Result<rxrpl::KeyType, Box<dyn std::error::Error>> {
    match s {
        "ed25519" => Ok(rxrpl::KeyType::Ed25519),
        "secp256k1" => Ok(rxrpl::KeyType::Secp256k1),
        other => Err(format!("unknown key type: {other}").into()),
    }
}

/// Parse an amount string: plain integer = XRP drops, `value/currency/issuer` = IOU.
fn parse_amount(s: &str) -> Result<Value, Box<dyn std::error::Error>> {
    if let Some((value, rest)) = s.split_once('/') {
        let (currency, issuer) = rest
            .split_once('/')
            .ok_or_else(|| format!("invalid IOU format, expected value/currency/issuer: {s}"))?;
        Ok(serde_json::json!({
            "value": value,
            "currency": currency,
            "issuer": issuer
        }))
    } else {
        Ok(Value::String(s.to_string()))
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return Ok(());
        }

        Commands::Run {
            mode,
            genesis_account,
            close_interval,
            bind,
            sync_rpc,
            db_path,
            starting_ledger,
            standalone,
            network,
            reporting,
        } => {
            // Validate (without resolving — actual lookup happens on the
            // running node once the UNL has produced a trust anchor).
            let parsed_starting = starting_ledger
                .as_deref()
                .map(rxrpl_node::StartingLedger::parse)
                .transpose()
                .map_err(|e| {
                    eprintln!("Error: --starting-ledger: {e}");
                    std::process::exit(2)
                })
                .unwrap();
            if let Some(s) = parsed_starting.as_ref() {
                tracing::info!("checkpoint bootstrap requested: {:?}", s);
            }
            let mut config = if let Some(ref config_path) = cli.config {
                rxrpl_config::load_config(config_path)?
            } else {
                rxrpl_config::NodeConfig::default()
            };

            if let Some(ref dir) = cli.data_dir {
                config.database.path = dir.clone();
            }

            // --db-path implies a persistent backend unless the config
            // already set one explicitly to something other than the default.
            if let Some(ref path) = db_path {
                config.database.path = path.clone();
                if config.database.backend == "memory" {
                    config.database.backend = "rocksdb".into();
                }
            }

            if reporting {
                config.reporting.enabled = true;
                config.server.bind = bind.parse()?;
                return cmd_reporting_run(config).await;
            }

            let effective_mode = resolve_run_mode(mode, standalone, network);

            match effective_mode {
                RunMode::Standalone => {
                    config.server.bind = bind.parse()?;
                    return cmd_node_run(config, &genesis_account, close_interval).await;
                }
                RunMode::Network => {
                    return cmd_network_run(
                        config,
                        close_interval,
                        sync_rpc.as_deref(),
                        parsed_starting,
                    )
                    .await;
                }
            }
        }

        Commands::WalletPropose { key_type } => {
            let kt = parse_key_type(&key_type)?;
            let wallet = Wallet::generate(kt);
            let seed_encoded = wallet.seed_encoded()?;

            let result = serde_json::json!({
                "account_id": wallet.address,
                "key_type": key_type,
                "master_seed": seed_encoded,
                "public_key_hex": hex::encode_upper(wallet.public_key.as_bytes()),
            });
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }

        Commands::Subscribe { streams } => {
            let ws_url = if cli.url.starts_with("http") {
                cli.url
                    .replace("https://", "wss://")
                    .replace("http://", "ws://")
            } else {
                cli.url.clone()
            };

            let client = rxrpl::ClientBuilder::new(&ws_url).build_ws().await?;

            let result = client.subscribe(streams.clone()).await?;
            println!("Subscribed: {}", serde_json::to_string_pretty(&result)?);

            if let Some(mut stream) = client.subscription_stream() {
                loop {
                    match stream.next().await {
                        Ok(event) => {
                            println!("{}", serde_json::to_string_pretty(&event)?);
                        }
                        Err(e) => {
                            eprintln!("Stream error: {e}");
                            break;
                        }
                    }
                }
            }
            return Ok(());
        }

        Commands::Sign { seed, tx, key_type } => {
            return cmd_sign(&seed, &tx, &key_type);
        }

        Commands::Pay {
            from,
            to,
            amount,
            fee,
            key_type,
        } => {
            return cmd_pay(&cli.url, &from, &to, amount, fee.as_deref(), &key_type).await;
        }

        Commands::TrustSet {
            from,
            issuer,
            currency,
            limit,
            fee,
        } => {
            return cmd_trust_set(&cli.url, &from, &issuer, &currency, &limit, fee.as_deref())
                .await;
        }

        Commands::OfferCreate {
            from,
            taker_gets,
            taker_pays,
            fee,
        } => {
            return cmd_offer_create(&cli.url, &from, &taker_gets, &taker_pays, fee.as_deref())
                .await;
        }

        Commands::AccountDelete {
            from,
            destination,
            fee,
        } => {
            return cmd_account_delete(&cli.url, &from, &destination, fee.as_deref()).await;
        }

        // -- I-B3 operator commands --
        Commands::Peers { json } => {
            return cmd_peers(&cli.url, json).await;
        }
        Commands::Validators { json } => {
            return cmd_validators(&cli.url, json).await;
        }
        Commands::ValidatorInfo => {
            return cmd_validator_info(&cli.url).await;
        }
        Commands::Metrics { endpoint, export } => {
            let target = endpoint.unwrap_or_else(|| default_metrics_url(&cli.url));
            return cmd_metrics(&target, export).await;
        }
        Commands::ConfigValidate { path } => {
            let resolved = path.or(cli.config.clone());
            return cmd_config_validate(resolved.as_ref());
        }

        Commands::ReplaySegment {
            state,
            ledgers,
            checkpoint,
            start,
            end,
            output_state,
            resync_cmd,
            canonical_only,
            no_salt_recovery,
            compact,
        } => {
            let checkpoint = resolve_replay_range(checkpoint, start, end)?;
            return cmd_replay_segment(ReplaySegmentOptions {
                state: &state,
                ledgers: &ledgers,
                checkpoint,
                start,
                end,
                output_state: output_state.as_deref(),
                resync_cmd: resync_cmd.as_deref(),
                canonical_only,
                no_salt_recovery,
                compact,
            });
        }

        _ => {}
    }

    // All other commands use HTTP
    let client = rxrpl::ClientBuilder::new(&cli.url).build_http()?;

    let result: Value = match cli.command {
        Commands::ServerInfo { .. } => client.server_info().await?,
        Commands::AccountInfo { account } => client.account_info(&account).await?,
        Commands::AccountTx { account, limit } => client.account_tx(&account, Some(limit)).await?,
        Commands::Submit { tx_blob } => client.submit(&tx_blob).await?,
        Commands::Tx { hash } => client.tx(&hash).await?,
        Commands::Fee => client.fee().await?,
        Commands::LedgerClosed => client.ledger_closed().await?,
        Commands::Ledger { index } => client.ledger(&index).await?,
        Commands::AccountNfts { account } => client.account_nfts(&account).await?,
        Commands::Version
        | Commands::Run { .. }
        | Commands::WalletPropose { .. }
        | Commands::Subscribe { .. }
        | Commands::Sign { .. }
        | Commands::Pay { .. }
        | Commands::TrustSet { .. }
        | Commands::OfferCreate { .. }
        | Commands::AccountDelete { .. }
        | Commands::Peers { .. }
        | Commands::Validators { .. }
        | Commands::ValidatorInfo
        | Commands::Metrics { .. }
        | Commands::ConfigValidate { .. }
        | Commands::ReplaySegment { .. } => unreachable!(),
    };

    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn cmd_sign(
    seed_str: &str,
    tx_input: &str,
    key_type_str: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let kt = parse_key_type(key_type_str)?;
    let wallet = Wallet::from_seed_with_type(seed_str, kt)?;

    let tx_json: Value = if let Some(path) = tx_input.strip_prefix('@') {
        let content = std::fs::read_to_string(path)?;
        serde_json::from_str(&content)?
    } else {
        serde_json::from_str(tx_input)?
    };

    let (blob, hash) = wallet.sign_and_serialize(&tx_json)?;

    let result = serde_json::json!({
        "tx_blob": blob,
        "hash": hash.to_string(),
    });
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn cmd_pay(
    url: &str,
    seed_str: &str,
    to: &str,
    amount: u64,
    fee: Option<&str>,
    key_type_str: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let kt = parse_key_type(key_type_str)?;
    let wallet = Wallet::from_seed_with_type(seed_str, kt)?;

    let mut tx_json = serde_json::json!({
        "TransactionType": "Payment",
        "Account": wallet.address,
        "Destination": to,
        "Amount": amount.to_string(),
    });

    if let Some(f) = fee {
        tx_json["Fee"] = Value::String(f.to_string());
    }

    autofill_sign_submit(url, &wallet, &mut tx_json).await
}

async fn cmd_trust_set(
    url: &str,
    seed_str: &str,
    issuer: &str,
    currency: &str,
    limit: &str,
    fee: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let wallet = Wallet::from_seed(seed_str)?;

    let mut tx_json = serde_json::json!({
        "TransactionType": "TrustSet",
        "Account": wallet.address,
        "LimitAmount": {
            "currency": currency,
            "issuer": issuer,
            "value": limit
        }
    });

    if let Some(f) = fee {
        tx_json["Fee"] = Value::String(f.to_string());
    }

    autofill_sign_submit(url, &wallet, &mut tx_json).await
}

async fn cmd_offer_create(
    url: &str,
    seed_str: &str,
    taker_gets: &str,
    taker_pays: &str,
    fee: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let wallet = Wallet::from_seed(seed_str)?;

    let mut tx_json = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": wallet.address,
        "TakerGets": parse_amount(taker_gets)?,
        "TakerPays": parse_amount(taker_pays)?,
    });

    if let Some(f) = fee {
        tx_json["Fee"] = Value::String(f.to_string());
    }

    autofill_sign_submit(url, &wallet, &mut tx_json).await
}

async fn cmd_account_delete(
    url: &str,
    seed_str: &str,
    destination: &str,
    fee: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let wallet = Wallet::from_seed(seed_str)?;

    let mut tx_json = serde_json::json!({
        "TransactionType": "AccountDelete",
        "Account": wallet.address,
        "Destination": destination,
    });

    if let Some(f) = fee {
        tx_json["Fee"] = Value::String(f.to_string());
    }

    autofill_sign_submit(url, &wallet, &mut tx_json).await
}

async fn autofill_sign_submit(
    url: &str,
    wallet: &Wallet,
    tx_json: &mut Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let client = rxrpl::ClientBuilder::new(url).build_http()?;
    rxrpl::protocol::tx::autofill::autofill(tx_json, &client).await?;

    let (blob, hash) = wallet.sign_and_serialize(tx_json)?;
    let hash_hex = hash.to_string();

    eprintln!("Submitting tx {hash_hex}...");

    let result = client.submit_and_wait(&blob, &hash_hex, 30).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn cmd_node_run(
    config: rxrpl_config::NodeConfig,
    genesis_account: &str,
    close_interval: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let bind = config.server.bind;
    let node = rxrpl_node::Node::new_standalone(config, genesis_account)?;

    eprintln!("Starting standalone node...");
    eprintln!("  Genesis account: {genesis_account}");
    eprintln!("  RPC server: http://{bind}");
    eprintln!("  Close interval: {close_interval}s");

    node.run_standalone(close_interval).await?;
    Ok(())
}

async fn cmd_network_run(
    config: rxrpl_config::NodeConfig,
    close_interval: u64,
    sync_rpc_url: Option<&str>,
    starting_ledger: Option<rxrpl_node::StartingLedger>,
) -> Result<(), Box<dyn std::error::Error>> {
    let node = rxrpl_node::Node::new(config)?;

    eprintln!("Starting networked node...");
    eprintln!("  Close interval: {close_interval}s");
    match sync_rpc_url {
        Some(url) => eprintln!("  Sync RPC: {url}"),
        None => eprintln!("  Sync RPC: <none — discover via P2P>"),
    }
    if let Some(s) = starting_ledger {
        eprintln!("  Starting ledger: {s:?}");
    }

    node.run_networked(close_interval, sync_rpc_url, starting_ledger)
        .await?;
    Ok(())
}

async fn cmd_reporting_run(
    config: rxrpl_config::NodeConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let bind = config.server.bind;
    let etl_source = config.reporting.etl_source.clone();
    let forward_url = config.reporting.forward_url.clone();

    let node = rxrpl_node::Node::new(config)?;

    eprintln!("Starting reporting-mode node...");
    eprintln!("  RPC server: http://{bind}");
    eprintln!("  ETL source: {etl_source}");
    eprintln!("  Forward URL: {forward_url}");

    node.run_reporting().await?;
    Ok(())
}

// -- I-B3 operator subcommand handlers --

async fn cmd_peers(url: &str, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let client = rxrpl::ClientBuilder::new(url).build_http()?;
    let result: Value = client.request("peers", serde_json::json!({})).await?;

    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    let peers = result["peers"].as_array().cloned().unwrap_or_default();
    let count = result["peer_count"].as_u64().unwrap_or(peers.len() as u64);
    println!("peer_count: {count}");
    if peers.is_empty() {
        println!("(no peers connected)");
        return Ok(());
    }
    println!("{:<40} {:<12} {:<10}", "address", "ledger", "state");
    for p in peers {
        let addr = p["address"].as_str().unwrap_or("-");
        let ledger = p["ledger"].as_u64().unwrap_or(0);
        let state = p["state"].as_str().unwrap_or("-");
        println!("{addr:<40} {ledger:<12} {state:<10}");
    }
    Ok(())
}

async fn cmd_validators(url: &str, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let client = rxrpl::ClientBuilder::new(url).build_http()?;
    let result: Value = client.request("validators", serde_json::json!({})).await?;

    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    let quorum = result["validation_quorum"].as_u64().unwrap_or(0);
    let trusted = result["trusted_validator_keys"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    let publishers = result["publisher_lists"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    println!("validation_quorum:        {quorum}");
    println!("trusted_validator_keys:   {trusted}");
    println!("publisher_lists:          {publishers}");
    Ok(())
}

async fn cmd_validator_info(url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let client = rxrpl::ClientBuilder::new(url).build_http()?;
    let result: Value = client
        .request("validator_info", serde_json::json!({}))
        .await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn cmd_metrics(url: &str, export: MetricsExport) -> Result<(), Box<dyn std::error::Error>> {
    let body = reqwest::get(url).await?.error_for_status()?.text().await?;
    match export {
        MetricsExport::Prometheus => {
            print!("{body}");
        }
        MetricsExport::Json => {
            let v = prometheus_to_json(&body);
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
    }
    Ok(())
}

struct ReplaySegmentOptions<'a> {
    state: &'a std::path::Path,
    ledgers: &'a [PathBuf],
    checkpoint: u64,
    start: u64,
    end: u64,
    output_state: Option<&'a std::path::Path>,
    resync_cmd: Option<&'a str>,
    canonical_only: bool,
    no_salt_recovery: bool,
    compact: bool,
}

fn cmd_replay_segment(
    ReplaySegmentOptions {
        state,
        ledgers,
        checkpoint,
        start,
        end,
        output_state,
        resync_cmd,
        canonical_only,
        no_salt_recovery,
        compact,
    }: ReplaySegmentOptions<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    use rxrpl_node::replay_worker::{ReplayOptions, replay_segment_from_file};

    let ledger_blobs: Vec<Vec<u8>> = ledgers
        .iter()
        .map(std::fs::read)
        .collect::<Result<_, _>>()?;
    let refs: Vec<&[u8]> = ledger_blobs.iter().map(Vec::as_slice).collect();
    let emit = |r| {
        let line = replay_ledger_json(&r, compact);
        println!(
            "{}",
            serde_json::to_string(&line).map_err(|e| e.to_string())?
        );
        Ok(())
    };
    let options = ReplayOptions {
        canonical_only,
        no_salt_recovery,
        resync_cmd,
    };
    let (summary, resume_ledger) =
        replay_segment_from_file(state, &refs, checkpoint, start, end, options, emit)?;
    if let (Some(path), Some(resume_ledger)) = (output_state, resume_ledger) {
        let tmp_path = PathBuf::from(format!("{}.tmp", path.display()));
        let file = std::fs::File::create(&tmp_path)?;
        let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
        let count = rxrpl_node::replay_worker::write_state_pack(
            &mut writer,
            u64::from(resume_ledger.header.sequence),
            &resume_ledger.state_map,
        )
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        use std::io::Write;
        writer.flush()?;
        drop(writer);
        std::fs::rename(&tmp_path, path)?;
        tracing::info!(
            checkpoint = resume_ledger.header.sequence,
            entries = count,
            path = %path.display(),
            "wrote replay checkpoint"
        );
    }
    let mut final_line = serde_json::json!({
        "summary": {
            "checkpoint": summary.checkpoint,
            "start": summary.start,
            "end": summary.end,
            "processed": summary.processed,
            "applied": summary.applied,
            "failed": summary.failed,
            "account_hash_mismatches": summary.account_hash_mismatches,
            "tx_hash_mismatches": summary.tx_hash_mismatches,
            "ledger_hash_mismatches": summary.ledger_hash_mismatches,
            "drops_mismatches": summary.drops_mismatches,
            "observed_order_replays": summary.observed_order_replays,
            "salt_recovered": summary.salt_recovered,
            "stopped_early": summary.stopped_early,
        }
    });
    if resync_cmd.is_some() {
        final_line["summary"]["resynced"] = Value::from(summary.resynced);
    }
    if canonical_only {
        final_line["summary"]["canonical_only"] = Value::Bool(true);
    }
    println!("{}", serde_json::to_string(&final_line)?);
    Ok(())
}

fn replay_ledger_json(r: &rxrpl_node::replay_worker::LedgerReport, compact: bool) -> Value {
    let omit_meta = compact
        && r.account_hash_match
        && r.tx_hash_match
        && r.ledger_hash_match
        && r.drops_match
        && r.failed == 0;
    let txs: Vec<Value> = r
        .txs
        .iter()
        .map(|t| {
            if omit_meta {
                serde_json::json!({ "txid": t.txid.to_string() })
            } else {
                serde_json::json!({
                    "txid": t.txid.to_string(),
                    "meta": hex::encode_upper(&t.meta_blob),
                })
            }
        })
        .collect();
    let mut line = serde_json::json!({
        "seq": r.seq,
        "observed_order_replay": r.observed_order_replay,
        "account_hash_match": r.account_hash_match,
        "tx_hash_match": r.tx_hash_match,
        "ledger_hash_match": r.ledger_hash_match,
        "drops_match": r.drops_match,
        "applied": r.applied,
        "failed": r.failed,
        "computed_account_hash": r.computed_account_hash.to_string(),
        "expected_account_hash": r.expected_account_hash.to_string(),
        "computed_tx_hash": r.computed_tx_hash.to_string(),
        "expected_tx_hash": r.expected_tx_hash.to_string(),
        "computed_ledger_hash": r.computed_ledger_hash.to_string(),
        "expected_ledger_hash": r.expected_ledger_hash.to_string(),
        "computed_drops": r.computed_drops,
        "expected_drops": r.expected_drops,
        "txs": txs,
    });
    if r.salt_recovered {
        line["salt_recovered"] = Value::Bool(true);
    }
    match &r.resync {
        Some(Ok(())) => line["resynced"] = Value::Bool(true),
        Some(Err(error)) => line["resync_error"] = Value::from(error.as_str()),
        None => {}
    }
    if let Some(diff) = &r.state_diff {
        line["state_diff"] = serde_json::json!(diff.entries);
        line["state_diff_complete"] = Value::Bool(diff.complete);
        if diff.truncated {
            line["state_diff_truncated"] = Value::Bool(true);
        }
    }
    line
}

fn cmd_config_validate(path: Option<&PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let path = path.ok_or("no config path provided (use --config or pass a path)")?;
    match rxrpl_config::load_config(path) {
        Ok(cfg) => {
            println!("OK: {}", path.display());
            println!("  server.bind:       {}", cfg.server.bind);
            println!("  peer.port:         {}", cfg.peer.port);
            println!("  database.backend:  {}", cfg.database.backend);
            println!("  network.id:        {}", cfg.network.network_id);
            Ok(())
        }
        Err(e) => Err(format!("config invalid ({}): {e}", path.display()).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_node::replay_worker::{
        LedgerReport, StateDiff, StateDiffEntry, StateDiffStatus, TxReport,
    };

    fn report() -> LedgerReport {
        LedgerReport {
            seq: 42,
            observed_order_replay: false,
            salt_recovered: false,
            account_hash_match: true,
            tx_hash_match: true,
            ledger_hash_match: true,
            drops_match: true,
            applied: 1,
            failed: 0,
            computed_account_hash: rxrpl::Hash256::ZERO,
            expected_account_hash: rxrpl::Hash256::ZERO,
            computed_tx_hash: rxrpl::Hash256::ZERO,
            expected_tx_hash: rxrpl::Hash256::ZERO,
            computed_ledger_hash: rxrpl::Hash256::ZERO,
            expected_ledger_hash: rxrpl::Hash256::ZERO,
            computed_drops: 100,
            expected_drops: 100,
            txs: vec![TxReport {
                txid: rxrpl::Hash256::ZERO,
                meta_blob: vec![0xAB, 0xCD],
            }],
            resync: None,
            state_diff: None,
        }
    }

    #[test]
    fn compact_replay_preserves_exactness_fields_and_txids() {
        let full = replay_ledger_json(&report(), false);
        let compact = replay_ledger_json(&report(), true);
        assert_eq!(full["txs"][0]["meta"], "ABCD");
        assert!(compact["txs"][0].get("meta").is_none());
        assert_eq!(compact["txs"][0]["txid"], full["txs"][0]["txid"]);
        for key in [
            "seq",
            "observed_order_replay",
            "account_hash_match",
            "tx_hash_match",
            "ledger_hash_match",
            "drops_match",
            "applied",
            "failed",
            "computed_account_hash",
            "expected_account_hash",
            "computed_tx_hash",
            "expected_tx_hash",
            "computed_ledger_hash",
            "expected_ledger_hash",
            "computed_drops",
            "expected_drops",
        ] {
            assert_eq!(compact[key], full[key], "{key}");
        }
    }

    #[test]
    fn compact_replay_keeps_metadata_on_every_divergence() {
        for field in 0..5 {
            let mut divergent = report();
            match field {
                0 => divergent.account_hash_match = false,
                1 => divergent.tx_hash_match = false,
                2 => divergent.ledger_hash_match = false,
                3 => divergent.drops_match = false,
                _ => divergent.failed = 1,
            }
            assert_eq!(
                replay_ledger_json(&divergent, true)["txs"][0]["meta"],
                "ABCD"
            );
        }
    }

    #[test]
    fn replay_rows_mark_only_successful_salt_recovery() {
        let mut recovered = report();
        assert!(
            replay_ledger_json(&recovered, true)
                .get("salt_recovered")
                .is_none()
        );
        recovered.salt_recovered = true;
        let row = replay_ledger_json(&recovered, true);
        assert_eq!(row["salt_recovered"], true);
        assert_eq!(row["observed_order_replay"], false);
        assert!(row["txs"][0].get("meta").is_none());
    }

    #[test]
    fn compact_flag_is_scoped_to_replay_segment() {
        let args = [
            "rxrpl",
            "replay-segment",
            "--state",
            "state.pack",
            "--ledgers",
            "ledger.pack",
            "--start",
            "2",
            "--end",
            "2",
        ];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Commands::ReplaySegment { compact: false, .. }
        ));
        let mut with_compact = args.to_vec();
        with_compact.push("--compact");
        assert!(matches!(
            Cli::try_parse_from(with_compact).unwrap().command,
            Commands::ReplaySegment { compact: true, .. }
        ));
        assert!(Cli::try_parse_from(["rxrpl", "version", "--compact"]).is_err());
        let help = Cli::try_parse_from(["rxrpl", "replay-segment", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("--compact"));
    }

    #[test]
    fn survey_reports_repair_separately_from_replay_results() {
        let mut divergent = report();
        divergent.account_hash_match = false;
        let legacy = replay_ledger_json(&divergent, true);
        assert!(legacy.get("resynced").is_none());
        assert!(legacy.get("resync_error").is_none());
        assert!(legacy.get("state_diff").is_none());
        assert_eq!(legacy["txs"][0]["meta"], "ABCD");

        divergent.resync = Some(Ok(()));
        divergent.state_diff = Some(StateDiff {
            entries: vec![StateDiffEntry {
                key: rxrpl::Hash256::ZERO,
                ledger_entry_type: Some(Value::from("DirectoryNode")),
                status: StateDiffStatus::Missing,
                our_sle: None,
                mainnet_sle: Some("110064".into()),
            }],
            complete: false,
            truncated: true,
        });
        let mut repaired = replay_ledger_json(&divergent, true);
        let fields = repaired.as_object_mut().unwrap();
        assert_eq!(fields.remove("resynced"), Some(Value::Bool(true)));
        assert_eq!(
            fields.remove("state_diff_complete"),
            Some(Value::Bool(false))
        );
        assert_eq!(
            fields.remove("state_diff_truncated"),
            Some(Value::Bool(true))
        );
        assert_eq!(
            fields.remove("state_diff"),
            Some(serde_json::json!([{
                "key": rxrpl::Hash256::ZERO.to_string(),
                "ledger_entry_type": "DirectoryNode",
                "status": "missing",
                "our_sle": null,
                "mainnet_sle": "110064",
            }]))
        );
        assert_eq!(repaired, legacy);

        divergent.resync = Some(Err("missing key".into()));
        divergent.state_diff = None;
        let mut failed = replay_ledger_json(&divergent, true);
        assert_eq!(
            failed.as_object_mut().unwrap().remove("resync_error"),
            Some(Value::from("missing key"))
        );
        assert_eq!(failed, legacy);
    }

    #[test]
    fn resync_command_conflicts_with_output_state() {
        let mut args = vec![
            "rxrpl",
            "replay-segment",
            "--state",
            "state.pack",
            "--ledgers",
            "ledger.pack",
            "--start",
            "2",
            "--end",
            "2",
            "--resync-cmd",
            "sh helper.sh",
        ];
        assert!(matches!(
            Cli::try_parse_from(&args).unwrap().command,
            Commands::ReplaySegment { resync_cmd: Some(command), .. } if command == "sh helper.sh"
        ));
        args.extend(["--output-state", "out.pack"]);
        let error = Cli::try_parse_from(args).err().unwrap();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(error.to_string().contains("--output-state"));
    }
}
