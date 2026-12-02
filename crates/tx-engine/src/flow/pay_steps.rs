//! Payment strand construction from PaySteps.cpp.

use std::collections::HashSet;

use rxrpl_amendment::Rules;
use rxrpl_primitives::AccountId;
use rxrpl_protocol::keylet;
use rxrpl_protocol::types::result_code::ResultCategory;
use serde_json::Value;

use super::book_step::Book;
use super::direct_step::{DirectStep, no_ripple};
use super::xrp_endpoint_step::XrpEndpoint;
use super::{FlowResult, Issue, ReadView, Step, Ter, account_id, currency};

#[derive(Clone, Copy, Default)]
struct Element {
    account: Option<AccountId>,
    currency: Option<super::Currency>,
    issuer: Option<AccountId>,
}

impl Element {
    fn account(account: AccountId) -> Self {
        Self {
            account: Some(account),
            ..Self::default()
        }
    }

    fn issue(issue: Issue) -> Self {
        Self {
            currency: Some(issue.currency),
            issuer: Some(issue.issuer),
            ..Self::default()
        }
    }

    fn parse(value: &Value) -> FlowResult<Self> {
        let element = Self {
            account: value.get("account").map(account_id).transpose()?,
            currency: value.get("currency").map(currency).transpose()?,
            issuer: value.get("issuer").map(account_id).transpose()?,
        };
        let xrp = Issue::XRP.issuer;
        if element.account.is_some() && (element.currency.is_some() || element.issuer.is_some())
            || element.account.is_none() && element.currency.is_none() && element.issuer.is_none()
            || [element.account, element.issuer]
                .into_iter()
                .flatten()
                .any(|id| id == xrp || id == no_account())
            || element.currency == Some(Issue::XRP.currency) && element.issuer.is_some()
        {
            return Err(Ter::TemBadPath);
        }
        Ok(element)
    }
}

fn no_account() -> AccountId {
    let mut bytes = [0; 20];
    bytes[19] = 1;
    AccountId::from(bytes)
}

#[derive(Default)]
struct StrandBuilder {
    steps: Vec<Step>,
    direct_sources: HashSet<Issue>,
    direct_destinations: HashSet<Issue>,
    book_outputs: HashSet<Issue>,
}

impl StrandBuilder {
    fn direct(&mut self, view: &dyn ReadView, rules: &Rules, step: DirectStep) -> FlowResult<()> {
        let previous = self.steps.last().copied();
        step.check_common(view, rules, previous)?;
        let src = Issue::new(step.currency, step.src);
        let dst = Issue::new(step.currency, step.dst);
        if self.book_outputs.contains(&src)
            && matches!(previous, Some(Step::Book(book)) if book.output != src)
            || !self.direct_sources.insert(src)
            || !self.direct_destinations.insert(dst)
        {
            return Err(Ter::TemBadPathLoop);
        }
        step.check_payment(view, previous)?;
        self.steps.push(Step::Direct(step));
        Ok(())
    }

    fn book(&mut self, view: &dyn ReadView, input: Issue, output: Issue) -> FlowResult<()> {
        if input == output || (!output.native() && output.issuer == Issue::XRP.issuer) {
            return Err(Ter::TemBadPath);
        }
        if !self.book_outputs.insert(output)
            || self.direct_sources.contains(&output)
            || self.direct_destinations.contains(&output)
        {
            return Err(Ter::TemBadPathLoop);
        }
        for issue in [input, output] {
            if !issue.native() && !view.exists(&keylet::account(&issue.issuer)) {
                return Err(Ter::TecNoIssuer);
            }
        }
        if let Some(Step::Direct(previous)) = self.steps.last()
            && no_ripple(view, previous.dst, previous.src, &input.currency)?
        {
            return Err(Ter::TerNoRipple);
        }
        self.steps.push(Step::Book(Book { input, output }));
        Ok(())
    }

    fn xrp(&mut self, view: &dyn ReadView, account: AccountId, last: bool) -> FlowResult<()> {
        let step = XrpEndpoint { account, last };
        step.check(view)?;
        let seen = if last {
            &mut self.direct_sources
        } else {
            &mut self.direct_destinations
        };
        if !seen.insert(Issue::XRP) {
            return Err(Ter::TemBadPathLoop);
        }
        self.steps.push(Step::Xrp(step));
        Ok(())
    }
}

pub(super) fn payment_error(error: Ter) -> Ter {
    // Payment::doApply claims a fee for retry results from RippleCalc.
    if error.is_retryable() {
        Ter::TecPathDry
    } else {
        error
    }
}

pub(super) fn to_strands(
    view: &dyn ReadView,
    rules: &Rules,
    accounts: [AccountId; 2],
    deliver: Issue,
    send_max: Option<Issue>,
    paths: &[Value],
    default_path: bool,
) -> FlowResult<Vec<Vec<Step>>> {
    if !default_path && paths.is_empty() {
        return Err(Ter::TemRippleRedundant);
    }
    let [src, dst] = accounts;
    let mut strands = Vec::new();
    let mut last_error = Ter::TecPathDry;
    for path in default_path
        .then_some(None)
        .into_iter()
        .chain(paths.iter().map(Some))
    {
        let default = path.is_none();
        let path = path
            .map(|path| path.as_array().map(Vec::as_slice).ok_or(Ter::TemBadPath))
            .transpose()?
            .unwrap_or_default();
        match to_strand(view, rules, src, dst, deliver, send_max, path) {
            Ok(strand) => {
                if !strands.contains(&strand) {
                    strands.push(strand);
                }
            }
            Err(error)
                if error.category() == ResultCategory::Tem || (default && paths.is_empty()) =>
            {
                return Err(error);
            }
            Err(error) if !default => last_error = error,
            Err(_) => {}
        }
    }
    if strands.is_empty() {
        Err(last_error)
    } else {
        Ok(strands)
    }
}

fn to_strand(
    view: &dyn ReadView,
    rules: &Rules,
    src: AccountId,
    dst: AccountId,
    deliver: Issue,
    send_max: Option<Issue>,
    path: &[Value],
) -> FlowResult<Vec<Step>> {
    if [src, dst].contains(&Issue::XRP.issuer)
        || [src, dst, deliver.issuer, send_max.unwrap_or(deliver).issuer].contains(&no_account())
    {
        return Err(Ter::TemBadPath);
    }

    let path: Vec<_> = path.iter().map(Element::parse).collect::<FlowResult<_>>()?;
    let initial = Issue::new(send_max.unwrap_or(deliver).currency, src);
    let mut normalized = vec![Element {
        account: Some(src),
        ..Element::issue(initial)
    }];
    if let Some(send_max) = send_max
        && send_max.issuer != src
        && path.first().and_then(|element| element.account) != Some(send_max.issuer)
    {
        normalized.push(Element::account(send_max.issuer));
    }
    normalized.extend(path);
    let last_currency = normalized
        .iter()
        .rev()
        .find_map(|e| e.currency)
        .unwrap_or(initial.currency);
    if last_currency != deliver.currency {
        normalized.push(Element::issue(deliver));
    }
    if normalized.last().and_then(|e| e.account) != Some(deliver.issuer) && dst != deliver.issuer {
        normalized.push(Element::account(deliver.issuer));
    }
    if normalized.last().and_then(|e| e.account) != Some(dst) {
        normalized.push(Element::account(dst));
    }

    let mut result = StrandBuilder::default();
    let mut asset = initial;
    for (index, pair) in normalized.windows(2).enumerate() {
        let [cur, next] = [pair[0], pair[1]];
        let last = index == normalized.len() - 2;
        asset = Issue::new(
            cur.currency.unwrap_or(asset.currency),
            cur.account.or(cur.issuer).unwrap_or(asset.issuer),
        );
        match (cur.account, next.account) {
            (Some(source), _) if index == 0 && asset.native() => result.xrp(view, source, false)?,
            (Some(source), Some(destination)) if last && source == Issue::XRP.issuer => {
                result.xrp(view, destination, true)?
            }
            (Some(src), Some(dst)) => result.direct(
                view,
                rules,
                DirectStep {
                    src,
                    dst,
                    currency: asset.currency,
                    last,
                },
            )?,
            (None, Some(dst)) => {
                if asset.issuer != dst && dst != Issue::XRP.issuer {
                    if asset.native() {
                        if !last {
                            return Err(Ter::TemBadPath);
                        }
                        result.xrp(view, dst, true)?;
                    } else {
                        // An implicit hop uses the offer's output issuer.
                        result.direct(
                            view,
                            rules,
                            DirectStep {
                                src: asset.issuer,
                                dst,
                                currency: asset.currency,
                                last: false,
                            },
                        )?;
                    }
                }
            }
            (_, None) => {
                let output = Issue::new(
                    next.currency.unwrap_or(asset.currency),
                    next.issuer.unwrap_or(asset.issuer),
                );
                result.book(view, asset, output)?;
            }
        }
    }

    // Validate the effective chain, including the implied XRP account.
    let mut account = src;
    let mut issue = initial;
    for step in &result.steps {
        let (from, to) = match *step {
            Step::Direct(step) => (step.src, step.dst),
            Step::Book(book) => {
                if book.input != issue {
                    return Err(Ter::TemBadPath);
                }
                issue = book.output;
                (book.input.issuer, book.output.issuer)
            }
            Step::Xrp(step) if step.last => (Issue::XRP.issuer, step.account),
            Step::Xrp(step) => (step.account, Issue::XRP.issuer),
        };
        if from != account {
            return Err(Ter::TemBadPath);
        }
        account = to;
        if !issue.native() {
            issue.issuer = to;
        }
    }
    if account != dst || issue.currency != deliver.currency || result.steps.is_empty() {
        return Err(Ter::TemBadPath);
    }
    Ok(result.steps)
}
