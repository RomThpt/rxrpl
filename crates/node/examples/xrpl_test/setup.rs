use std::collections::HashMap;

use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_node::Node;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, keylet};
use rxrpl_tx_engine::{FeeSettings, TxEngine};
use serde::Deserialize;
use serde_json::{Value, json};

const MASTER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

pub struct Env {
    pub ledger: Ledger,
    pub rules: Rules,
    pub fees: FeeSettings,
    pub fee_vote: FeeSettings,
    pending: Vec<Hash256>,
    accounts: HashMap<String, String>,
    setup_engine: TxEngine,
}

// The recorder writes numeric fees but the documented fixtures use strings.
fn drops(value: &Value, field: &str) -> Result<u64, String> {
    value[field]
        .as_u64()
        .or_else(|| value[field].as_str()?.parse().ok())
        .ok_or_else(|| format!("invalid {field} in drops"))
}

fn string<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing or invalid {field}"))
}

fn account_key(address: &str) -> Result<Hash256, String> {
    let id = decode_account_id(address).map_err(|e| format!("invalid account {address}: {e}"))?;
    Ok(keylet::account(&id))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NftCounters {
    account: String,
    first_nftoken_sequence: Option<u32>,
    minted_nftokens: u32,
}

impl Env {
    pub fn new(env: &Value) -> Result<Self, String> {
        let amendments: Vec<String> = serde_json::from_value(env["amendments_enabled"].clone())
            .map_err(|e| format!("invalid amendments_enabled: {e}"))?;
        let fees = FeeSettings {
            base_fee: drops(env, "base_fee")?,
            reserve_base: drops(env, "reserve_base")?,
            reserve_increment: drops(env, "reserve_increment")?,
        };
        let genesis = Node::genesis_with_master_account_only(MASTER).map_err(|e| e.to_string())?;
        let mut ledger = Ledger::new_open(&genesis);
        // Env closes the first open ledger at time zero before recording steps.
        let initial_seq = env.get("initial_ledger_seq").map_or(Ok(3), |v| {
            serde_json::from_value::<u32>(v.clone()).map_err(|e| e.to_string())
        })?;
        if initial_seq < 2 {
            return Err(format!("invalid initial_ledger_seq {initial_seq}"));
        }
        if initial_seq > 2 {
            ledger.header.sequence = initial_seq - 1;
            ledger.close(0, 0).map_err(|e| e.to_string())?;
            ledger = Ledger::new_open(&ledger);
        }
        Ok(Self {
            ledger,
            rules: Rules::from_enabled(amendments.iter().map(|name| feature_id(name))),
            fees,
            // JTx starts with historical reserves. Its separate [voting]
            // section defaults to FeeSetup in xrpld 2.6.2 Config.h.
            fee_vote: FeeSettings::default(),
            pending: Vec::new(),
            accounts: HashMap::from([("master".into(), MASTER.into())]),
            setup_engine: TxEngine::new_without_sig_check(super::registry()),
        })
    }

    fn account(&self, address: &str) -> Result<Value, String> {
        let bytes = self
            .ledger
            .get_state(&account_key(address)?)
            .ok_or_else(|| format!("missing AccountRoot for {address}"))?;
        sle_codec::decode_state(bytes).map_err(|e| e.to_string())
    }

    // Only the synthetic operations generated below lack a signed tx_blob.
    fn apply_setup(&mut self, source: &str, mut tx: Value) -> Result<(), String> {
        tx["Account"] = json!(source);
        tx["Sequence"] = self.account(source)?["Sequence"].clone();
        tx["Fee"] = json!(self.fees.base_fee.to_string());
        let result = self
            .setup_engine
            .apply(&tx, &mut self.ledger, &self.rules, &self.fees)
            .map_err(|e| e.to_string())?;
        if result != TransactionResult::TesSuccess {
            return Err(format!(
                "setup {} from {source}: {result:?}",
                tx["TransactionType"]
            ));
        }
        Ok(())
    }

    fn pay(&mut self, address: &str, amount: u64) -> Result<(), String> {
        self.apply_setup(
            MASTER,
            json!({
                "TransactionType": "Payment", "Destination": address, "Amount": amount.to_string()
            }),
        )
    }

    pub fn setup(&mut self, step: &Value) -> Result<(), String> {
        match string(step, "op")? {
            "fund" => {
                let name = string(step, "account")?;
                let address = string(step, "address")?;
                let default_ripple = step["set_default_ripple"]
                    .as_bool()
                    .ok_or("missing or invalid set_default_ripple")?;
                let amount = drops(step, "amount")?;
                if default_ripple {
                    // The initial payment also covers the new account's AccountSet.
                    self.pay(
                        address,
                        amount
                            .checked_add(self.fees.base_fee)
                            .ok_or("fund overflow")?,
                    )?;
                    self.apply_setup(
                        address,
                        json!({"TransactionType": "AccountSet", "SetFlag": 8}),
                    )?;
                } else {
                    self.pay(address, amount)?;
                }
                self.accounts.insert(name.into(), address.into());
            }
            "trust" => {
                let address = string(step, "address")?;
                self.apply_setup(
                    address,
                    json!({
                        "TransactionType": "TrustSet", "LimitAmount": step["limit_amount"]
                    }),
                )?;
                // jtx reimburses the fee with a separate master payment.
                self.pay(address, self.fees.base_fee)?;
            }
            "enable_amendment" => self.pending.push(feature_id(string(step, "amendment")?)),
            "close" => self.close(step)?,
            "modify_state" => {
                let change: NftCounters = serde_json::from_value(step["modify_state"].clone())
                    .map_err(|e| format!("unsupported modify_state: {e}"))?;
                let address = self
                    .accounts
                    .get(&change.account)
                    .ok_or_else(|| format!("unknown account {}", change.account))?;
                let mut root = self.account(address)?;
                if let Some(first) = change.first_nftoken_sequence {
                    root["FirstNFTokenSequence"] = json!(first);
                }
                root["MintedNFTokens"] = json!(change.minted_nftokens);
                let bytes = sle_codec::encode_sle(root.to_string().as_bytes())
                    .map_err(|e| e.to_string())?;
                self.ledger
                    .put_state(account_key(address)?, bytes)
                    .map_err(|e| e.to_string())?;
            }
            op => return Err(format!("unsupported operation {op}")),
        }
        Ok(())
    }

    fn close(&mut self, step: &Value) -> Result<(), String> {
        let seq = self.ledger.header.sequence;
        if let Some(recorded) = step
            .get("ledger_seq")
            .filter(|v| v.as_u64() != Some(u64::from(seq)))
        {
            return Err(format!("close ledger_seq {recorded}, open ledger {seq}"));
        }
        let time = step
            .get("close_time")
            .map_or(Ok(self.ledger.header.close_time), |v| {
                serde_json::from_value::<u32>(v.clone()).map_err(|e| e.to_string())
            })?;
        if seq == u32::MAX
            || time
                .checked_add(self.ledger.header.close_time_resolution.into())
                .is_none()
        {
            return Err("ledger sequence or close time overflow".into());
        }
        self.ledger.close(time, 0).map_err(|e| e.to_string())?;
        self.ledger = Ledger::new_open(&self.ledger);
        // A flag ledger triggers the standalone vote in its successor.
        // All transactions in that successor still pay the previous rates.
        if seq >= 257 && seq % 256 == 1 {
            self.fees = self.fee_vote.clone();
        }
        self.activate_pending();
        Ok(())
    }

    // xrpld 2.6.2 Ledger.cpp constructs rules from config.features.
    // Rules::Impl retains that set by reference, and JTx Env::enableFeature
    // inserts directly into it. Only --jtx-presets calls this before close.
    pub fn activate_pending(&mut self) {
        if !self.pending.is_empty() {
            self.rules =
                Rules::from_enabled(self.rules.iter().copied().chain(self.pending.drain(..)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
    const GATEWAY: &str = "r9QxhA9RghPZBbUchA9HkrmLKaWvkLXU29";

    fn env() -> Env {
        Env::new(&json!({
            "initial_ledger_seq": 3, "amendments_enabled": ["DeletableAccounts"],
            "base_fee": 10, "reserve_base": "200000000", "reserve_increment": 50000000
        }))
        .unwrap()
    }

    fn fund(env: &mut Env, name: &str, address: &str, ripple: bool) {
        env.setup(&json!({
            "op": "fund", "account": name, "address": address,
            "amount": "1000000000", "set_default_ripple": ripple
        }))
        .unwrap();
    }

    #[test]
    fn fund_and_trust_charge_master_and_preserve_funded_balance() {
        let mut env = env();
        fund(&mut env, "alice", ALICE, true);
        fund(&mut env, "gateway", GATEWAY, false);
        assert_eq!(env.account(ALICE).unwrap()["Sequence"], 4);
        assert_eq!(env.account(ALICE).unwrap()["Flags"], 0x0080_0000);
        assert_eq!(env.account(GATEWAY).unwrap()["Sequence"], 3);
        assert_eq!(env.account(GATEWAY).unwrap()["Flags"], 0);
        env.setup(&json!({
            "op": "trust", "account": "alice", "address": ALICE,
            "limit_amount": {"currency": "USD", "issuer": GATEWAY, "value": "1000"}
        }))
        .unwrap();
        let alice = env.account(ALICE).unwrap();
        assert_eq!(alice["Balance"], "1000000000");
        assert_eq!(alice["Sequence"], 5);
        assert_eq!(alice["OwnerCount"], 1);
        let master = env.account(MASTER).unwrap();
        assert_eq!(master["Sequence"], 4);
        assert_eq!(master["Balance"], "99999997999999950");
    }

    #[test]
    fn fee_vote_activates_when_the_ledger_after_the_flag_ledger_closes() {
        let mut env = env();
        env.fees.base_fee = 1;
        env.ledger.header.sequence = 256;
        env.close(&json!({"ledger_seq":256})).unwrap();
        assert_eq!(env.ledger.header.sequence, 257);
        assert_eq!(env.fees.base_fee, 1);
        assert_eq!(env.fees.account_reserve(1), 250_000_000);
        assert!(env.close(&json!({"ledger_seq":258})).is_err());
        assert_eq!(env.fees.base_fee, 1);
        env.close(&json!({"ledger_seq":257})).unwrap();
        assert_eq!(env.ledger.header.sequence, 258);
        assert_eq!(env.fees.base_fee, 10);
        assert_eq!(env.fees.reserve_base, 10_000_000);
        assert_eq!(env.fees.reserve_increment, 2_000_000);
    }

    #[test]
    fn amendments_activate_only_on_matching_close() {
        let mut env = env();
        let ticket = feature_id("TicketBatch");
        env.setup(&json!({"op":"enable_amendment", "amendment":"TicketBatch"}))
            .unwrap();
        assert!(env.setup(&json!({"op":"close","ledger_seq":4})).is_err());
        assert!(!env.rules.enabled(&ticket));
        env.setup(&json!({"op":"close","ledger_seq":3,"close_time":1230}))
            .unwrap();
        assert!(env.rules.enabled(&ticket));
        assert_eq!(env.rules.count(), 2);
        assert_eq!(env.ledger.header.sequence, 4);
        assert_eq!(env.ledger.header.parent_close_time, 1230);
    }

    #[test]
    fn nft_counters_resolve_labels_and_reject_unknown_mutations() {
        let mut env = env();
        fund(&mut env, "alice", ALICE, true);
        env.setup(&json!({"op":"modify_state", "modify_state":{
            "account":"alice", "minted_nftokens":1, "first_nftoken_sequence":42
        }}))
        .unwrap();
        let alice = env.account(ALICE).unwrap();
        assert_eq!(alice["FirstNFTokenSequence"], 42);
        assert_eq!(alice["MintedNFTokens"], 1);
        assert!(
            env.setup(&json!({"op":"modify_state", "modify_state":{
                "account":"alice", "minted_nftokens":1, "unknown":2
            }}))
            .is_err()
        );
        assert!(env.setup(&json!({"op":"unknown"})).is_err());
    }
}
