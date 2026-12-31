use super::*;
use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_codec::{address::classic::encode_account_id, binary};
use rxrpl_ledger::{
    Ledger,
    sle_codec::{decode_state, encode_sle},
};
use rxrpl_primitives::AccountId;
use rxrpl_protocol::TransactionResult;
use rxrpl_tx_engine::{
    FeeSettings, TransactorRegistry, TxEngine, handlers::register_phase_a,
    helpers::currency_to_bytes,
};
use serde_json::json;
use tokio::sync::RwLock;

#[tokio::test]
async fn computed_book_path_survives_codec_and_settles_payment() {
    let alice = AccountId([0x10; 20]);
    let bob = AccountId([0x20; 20]);
    let maker = AccountId([0x30; 20]);
    let issuer = AccountId([0x40; 20]);
    let mut ledger = Ledger::genesis();
    for id in [alice, bob, maker, issuer] {
        let root = json!({
            "LedgerEntryType": "AccountRoot", "Account": encode_account_id(&id),
            "Flags": 0, "Sequence": 1, "OwnerCount": 0, "Balance": "1000000000",
        });
        ledger
            .put_state(
                keylet::account(&id),
                encode_sle(&serde_json::to_vec(&root).unwrap()).unwrap(),
            )
            .unwrap();
    }
    let mut registry = TransactorRegistry::new();
    register_phase_a(&mut registry);
    let engine = TxEngine::new_without_sig_check(registry);
    let rules = Rules::from_enabled([feature_id("Flow"), feature_id("fixUniversalNumber")]);
    let fees = FeeSettings::default();
    let apply = |ledger: &mut Ledger, id: AccountId, sequence: u32, mut tx: Value| {
        tx["Account"] = json!(encode_account_id(&id));
        tx["Sequence"] = json!(sequence);
        tx["Fee"] = json!("10");
        assert_eq!(
            engine.apply(&tx, ledger, &rules, &fees).unwrap(),
            TransactionResult::TesSuccess,
            "{tx}"
        );
    };
    let iou = |currency: &str, value: &str| {
        json!({
            "currency": currency, "issuer": encode_account_id(&issuer), "value": value,
        })
    };
    apply(
        &mut ledger,
        issuer,
        1,
        json!({"TransactionType": "AccountSet", "SetFlag": 8}),
    );
    for (id, seq, code) in [
        (alice, 1, "USD"),
        (bob, 1, "EUR"),
        (maker, 1, "USD"),
        (maker, 2, "EUR"),
    ] {
        apply(
            &mut ledger,
            id,
            seq,
            json!({"TransactionType": "TrustSet", "LimitAmount": iou(code, "1000")}),
        );
    }
    for (id, seq, code) in [(alice, 2, "USD"), (maker, 3, "EUR")] {
        apply(
            &mut ledger,
            issuer,
            seq,
            json!({
                "TransactionType": "Payment", "Destination": encode_account_id(&id), "Amount": iou(code, "100"),
            }),
        );
    }

    let mut ctx = ServerContext::new(Default::default());
    let current = Arc::new(RwLock::new(ledger));
    Arc::get_mut(&mut ctx).unwrap().ledger = Some(current.clone());
    let request = json!({
        "source_account": encode_account_id(&alice), "destination_account": encode_account_id(&bob),
        "destination_amount": iou("EUR", "10"),
    });
    // Trust lines alone cannot exchange USD or XRP for EUR.
    let empty = ripple_path_find(request.clone(), &ctx).await.unwrap();
    assert_eq!(empty["alternatives"], json!([]));
    {
        let mut ledger = current.write().await;
        apply(
            &mut ledger,
            maker,
            3,
            json!({
                "TransactionType": "OfferCreate", "TakerPays": iou("USD", "50"), "TakerGets": iou("EUR", "50"),
            }),
        );
    }
    let result = ripple_path_find(request, &ctx).await.unwrap();
    let first = &result["alternatives"][0];
    assert_eq!(first["source_amount"], iou("USD", "10"));
    let step = json!({"currency": "EUR", "issuer": encode_account_id(&issuer)});
    assert_eq!(
        first["paths_computed"],
        json!([[{
            "type": 0x30, "currency": "EUR", "issuer": encode_account_id(&issuer),
        }]])
    );
    let payment = json!({
        "TransactionType": "Payment", "Account": encode_account_id(&alice), "Sequence": 2, "Fee": "10",
        "Destination": encode_account_id(&bob), "Amount": iou("EUR", "10"),
        "SendMax": iou("USD", "10"), "Paths": first["paths_computed"],
    });
    let decoded = binary::decode(&binary::encode(&payment).unwrap()).unwrap();
    assert_eq!(decoded["Paths"], json!([[step]]));
    let mut ledger = current.write().await;
    let mut malformed = decoded.clone();
    malformed["Paths"][0][0]["account"] = json!(encode_account_id(&issuer));
    assert_eq!(
        engine
            .apply(&malformed, &mut ledger, &rules, &fees)
            .unwrap(),
        TransactionResult::TemBadPath
    );
    assert_eq!(
        engine.apply(&decoded, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TesSuccess
    );
    // Each holder is the low account, so positive balances are owed to it.
    for (holder, code, value) in [
        (alice, "USD", "90"),
        (bob, "EUR", "10"),
        (maker, "USD", "10"),
        (maker, "EUR", "90"),
    ] {
        let key = keylet::trust_line(&holder, &issuer, &currency_to_bytes(code));
        let line = decode_state(ledger.get_state(&key).unwrap()).unwrap();
        assert_eq!(line["Balance"]["value"], value);
    }
    let offer = decode_state(ledger.get_state(&keylet::offer(&maker, 3)).unwrap()).unwrap();
    assert_eq!(offer["TakerPays"], iou("USD", "40"));
    assert_eq!(offer["TakerGets"], iou("EUR", "40"));
}
