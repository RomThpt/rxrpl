use rxrpl_codec::binary::definitions::get_ledger_entry_type_name;
use serde_json::Value;

enum FieldDefault {
    Integer,
    DecimalU64,
    Number,
    Blob,
}

// SoeDefault fields in rippled's include/xrpl/protocol/detail/ledger_entries.macro
// (00e6407514), with the MutableFlags spelling from 3.1.3. The Vault balances
// became SoeDefault in 6c67f1f525, before SingleAssetVault was supported.
fn default_fields(entry_type: &str) -> &'static [(&'static str, FieldDefault)] {
    use FieldDefault::*;

    match entry_type {
        "AccountRoot" => &[
            ("MintedNFTokens", Integer),
            ("BurnedNFTokens", Integer),
            ("SponsoredOwnerCount", Integer),
            ("SponsoringOwnerCount", Integer),
            ("SponsoringAccountCount", Integer),
        ],
        "AMM" => &[("TradingFee", Integer)],
        "MPTokenIssuance" => &[
            ("TransferFee", Integer),
            ("AssetScale", Integer),
            ("MutableFlags", Integer),
            ("ImmutableFlags", Integer),
            ("ConfidentialOutstandingAmount", DecimalU64),
        ],
        "MPToken" => &[
            ("MPTAmount", DecimalU64),
            ("ConfidentialBalanceVersion", Integer),
        ],
        "Vault" => &[
            ("AssetsTotal", Number),
            ("AssetsAvailable", Number),
            ("AssetsMaximum", Number),
            ("LossUnrealized", Number),
            ("Scale", Integer),
            ("LEVersion", Integer),
            ("VaultKind", Integer),
        ],
        "LoanBroker" => &[
            ("Data", Blob),
            ("ManagementFeeRate", Integer),
            ("OwnerCount", Integer),
            ("DebtTotal", Number),
            ("DebtMaximum", Number),
            ("CoverAvailable", Number),
            ("CoverRateMinimum", Integer),
            ("CoverRateLiquidation", Integer),
        ],
        "Loan" => &[
            ("LoanOriginationFee", Number),
            ("LoanServiceFee", Number),
            ("LatePaymentFee", Number),
            ("ClosePaymentFee", Number),
            ("OverpaymentFee", Integer),
            ("InterestRate", Integer),
            ("LateInterestRate", Integer),
            ("CloseInterestRate", Integer),
            ("OverpaymentInterestRate", Integer),
            ("GracePeriod", Integer),
            ("PreviousPaymentDueDate", Integer),
            ("NextPaymentDueDate", Integer),
            ("PaymentRemaining", Integer),
            ("PrincipalOutstanding", Number),
            ("TotalValueOutstanding", Number),
            ("ManagementFeeOutstanding", Number),
            ("LoanScale", Integer),
        ],
        "Sponsorship" => &[("RemainingOwnerCount", Integer)],
        _ => &[],
    }
}

pub(crate) fn omit_default_fields(value: &mut Value) -> bool {
    let Some(fields) = value.as_object_mut() else {
        return false;
    };
    let Some(entry_type) = fields.get("LedgerEntryType") else {
        return false;
    };
    let entry_type = entry_type.as_str().or_else(|| {
        let code = i32::try_from(entry_type.as_i64()?).ok()?;
        get_ledger_entry_type_name(code)
    });
    let mut changed = false;
    for (name, default) in default_fields(entry_type.unwrap_or_default()) {
        if fields
            .get(*name)
            .is_some_and(|value| default.matches(value))
        {
            fields.remove(*name);
            changed = true;
        }
    }
    changed
}

impl FieldDefault {
    fn matches(&self, value: &Value) -> bool {
        match self {
            Self::Integer => value.as_i64() == Some(0),
            Self::DecimalU64 => {
                value.as_u64() == Some(0)
                    || value.as_str().and_then(|s| s.parse::<u64>().ok()) == Some(0)
            }
            Self::Number => value.as_str().is_some_and(is_zero_number),
            Self::Blob => value.as_str() == Some(""),
        }
    }
}

fn is_zero_number(value: &str) -> bool {
    // Test the significand exactly, without rounding or underflow.
    let value = value.trim();
    let (significand, exponent) = value.split_once(['e', 'E']).unwrap_or((value, "0"));
    let digits = significand.strip_prefix(['+', '-']).unwrap_or(significand);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    !(whole.is_empty() && fraction.is_empty())
        && whole.bytes().chain(fraction.bytes()).all(|b| b == b'0')
        && exponent.parse::<i32>().is_ok()
}
