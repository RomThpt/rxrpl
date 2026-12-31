use rxrpl_ledger::Ledger;
use rxrpl_primitives::AccountId;

use crate::book_index::BookIndex;
use crate::line_cache::RippleLineCache;
use crate::types::{
    Issue, PATH_STEP_ACCOUNT, PATH_STEP_CURRENCY, PATH_STEP_ISSUER, PathStep, PaymentType,
    classify_payment,
};

/// Maximum number of paths considered during search.
const MAX_PATHS: usize = 1000;
/// Maximum source candidates.
const MAX_SOURCE_CANDIDATES: usize = 50;
/// Maximum intermediate candidates per step.
const MAX_INTERMEDIATES: usize = 10;

// PaySteps rejects a step combining an account with currency or issuer.
// A book is identified by its output issue, with no issuer for XRP.
fn book_step(output: &Issue) -> PathStep {
    PathStep {
        account: None,
        currency: Some(output.currency),
        issuer: (!output.is_xrp()).then_some(output.issuer),
        step_type: if output.is_xrp() {
            PATH_STEP_CURRENCY
        } else {
            PATH_STEP_CURRENCY | PATH_STEP_ISSUER
        },
    }
}

/// Core DFS path finder.
pub struct Pathfinder<'a> {
    ledger: &'a Ledger,
    source: AccountId,
    destination: AccountId,
    src_issue: Issue,
    dst_issue: Issue,
    line_cache: &'a mut RippleLineCache,
    book_index: &'a BookIndex,
}

impl<'a> Pathfinder<'a> {
    pub fn new(
        ledger: &'a Ledger,
        source: AccountId,
        destination: AccountId,
        src_issue: Issue,
        dst_issue: Issue,
        line_cache: &'a mut RippleLineCache,
        book_index: &'a BookIndex,
    ) -> Self {
        Self {
            ledger,
            source,
            destination,
            src_issue,
            dst_issue,
            line_cache,
            book_index,
        }
    }

    /// Find payment paths from source to destination.
    pub fn find_paths(&mut self) -> Vec<Vec<PathStep>> {
        let payment_type = classify_payment(&self.src_issue, &self.dst_issue);

        match payment_type {
            PaymentType::XrpToXrp => {
                // Direct XRP-to-XRP: no path needed
                vec![vec![]]
            }
            PaymentType::IouToSameIou => self.find_iou_to_same_iou(),
            PaymentType::XrpToIou | PaymentType::IouToXrp | PaymentType::IouToDiffIou => {
                self.find_book_paths()
            }
        }
    }

    /// IOU -> same IOU (different issuer implied): via trust line chains.
    fn find_iou_to_same_iou(&mut self) -> Vec<Vec<PathStep>> {
        let mut paths = Vec::new();

        // Direct ripple path (no steps needed if accounts are connected)
        paths.push(vec![]);

        // Via trust lines from destination
        let dst_lines = self.line_cache.get_lines(self.ledger, &self.destination);
        for line in dst_lines.iter().take(MAX_SOURCE_CANDIDATES) {
            if line.currency == self.src_issue.currency && line.peer != self.source {
                paths.push(vec![PathStep {
                    account: Some(line.peer),
                    currency: None,
                    issuer: None,
                    step_type: PATH_STEP_ACCOUNT,
                }]);
            }
        }

        paths.truncate(MAX_PATHS);
        paths
    }

    fn find_book_paths(&mut self) -> Vec<Vec<PathStep>> {
        let mut paths = Vec::new();
        let src = &self.src_issue;
        let dst = &self.dst_issue;
        // A trust line lets the destination receive the output, but does
        // not itself exchange any currency.
        if !dst.is_xrp()
            && self.destination != dst.issuer
            && !self
                .line_cache
                .get_lines(self.ledger, &self.destination)
                .iter()
                .any(|line| line.peer == dst.issuer && line.currency == dst.currency)
        {
            return paths;
        }

        if self.book_index.has_book(src, dst) {
            paths.push(vec![book_step(dst)]);
        }
        if src.is_xrp() || dst.is_xrp() {
            return paths;
        }

        let xrp = Issue::xrp();
        if self.book_index.has_book(src, &xrp) && self.book_index.has_book(&xrp, dst) {
            paths.push(vec![book_step(&xrp), book_step(dst)]);
        }

        // SendMax already implies the source issuer. Additional account
        // hops must connect it to the input side of a real book.
        let lines = self.line_cache.get_lines(self.ledger, &src.issuer);
        for line in lines
            .iter()
            .filter(|line| line.currency == src.currency)
            .take(MAX_INTERMEDIATES)
        {
            let peer = line.peer;
            if peer == self.source || peer == self.destination {
                continue;
            }
            let input = Issue {
                currency: src.currency,
                issuer: peer,
            };
            if input != *dst && self.book_index.has_book(&input, dst) {
                paths.push(vec![
                    PathStep {
                        account: Some(peer),
                        currency: None,
                        issuer: None,
                        step_type: PATH_STEP_ACCOUNT,
                    },
                    book_step(dst),
                ]);
            }
        }

        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{parse_amount_issue, path_step_to_json};
    use rxrpl_codec::address::classic::encode_account_id;
    use rxrpl_protocol::keylet;
    use serde_json::json;

    #[test]
    fn xrp_bridge_requires_both_books_in_the_payment_direction() {
        let mut ledger = Ledger::genesis();
        let source = AccountId([1; 20]);
        let destination = AccountId([2; 20]);
        let usd = json!({"currency": "USD", "issuer": encode_account_id(&source), "value": "10"});
        let eur =
            json!({"currency": "EUR", "issuer": encode_account_id(&destination), "value": "10"});
        let xrp = json!("10000000");
        let find = |ledger: &Ledger, input, output| {
            let books = BookIndex::build(ledger);
            Pathfinder::new(
                ledger,
                source,
                destination,
                input,
                output,
                &mut RippleLineCache::new(),
                &books,
            )
            .find_paths()
        };
        let usd_issue = || parse_amount_issue(&usd).unwrap();
        let eur_issue = || parse_amount_issue(&eur).unwrap();
        let put_offer = |ledger: &mut Ledger, seq, pays, gets| {
            let offer = json!({"LedgerEntryType": "Offer", "TakerPays": pays, "TakerGets": gets});
            ledger
                .put_state(
                    keylet::offer(&source, seq),
                    serde_json::to_vec(&offer).unwrap(),
                )
                .unwrap();
        };
        put_offer(&mut ledger, 1, &eur, &usd);
        put_offer(&mut ledger, 2, &usd, &xrp);
        put_offer(&mut ledger, 3, &eur, &xrp);
        assert!(find(&ledger, usd_issue(), eur_issue()).is_empty());
        assert!(find(&ledger, Issue::xrp(), eur_issue()).is_empty());

        put_offer(&mut ledger, 4, &xrp, &eur);
        let paths = find(&ledger, usd_issue(), eur_issue());
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].len(), 2);
        assert_eq!(
            path_step_to_json(&paths[0][0]),
            json!({"type": 0x10, "currency": "XRP"})
        );
        assert_eq!(
            path_step_to_json(&paths[0][1]),
            json!({
                "type": 0x30, "currency": "EUR", "issuer": encode_account_id(&destination),
            })
        );
        assert_eq!(find(&ledger, usd_issue(), Issue::xrp()).len(), 1);
        assert_eq!(find(&ledger, Issue::xrp(), eur_issue()).len(), 1);
    }

    #[test]
    fn xrp_to_xrp_returns_empty_path() {
        let ledger = Ledger::genesis();
        let src = AccountId([1u8; 20]);
        let dst = AccountId([2u8; 20]);
        let book_index = BookIndex::build(&ledger);
        let mut line_cache = RippleLineCache::new();

        let mut finder = Pathfinder::new(
            &ledger,
            src,
            dst,
            Issue::xrp(),
            Issue::xrp(),
            &mut line_cache,
            &book_index,
        );

        let paths = finder.find_paths();
        assert_eq!(paths.len(), 1);
        assert!(paths[0].is_empty());
    }
}
