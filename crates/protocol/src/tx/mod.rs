pub mod common;
pub mod macros;
pub mod signer;

#[cfg(feature = "client")]
pub mod autofill;

pub mod account_delete;
pub mod account_set;
pub mod amm_bid;
pub mod amm_clawback;
pub mod amm_create;
pub mod amm_delete;
pub mod amm_deposit;
pub mod amm_vote;
pub mod amm_withdraw;
mod batch_checks;
mod batch_signers;
pub mod batch_submit;
pub mod check_cancel;
pub mod check_cash;
pub mod check_create;
pub mod clawback;
pub mod credential_accept;
pub mod credential_create;
pub mod credential_delete;
pub mod delegate_set;
pub mod deposit_preauth;
pub mod did_delete;
pub mod did_set;
pub mod escrow_cancel;
pub mod escrow_create;
pub mod escrow_finish;
pub mod ledger_state_fix;
pub mod loan_broker_cover_clawback;
pub mod loan_broker_cover_deposit;
pub mod loan_broker_cover_withdraw;
pub mod loan_broker_delete;
pub mod loan_broker_set;
pub mod loan_delete;
pub mod loan_manage;
pub mod loan_pay;
pub mod loan_set;
pub mod mptoken_authorize;
pub mod mptoken_issuance_create;
pub mod mptoken_issuance_destroy;
pub mod mptoken_issuance_set;
pub mod nftoken_accept_offer;
pub mod nftoken_burn;
pub mod nftoken_cancel_offer;
pub mod nftoken_create_offer;
pub mod nftoken_mint;
pub mod nftoken_modify;
pub mod offer_cancel;
pub mod offer_create;
pub mod oracle_delete;
pub mod oracle_set;
pub mod payment;
pub mod payment_channel_claim;
pub mod payment_channel_create;
pub mod payment_channel_fund;
pub mod permissioned_domain_delete;
pub mod permissioned_domain_set;
pub mod set_regular_key;
pub mod signer_list_set;
pub mod ticket_create;
pub mod trust_set;
pub mod vault_clawback;
pub mod vault_create;
pub mod vault_delete;
pub mod vault_deposit;
pub mod vault_set;
pub mod vault_withdraw;
pub mod xchain_account_create_commit;
pub mod xchain_add_account_create_attestation;
pub mod xchain_add_claim_attestation;
pub mod xchain_claim;
pub mod xchain_commit;
pub mod xchain_create_bridge;
pub mod xchain_create_claim_id;
pub mod xchain_modify_bridge;

pub use batch_checks::check_batch_submission;
pub use batch_signers::verify_batch_signatures;
pub use common::{CommonFields, Memo, Signer, Transaction};
pub use signer::{
    combine_multisig, compute_tx_hash, serialize_signed, sign, sign_for, verify_multisig,
    verify_signature,
};

// Re-export all transaction types
pub use account_delete::AccountDelete;
pub use account_set::AccountSet;
pub use amm_bid::AMMBid;
pub use amm_clawback::AMMClawback;
pub use amm_create::AMMCreate;
pub use amm_delete::AMMDelete;
pub use amm_deposit::AMMDeposit;
pub use amm_vote::AMMVote;
pub use amm_withdraw::AMMWithdraw;
pub use batch_submit::BatchSubmit;
pub use check_cancel::CheckCancel;
pub use check_cash::CheckCash;
pub use check_create::CheckCreate;
pub use clawback::Clawback;
pub use credential_accept::CredentialAccept;
pub use credential_create::CredentialCreate;
pub use credential_delete::CredentialDelete;
pub use delegate_set::DelegateSet;
pub use deposit_preauth::DepositPreauth;
pub use did_delete::DIDDelete;
pub use did_set::DIDSet;
pub use escrow_cancel::EscrowCancel;
pub use escrow_create::EscrowCreate;
pub use escrow_finish::EscrowFinish;
pub use ledger_state_fix::LedgerStateFix;
pub use loan_broker_cover_clawback::LoanBrokerCoverClawback;
pub use loan_broker_cover_deposit::LoanBrokerCoverDeposit;
pub use loan_broker_cover_withdraw::LoanBrokerCoverWithdraw;
pub use loan_broker_delete::LoanBrokerDelete;
pub use loan_broker_set::LoanBrokerSet;
pub use loan_delete::LoanDelete;
pub use loan_manage::LoanManage;
pub use loan_pay::LoanPay;
pub use loan_set::LoanSet;
pub use mptoken_authorize::MPTokenAuthorize;
pub use mptoken_issuance_create::MPTokenIssuanceCreate;
pub use mptoken_issuance_destroy::MPTokenIssuanceDestroy;
pub use mptoken_issuance_set::MPTokenIssuanceSet;
pub use nftoken_accept_offer::NFTokenAcceptOffer;
pub use nftoken_burn::NFTokenBurn;
pub use nftoken_cancel_offer::NFTokenCancelOffer;
pub use nftoken_create_offer::NFTokenCreateOffer;
pub use nftoken_mint::NFTokenMint;
pub use nftoken_modify::NFTokenModify;
pub use offer_cancel::OfferCancel;
pub use offer_create::OfferCreate;
pub use oracle_delete::OracleDelete;
pub use oracle_set::OracleSet;
pub use payment::Payment;
pub use payment_channel_claim::PaymentChannelClaim;
pub use payment_channel_create::PaymentChannelCreate;
pub use payment_channel_fund::PaymentChannelFund;
pub use permissioned_domain_delete::PermissionedDomainDelete;
pub use permissioned_domain_set::PermissionedDomainSet;
pub use set_regular_key::SetRegularKey;
pub use signer_list_set::SignerListSet;
pub use ticket_create::TicketCreate;
pub use trust_set::TrustSet;
pub use vault_clawback::VaultClawback;
pub use vault_create::VaultCreate;
pub use vault_delete::VaultDelete;
pub use vault_deposit::VaultDeposit;
pub use vault_set::VaultSet;
pub use vault_withdraw::VaultWithdraw;
pub use xchain_account_create_commit::XChainAccountCreateCommit;
pub use xchain_add_account_create_attestation::XChainAddAccountCreateAttestation;
pub use xchain_add_claim_attestation::XChainAddClaimAttestation;
pub use xchain_claim::XChainClaim;
pub use xchain_commit::XChainCommit;
pub use xchain_create_bridge::XChainCreateBridge;
pub use xchain_create_claim_id::XChainCreateClaimId;
pub use xchain_modify_bridge::XChainModifyBridge;

use serde_json::Value;

/// Polymorphic transaction enum for deserializing any transaction type.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "TransactionType")]
pub enum TransactionKind {
    Payment(Payment),
    AccountSet(AccountSet),
    TrustSet(TrustSet),
    OfferCreate(OfferCreate),
    OfferCancel(OfferCancel),
    SetRegularKey(SetRegularKey),
    SignerListSet(SignerListSet),
    AccountDelete(AccountDelete),
    TicketCreate(TicketCreate),
    DepositPreauth(DepositPreauth),
    EscrowCreate(EscrowCreate),
    EscrowFinish(EscrowFinish),
    EscrowCancel(EscrowCancel),
    CheckCreate(CheckCreate),
    CheckCash(CheckCash),
    CheckCancel(CheckCancel),
    PaymentChannelCreate(PaymentChannelCreate),
    PaymentChannelFund(PaymentChannelFund),
    PaymentChannelClaim(PaymentChannelClaim),
    NFTokenMint(NFTokenMint),
    NFTokenBurn(NFTokenBurn),
    NFTokenCreateOffer(NFTokenCreateOffer),
    NFTokenCancelOffer(NFTokenCancelOffer),
    NFTokenAcceptOffer(NFTokenAcceptOffer),
    Clawback(Clawback),
    AMMCreate(AMMCreate),
    AMMDeposit(AMMDeposit),
    AMMWithdraw(AMMWithdraw),
    AMMVote(AMMVote),
    AMMBid(AMMBid),
    AMMDelete(AMMDelete),
    DIDSet(DIDSet),
    DIDDelete(DIDDelete),
    OracleSet(OracleSet),
    OracleDelete(OracleDelete),
    VaultCreate(VaultCreate),
    VaultSet(VaultSet),
    VaultDelete(VaultDelete),
    VaultDeposit(VaultDeposit),
    VaultWithdraw(VaultWithdraw),
    VaultClawback(VaultClawback),
    MPTokenIssuanceCreate(MPTokenIssuanceCreate),
    MPTokenIssuanceDestroy(MPTokenIssuanceDestroy),
    MPTokenIssuanceSet(MPTokenIssuanceSet),
    MPTokenAuthorize(MPTokenAuthorize),
    CredentialCreate(CredentialCreate),
    CredentialAccept(CredentialAccept),
    CredentialDelete(CredentialDelete),
    XChainCreateBridge(XChainCreateBridge),
    XChainModifyBridge(XChainModifyBridge),
    XChainCreateClaimId(XChainCreateClaimId),
    XChainCommit(XChainCommit),
    XChainClaim(XChainClaim),
    XChainAccountCreateCommit(XChainAccountCreateCommit),
    XChainAddClaimAttestation(XChainAddClaimAttestation),
    XChainAddAccountCreateAttestation(XChainAddAccountCreateAttestation),
    PermissionedDomainSet(PermissionedDomainSet),
    PermissionedDomainDelete(PermissionedDomainDelete),
    DelegateSet(DelegateSet),
    AMMClawback(AMMClawback),
    NFTokenModify(NFTokenModify),
    #[serde(alias = "Batch")]
    BatchSubmit(BatchSubmit),
    LedgerStateFix(LedgerStateFix),
    /// Forward-compatible fallback for unknown transaction types.
    #[serde(other, deserialize_with = "deserialize_unknown")]
    Unknown,
}

fn deserialize_unknown<'de, D>(_deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(())
}

impl TransactionKind {
    /// Deserialize from a JSON value, falling back to Unknown for unrecognized types.
    pub fn from_json(value: &Value) -> Result<Self, crate::ProtocolError> {
        serde_json::from_value(value.clone()).map_err(crate::ProtocolError::Json)
    }
}
