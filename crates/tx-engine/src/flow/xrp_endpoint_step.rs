//! XRPEndpointPaymentStep from XRPEndpointStep.cpp.

use rxrpl_amount::Amount;
use rxrpl_primitives::AccountId;
use rxrpl_protocol::keylet;

use super::direct_step::check_freeze;
use super::payment_sandbox::PaymentSandbox;
use super::{FlowResult, Issue, ReadView, Ter};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct XrpEndpoint {
    pub account: AccountId,
    pub last: bool,
}

impl XrpEndpoint {
    pub fn check(self, view: &dyn ReadView) -> FlowResult<()> {
        if self.account == Issue::XRP.issuer {
            return Err(Ter::TemBadPath);
        }
        if !view.exists(&keylet::account(&self.account)) {
            return Err(Ter::TerNoAccount);
        }
        let (sender, receiver) = self.accounts();
        check_freeze(view, sender, receiver, &Issue::XRP.currency)
    }

    fn accounts(self) -> (AccountId, AccountId) {
        if self.last {
            (Issue::XRP.issuer, self.account)
        } else {
            (self.account, Issue::XRP.issuer)
        }
    }

    pub fn execute(self, sb: &mut PaymentSandbox<'_>, requested: Amount) -> FlowResult<Amount> {
        let requested = requested.drops().ok_or(Ter::TefInternal)?;
        let actual = if self.last {
            requested
        } else {
            requested.min(sb.xrp_liquid(self.account)?)
        };
        let (sender, receiver) = self.accounts();
        sb.send_xrp(sender, receiver, actual)?;
        Ok(Amount::Xrp(actual))
    }
}
