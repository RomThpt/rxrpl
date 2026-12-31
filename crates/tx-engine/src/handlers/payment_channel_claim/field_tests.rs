use super::*;
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};
use rxrpl_amendment::Rules;
use rxrpl_codec::binary;
use rxrpl_ledger::{Ledger, sle_codec::decode_state};
use serde_json::json;

const SRC: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const DST: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
const KEY: &str = "0388935426E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C052";
const CHANNEL: &str = "C7517276786B899C6F65B3DC20A6B33ACBF4189F8E909502FF99E2C1ABD4B3CD";

fn preflight(tx: &Value, rules: &Rules) -> Result<(), TransactionResult> {
    PaymentChannelClaimTransactor.preflight(&PreflightContext {
        tx,
        rules,
        fees: &FeeSettings::default(),
    })
}

#[test]
fn validate_amounts_before_flags_and_signature_fields() {
    use TransactionResult::*;
    let rules = Rules::from_enabled([feature_id("fix1543")]);
    let tx = json!({"Channel":CHANNEL,"Flags":1});
    assert_eq!(preflight(&tx, &rules), Err(TemInvalidFlag));
    assert_eq!(preflight(&tx, &Rules::new()), Ok(()));
    for field in ["Amount", "Balance"] {
        for amount in [
            json!("0"),
            json!("-1"),
            json!({"currency":"USD","issuer":SRC,"value":"1"}),
        ] {
            let mut tx = tx.clone();
            tx[field] = amount;
            assert_eq!(preflight(&tx, &rules), Err(TemBadAmount));
        }
    }
    for tx in [
        json!({"Channel":CHANNEL,"Balance":"15","Signature":"00"}),
        json!({"Channel":CHANNEL,"Signature":"00","PublicKey":KEY}),
        json!({"Channel":CHANNEL,"Balance":"15","Signature":"00","PublicKey":"FF"}),
        json!({"Channel":CHANNEL,"Flags":TF_CLOSE | TF_RENEW}),
    ] {
        assert_eq!(preflight(&tx, &rules), Err(TemMalformed));
    }
}

fn setup(sequence: u32) -> Ledger {
    let mut ledger = Ledger::genesis();
    let dst = decode_account_id(DST).unwrap();
    let account = json!({"LedgerEntryType":"AccountRoot","Account":DST,"Balance":"1000000000","OwnerCount":0,"Sequence":sequence,"Flags":0});
    ledger
        .put_state(keylet::account(&dst), binary::encode(&account).unwrap())
        .unwrap();
    let ch = json!({"LedgerEntryType":"PayChannel","Account":SRC,"Destination":DST,"Amount":"2000000000","Balance":"500000000","PublicKey":KEY,"SettleDelay":30,"Flags":0});
    ledger
        .put_state(CHANNEL.parse().unwrap(), binary::encode(&ch).unwrap())
        .unwrap();
    ledger
}

fn engine() -> TxEngine {
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_b(&mut registry);
    TxEngine::new(registry)
}

#[test]
fn signed_recipient_claims_validate_the_channel_authorization_and_fee_effect() {
    use TransactionResult::*;
    // xrpl-test 2acf16e6, app/PayChan/simple, steps 21–23 and 25–26.
    let first = concat!(
        "12000F24000000045016C7517276786B899C6F65B3DC20A6B33ACBF4189F8E909502FF99E2C1",
        "ABD4B3CD61400000004190AB0062400000003B9ACA0068400000000000000A71210388935426",
        "E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C052732102691AC5AE1C4C33",
        "3AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74463044022046A53CAA6E2A3F",
        "93C6B617C51F1A632363A366625F97D0AD97D0D78DD22A018402206307752C4C7E6B3D3F2098",
        "03212FFA7CFFA197B1621D75BD18250BBE27FB9F4F76463044022045E9A76BC81A5073D52863",
        "B40BA0232E4DDBC70B5CF31876CED201468F3D04470220157A30323E1EA69B7B3656CD79DE82",
        "704EA8B4ADC06C84E0744CE33D5D3514E78114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B9",
        "0F",
    );
    let repeated = concat!(
        "12000F24000000055016C7517276786B899C6F65B3DC20A6B33ACBF4189F8E909502FF99E2C1",
        "ABD4B3CD61400000004190AB0062400000003B9ACA0068400000000000000A71210388935426",
        "E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C052732102691AC5AE1C4C33",
        "3AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74473045022100ED7A42DB3977",
        "D3C34E8111C03789354ECD6F869C900A7D510513343583FE58A602200D3453C1E189C85FC794",
        "D7EE89560CEA552A438E95A86137F1352EA9569E126976463044022045E9A76BC81A5073D528",
        "63B40BA0232E4DDBC70B5CF31876CED201468F3D04470220157A30323E1EA69B7B3656CD79DE",
        "82704EA8B4ADC06C84E0744CE33D5D3514E78114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98",
        "B90F",
    );
    let too_large = concat!(
        "12000F24000000065016C7517276786B899C6F65B3DC20A6B33ACBF4189F8E909502FF99E2C1",
        "ABD4B3CD614000000059682F00624000000059682F0168400000000000000A71210388935426",
        "E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C052732102691AC5AE1C4C33",
        "3AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74463044022037723D647592B5",
        "08BC403C4CE4A80E4F8BB8B783AB875A827C2558CF9250229F022043ACFA04680C7123AA1351",
        "BEE839A7E33CBB5ED30FC6A6D089195200541FD7B576473045022100C6D0DD2F341CC4EE7ADA",
        "2E63C4A4AC1275A00DD4BFB5060CCA045535DCC815E8022062095C0A34B22C9F7C31DAEAAC03",
        "0C2A1D753DCC8D21BCD24E7151049C8E46938114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98",
        "B90F",
    );
    let other_key = concat!(
        "12000F24000000075016C7517276786B899C6F65B3DC20A6B33ACBF4189F8E909502FF99E2C1",
        "ABD4B3CD614000000059682F00624000000059682F0068400000000000000A712102691AC5AE",
        "1C4C333AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE732102691AC5AE1C4C33",
        "3AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE7446304402207FE1C981976A04",
        "6AC8E8D119AEB644727E90972D0BBEDBDCD778DE21AF02FE6F02202A5226E47A8F1FE0D01D10",
        "B6B3D2B4AE78771138A86E21C012A84151BEC622AC76473045022100D77F30BF79464A836E3D",
        "9FD1626FD85AA2B702D9222EB490390577261AC182B202202DEB5601073AC60870958F8A5FED",
        "68CBC3488CEB821F9D707A15C967674A7DCC8114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98",
        "B90F",
    );
    let invalid = concat!(
        "12000F24000000075016C7517276786B899C6F65B3DC20A6B33ACBF4189F8E909502FF99E2C1",
        "ABD4B3CD614000000059682F00624000000059682F0068400000000000000A71210388935426",
        "E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C052732102691AC5AE1C4C33",
        "3AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74473045022100D62E995BF0FA",
        "26FDCDF8203390A2B5351E0CC0E12C525342B00FCF1A29FE2291022026C0A774E9CE1A0CB41B",
        "C38BE05A5D1341A88B52DEC9E9C15E4D512B48EF877E76473045022100D77F30BF79464A836E",
        "3D9FD1626FD85AA2B702D9222EB490390577261AC182B202202DEB5601073AC60870958F8A5F",
        "ED68CBC3488CEB821F9D707A15C967674A7DCC8114F51DFC2A09D62CBBA1DFBDD4691DAC96AD",
        "98B90F",
    );
    let engine = engine();
    let dst_key = keylet::account(&decode_account_id(DST).unwrap());
    let channel = CHANNEL.parse().unwrap();
    let rules = Rules::from_enabled([feature_id("fix1543")]);
    let mut ledger = setup(4);
    for (blob, result, seq, balance) in [
        (first, TesSuccess, 5, 1_499_999_990),
        (repeated, TecUnfundedPayment, 6, 1_499_999_980),
        (too_large, TemBadAmount, 6, 1_499_999_980),
        (other_key, TemBadSigner, 7, 1_000_000_000),
        (invalid, TemBadSignature, 7, 1_000_000_000),
    ] {
        // Step 24 is a separate funding attempt. Isolate the last two requests.
        if seq == 7 {
            ledger = setup(7);
        }
        let tx = binary::decode(&hex::decode(blob).unwrap()).unwrap();
        rxrpl_protocol::tx::verify_signature(&tx).unwrap();
        assert_eq!(
            engine
                .apply(&tx, &mut ledger, &rules, &FeeSettings::default())
                .unwrap(),
            result
        );
        let account = decode_state(ledger.get_state(&dst_key).unwrap()).unwrap();
        assert_eq!(helpers::get_sequence(&account), seq);
        assert_eq!(helpers::get_balance(&account), balance);
        let ch = decode_state(ledger.get_state(&channel).unwrap()).unwrap();
        assert_eq!(
            ch["Balance"],
            if seq == 7 { "500000000" } else { "1000000000" }
        );
    }
}

#[test]
fn recipient_balance_claim_requires_the_channel_signature() {
    let mut ledger = setup(4);
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_b(&mut registry);
    let channel = CHANNEL.parse().unwrap();
    let dst = keylet::account(&decode_account_id(DST).unwrap());
    let before = ledger.get_state(&channel).unwrap().to_vec();
    let original = ledger.get_state(&dst).unwrap().to_vec();
    let tx = json!({"TransactionType":"PaymentChannelClaim","Account":DST,"Channel":CHANNEL,"Fee":"10","Sequence":4,"Balance":"750000000"});
    let result = TxEngine::new_without_sig_check(registry)
        .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
        .unwrap();
    assert_eq!(result, TransactionResult::TemBadSignature);
    assert_eq!(ledger.get_state(&channel).unwrap(), before);
    assert_eq!(ledger.get_state(&dst).unwrap(), original);
}

#[test]
fn channel_key_and_flag_checks_follow_the_active_rules() {
    use crate::handlers::{
        payment_channel_create::PaymentChannelCreateTransactor,
        payment_channel_fund::PaymentChannelFundTransactor,
    };
    use TransactionResult::*;
    let fees = FeeSettings::default();
    let fixed = Rules::from_enabled([feature_id("fix1543")]);
    let old = Rules::new();
    let mut tx = json!({"Account":SRC,"Destination":DST,"Channel":CHANNEL,"SettleDelay":30,"Amount":"1","Flags":1,"PublicKey":KEY});
    for (rules, result) in [(&fixed, Err(TemInvalidFlag)), (&old, Ok(()))] {
        let ctx = PreflightContext {
            tx: &tx,
            fees: &fees,
            rules,
        };
        assert_eq!(PaymentChannelCreateTransactor.preflight(&ctx), result);
        assert_eq!(PaymentChannelFundTransactor.preflight(&ctx), result);
    }
    tx["Flags"] = json!(0);
    for (key, result) in [
        (KEY[2..].to_string(), Err(TemMalformed)),
        (format!("{KEY}00"), Err(TemMalformed)),
        (format!("ff{}", &KEY[2..]), Err(TemMalformed)),
        (format!("ed{}", &KEY[2..]), Ok(())),
    ] {
        tx["PublicKey"] = json!(key);
        let ctx = PreflightContext {
            tx: &tx,
            fees: &fees,
            rules: &fixed,
        };
        assert_eq!(PaymentChannelCreateTransactor.preflight(&ctx), result);
    }
}
