use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_crypto::{KeyType, hash_prefix::HashPrefix};
use rxrpl_primitives::{AccountId, Hash256};
use serde_json::Value;

use crate::error::ProtocolError;

fn bad_signature() -> ProtocolError {
    ProtocolError::Signing("invalid Batch participant signature".into())
}

fn bytes(entry: &Value, name: &str) -> Result<Vec<u8>, ProtocolError> {
    let field = entry
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(bad_signature)?;
    hex::decode(field).map_err(|_| bad_signature())
}

fn account(entry: &Value) -> Result<AccountId, ProtocolError> {
    let address = entry
        .get("Account")
        .and_then(Value::as_str)
        .ok_or_else(bad_signature)?;
    Ok(decode_account_id(address)?)
}

fn verify(entry: &Value, message: &[u8]) -> Result<(), ProtocolError> {
    let public = bytes(entry, "SigningPubKey")?;
    let signature = bytes(entry, "TxnSignature")?;
    if KeyType::from_public_key(&public).is_none()
        || !rxrpl_crypto::verify_signature(&public, message, &signature)
    {
        return Err(bad_signature());
    }
    Ok(())
}

/// Verify the supplied Batch participant signatures over the flags and ordered
/// transaction IDs (xrpld Batch.h). The engine separately checks which accounts
/// must sign, key authorization and each signer's ledger quorum.
pub fn verify_batch_signatures(
    flags: u32,
    ids: &[Hash256],
    participants: &[Value],
    expanded_signer_list: bool,
) -> Result<(), ProtocolError> {
    if !(2..=8).contains(&ids.len()) || participants.len() > 8 {
        return Err(bad_signature());
    }
    let mut message = Vec::with_capacity(12 + ids.len() * 32 + 20);
    message.extend_from_slice(&HashPrefix::BATCH.to_bytes());
    message.extend_from_slice(&flags.to_be_bytes());
    message.extend_from_slice(&(ids.len() as u32).to_be_bytes());
    for id in ids {
        message.extend_from_slice(id.as_bytes());
    }
    let base_len = message.len();
    for wrapper in participants {
        let participant = wrapper.get("BatchSigner").ok_or_else(bad_signature)?;
        let owner = account(participant)?;
        if !bytes(participant, "SigningPubKey")?.is_empty() {
            if participant.get("Signers").is_some() {
                return Err(bad_signature());
            }
            verify(participant, &message)?;
            continue;
        }
        let signers = participant
            .get("Signers")
            .and_then(Value::as_array)
            .ok_or_else(bad_signature)?;
        let limit = if expanded_signer_list { 32 } else { 8 };
        if participant.get("TxnSignature").is_some() || !(1..=limit).contains(&signers.len()) {
            return Err(bad_signature());
        }
        let mut previous = AccountId::ZERO;
        for wrapper in signers {
            let signer = wrapper.get("Signer").ok_or_else(bad_signature)?;
            let id = account(signer)?;
            if id == owner || id <= previous {
                return Err(bad_signature());
            }
            previous = id;
            message.extend_from_slice(id.as_bytes());
            verify(signer, &message)?;
            message.truncate(base_len);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx::{compute_tx_hash, verify_signature};
    use rxrpl_codec::binary;
    use serde_json::json;

    // XRPL-Commons/xrpl-test 2acf16e6, app/Batch/account_activation.json step 3
    // and app/Batch/preclaim.json step 33.
    const SINGLE: &str = concat!(
        "1200472200010000240000000468400000000000003273210388935426E0D08083314842EDFBB2",
        "D517BD47699F9A4527318A8E10468C97C05274473045022100C8837168D0491BFB6F9B6ACB2871",
        "75C01E827C1FAEB28200547C5B121158EB1D02206711B8D658BB5F1A13E873C7A845FAA7996FBC",
        "6EF7E23D7D9DE4F0C15690286A8114AE123A8556F3CF91154711376AFB0F894F832B3DF01EE022",
        "12000022C0000000240000000561400000003B9ACA0068400000000000000073008114AE123A85",
        "56F3CF91154711376AFB0F894F832B3D8314F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90FE1",
        "E0221200032240000000240000000420210000001068400000000000000073008114F51DFC2A09",
        "D62CBBA1DFBDD4691DAC96AD98B90FE1F1F01FE023732102691AC5AE1C4C333AE5DF8A93BDC495",
        "F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74473045022100E88E07D0538406DEAABF5463F12976",
        "C064D6E97D821856492CBE2181B65A339B02200BB0B155BAC371FF89FDBD567ED07E45714BEC60",
        "7AD48A0CAF461D3FC29297218114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90FE1F1",
    );
    const MULTI: &str = concat!(
        "1200472200010000240000000568400000000000004673210388935426E0D08083314842EDFBB2",
        "D517BD47699F9A4527318A8E10468C97C05274473045022100A4924A506BAF774B7346D6AB7CC0",
        "B4AA2EB83CBB9CA19596AA06CFE691EB5F49022063055BB7CBF93742BDD51A5EA9823D3292F7DA",
        "AB58DC433B802B58025F574C8A8114AE123A8556F3CF91154711376AFB0F894F832B3DF01EE022",
        "12000022C0000000240000000661400000000098968068400000000000000073008114AE123A85",
        "56F3CF91154711376AFB0F894F832B3D8314F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90FE1",
        "E02212000022C000000024000000056140000000004C4B4068400000000000000073008114F51D",
        "FC2A09D62CBBA1DFBDD4691DAC96AD98B90F8314AE123A8556F3CF91154711376AFB0F894F832B",
        "3DE1F1F01FE02373008114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90FF3E0107321033CF2",
        "18EB91561FE2061D9A079DD0B07ECD58AD31EBB9C0F8352C4511DA09A8F174463044022043F3C5",
        "FFC5770BE590838383282D7639D957020C39E9843687D25D3B73C1906F0220069EF31301C89D49",
        "D7C417B19543332BF6447A2F214AF7E3CCA34DB437AECDCD8114AA266540F7DACC27E264B75ED0",
        "A5ED7330BFB614E1E0107321028949021029D5CC87E78BCF053AFEC0CAFD15108EC119EAAFEC46",
        "6F5C095407BF74463044022072B40AE00A29A302E54197AFA1D60627D4CAD3F577F864F5A388FA",
        "653B1D9F8402203360E641B14E20CBCF430C4DFADCE4AD93C2327F12EF45B9C2DA15CB3393534A",
        "8114B389FBCED0AF9DCDFF62900BFAEFA3EB872D8A96E1F1E1F1",
    );

    fn sample(raw: &str) -> (u32, Vec<Hash256>, Vec<Value>) {
        let bytes = hex::decode(raw).unwrap();
        let tx = binary::decode(&bytes).unwrap();
        assert_eq!(binary::encode(&tx).unwrap(), bytes);
        verify_signature(&tx).unwrap();
        let ids = tx["RawTransactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| compute_tx_hash(&w["RawTransaction"]).unwrap())
            .collect();
        (
            tx["Flags"].as_u64().unwrap() as u32,
            ids,
            tx["BatchSigners"].as_array().unwrap().clone(),
        )
    }

    #[test]
    fn signatures_cover_mode_count_and_ordered_inner_transactions() {
        for raw in [SINGLE, MULTI] {
            let (flags, mut ids, signers) = sample(raw);
            verify_batch_signatures(flags, &ids, &signers, true).unwrap();
            assert!(verify_batch_signatures(0x0008_0000, &ids, &signers, true).is_err());
            ids.swap(0, 1);
            assert!(verify_batch_signatures(flags, &ids, &signers, true).is_err());
            ids.swap(0, 1);
            ids.push(Hash256::ZERO);
            assert!(verify_batch_signatures(flags, &ids, &signers, true).is_err());
        }
    }

    #[test]
    fn multisigning_requires_one_ordered_list_and_a_signature_for_each_account() {
        let (flags, ids, signers) = sample(MULTI);
        let invalid = |v: &[Value]| assert!(verify_batch_signatures(flags, &ids, v, true).is_err());
        let mut changed = signers.clone();
        let list = changed[0]["BatchSigner"]["Signers"].as_array_mut().unwrap();
        list.swap(0, 1);
        invalid(&changed);
        let mut changed = signers.clone();
        changed[0]["BatchSigner"]["Signers"][1] = signers[0]["BatchSigner"]["Signers"][0].clone();
        invalid(&changed);
        let mut changed = signers.clone();
        changed[0]["BatchSigner"]["Signers"][1]["Signer"]["TxnSignature"] = json!("00");
        invalid(&changed);
        let mut changed = signers.clone();
        changed[0]["BatchSigner"]["TxnSignature"] = json!("");
        invalid(&changed);
        let mut changed = signers;
        changed[0]["BatchSigner"]["Signers"] = json!([]);
        invalid(&changed);
    }

    #[test]
    fn single_signer_requires_a_valid_key_and_only_one_signing_method() {
        let (flags, ids, mut signers) = sample(SINGLE);
        signers[0]["BatchSigner"]["Signers"] = json!([]);
        assert!(verify_batch_signatures(flags, &ids, &signers, true).is_err());
        let (_, _, mut signers) = sample(SINGLE);
        signers[0]["BatchSigner"]["SigningPubKey"] = json!("01");
        assert!(verify_batch_signatures(flags, &ids, &signers, true).is_err());
    }
}
