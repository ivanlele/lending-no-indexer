use lending_contracts::programs::{
    lending::{LendingOffer as OfferContract, OfferParameters},
    program::SimplexProgram,
};
use lwk_wollet::elements::Transaction;
use simplex::transaction::UTXO;

use crate::{
    chain::{fetch, spender, utxo},
    ChainSource, LendingError, LendingOffer, LendingTerms,
};

/// Which side of the loan the wallet is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum LoanRole {
    Borrower,
    Lender,
}

/// How far the loan got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum LoanStage {
    Pending,
    Cancelled,
    Active,
    Repaid,
    Liquidated,
}

/// What the user can do with a loan right now. Each has a method of the same name on
/// [`crate::LendingSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoanAction {
    /// Borrower: take the offer back.
    CancelOffer,
    /// Borrower: receive the principal.
    ClaimPrincipal,
    /// Borrower: repay a part or everything.
    RepayLoan,
    /// Lender: receive what was repaid so far.
    ClaimRepayment,
    /// Lender: the loan expired, take the collateral and whatever was repaid.
    LiquidateLoan,
}

/// Where a loan stands, worked out from its transactions.
#[derive(Debug, Clone)]
pub(crate) struct State {
    pub stage: LoanStage,
    pub debt: u64,
    /// The output holding the collateral.
    pub collateral: UTXO,
    /// The principal, until the borrower claims it.
    pub principal: Option<UTXO>,
    /// Repaid money waiting for the lender.
    pub lender_vault: Option<UTXO>,
    /// Repaid money waiting for the protocol.
    pub fee_vault: Option<UTXO>,
}

/// One of the user's loans, as it was when [`crate::LendingSession::fetch_loans`] was called.
#[derive(Debug, Clone)]
pub struct Loan {
    pub(crate) role: LoanRole,
    pub(crate) offer: LendingOffer,
    pub(crate) nft: UTXO,
    pub(crate) state: State,
    pub(crate) height: u32,
}

impl Loan {
    /// Which side the wallet is on.
    pub fn role(&self) -> LoanRole {
        self.role
    }

    /// The verified terms.
    pub fn terms(&self) -> &LendingTerms {
        self.offer.terms()
    }

    /// The offer the loan started from.
    pub fn offer(&self) -> &LendingOffer {
        &self.offer
    }

    /// How far the loan got.
    pub fn stage(&self) -> LoanStage {
        self.state.stage
    }

    /// What is still owed.
    pub fn debt(&self) -> u64 {
        self.state.debt
    }

    /// Collateral still locked.
    pub fn collateral(&self) -> u64 {
        match self.state.stage {
            LoanStage::Pending | LoanStage::Active => amount(&self.state.collateral),
            _ => 0,
        }
    }

    /// Repaid money the lender can claim now.
    ///
    /// While the loan is running, the contract keeps one unit.
    pub fn claimable_repayment(&self) -> u64 {
        let waiting = self.state.lender_vault.as_ref().map_or(0, amount);
        match self.state.stage {
            LoanStage::Repaid => waiting,
            _ => waiting.saturating_sub(1),
        }
    }

    /// What the user can do now.
    pub fn actions(&self) -> Vec<LoanAction> {
        let mut actions = vec![];
        match (self.role, self.state.stage) {
            (LoanRole::Borrower, LoanStage::Pending) => actions.push(LoanAction::CancelOffer),
            (LoanRole::Borrower, LoanStage::Active | LoanStage::Liquidated)
                if self.state.principal.is_some() =>
            {
                actions.push(LoanAction::ClaimPrincipal)
            }
            (LoanRole::Borrower, LoanStage::Active) => actions.push(LoanAction::RepayLoan),
            (LoanRole::Lender, LoanStage::Active | LoanStage::Repaid) => {
                if self.claimable_repayment() > 0 {
                    actions.push(LoanAction::ClaimRepayment);
                }
                let active = self.state.stage == LoanStage::Active;
                if active && self.height >= self.terms().expiration_height {
                    actions.push(LoanAction::LiquidateLoan);
                }
            }
            _ => {}
        }
        actions
    }
}

pub(crate) fn amount(utxo: &UTXO) -> u64 {
    let hidden = utxo.secrets.map(|s| s.value);
    utxo.txout.value.explicit().or(hidden).unwrap_or(0)
}

/// Follow a loan from its offer to its latest state, using only the chain.
///
/// Every state of a loan has its own script, so its history shows what happened next. The contract
/// fixes the position of the inputs and outputs that matter, which tells the cases apart.
pub(crate) fn follow(
    chain: &impl ChainSource,
    offer: &LendingOffer,
) -> Result<State, LendingError> {
    let params = offer.params;
    let active = |debt| OfferContract::new_active(params, debt).get_script_pubkey();
    let unknown = |tx: &Transaction| LendingError::UnknownSpend(tx.txid());
    let mut state = State {
        stage: LoanStage::Pending,
        debt: offer.terms().debt(),
        collateral: utxo(
            &offer.tx,
            OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX as u32,
        )?,
        principal: None,
        lender_vault: None,
        fee_vault: None,
    };

    while let Some((tx, input)) = spender(chain, &state.collateral)? {
        let first = utxo(&tx, 0)?;
        let burned = first.txout.script_pubkey.is_op_return();
        match (state.stage, input) {
            (LoanStage::Pending, 0) if burned => {
                state.stage = LoanStage::Cancelled;
                break;
            }
            (LoanStage::Pending, 0) if first.txout.script_pubkey == active(state.debt) => {
                state.stage = LoanStage::Active;
                state.collateral = first;
                state.principal = Some(utxo(&tx, 1)?);
            }
            (LoanStage::Active, 0) if burned => {
                state.stage = LoanStage::Liquidated;
                break;
            }
            (LoanStage::Active, 1) if burned => {
                state.stage = LoanStage::Repaid;
                state.debt = 0;
                state.lender_vault = Some(utxo(&tx, 1)?);
                break;
            }
            // Partial repayment: NFT, rest of the loan, lender vault, protocol vault
            (LoanStage::Active, 1) => {
                let collateral = utxo(&tx, 1)?;
                let has_vaults = state.lender_vault.is_some();
                let added = |index: u32| -> Result<u64, LendingError> {
                    let before = match has_vaults {
                        true => spent_amount(chain, &tx, index)?,
                        false => 0,
                    };
                    let after = utxo(&tx, index).map(|u| amount(&u)).unwrap_or(0);
                    Ok(after.saturating_sub(before))
                };
                let (lender, protocol) = (added(2)?, added(3).unwrap_or(0));
                // Once the protocol got its share, output 3 is something else. The script
                // commits to the debt, so only the right amount matches.
                let repaid = [lender.saturating_add(protocol), lender]
                    .into_iter()
                    .filter(|repaid| (1..state.debt).contains(repaid))
                    .find(|repaid| active(state.debt - repaid) == collateral.txout.script_pubkey)
                    .ok_or_else(|| unknown(&tx))?;
                state.debt -= repaid;
                state.collateral = collateral;
                state.lender_vault = Some(utxo(&tx, 2)?);
                let fee_script = params
                    .get_protocol_fee_vault(state.debt)
                    .get_script_pubkey();
                if let Some(vault) = utxo(&tx, 3)
                    .ok()
                    .filter(|u| u.txout.script_pubkey == fee_script)
                {
                    state.fee_vault = Some(vault);
                }
            }
            _ => return Err(unknown(&tx)),
        }
    }

    if let Some(principal) = &state.principal {
        if spender(chain, principal)?.is_some() {
            state.principal = None;
        }
    }
    state.lender_vault = latest(chain, state.lender_vault)?;
    state.fee_vault = latest(chain, state.fee_vault)?;
    Ok(state)
}

/// Explicit amount spent by input `index`.
fn spent_amount(
    chain: &impl ChainSource,
    tx: &Transaction,
    index: u32,
) -> Result<u64, LendingError> {
    let input = tx.input.get(index as usize);
    let outpoint = input
        .ok_or(LendingError::UnknownSpend(tx.txid()))?
        .previous_output;
    Ok(amount(&utxo(&fetch(chain, outpoint.txid)?, outpoint.vout)?))
}

/// The owner of a vault can withdraw a part, which moves the rest to a new output with the same
/// script. Find where it is now, or `None` if it was emptied.
fn latest(chain: &impl ChainSource, vault: Option<UTXO>) -> Result<Option<UTXO>, LendingError> {
    let Some(mut vault) = vault else {
        return Ok(None);
    };
    while let Some((tx, _)) = spender(chain, &vault)? {
        let rest = tx.output.iter().position(|o| {
            o.script_pubkey == vault.txout.script_pubkey && o.asset == vault.txout.asset
        });
        match rest {
            Some(vout) => vault = utxo(&tx, vout as u32)?,
            None => return Ok(None),
        }
    }
    Ok(Some(vault))
}

/// Whether the contract can take this repayment.
///
/// It computes with 64 bits and whole units, so some amounts do not work. Building them anyway
/// would fail, or leave a loan that the contract library cannot continue.
pub(crate) fn check_repayment(
    terms: &LendingTerms,
    rules: &OfferParameters,
    debt: u64,
    repay: u64,
) -> Result<(), LendingError> {
    let refuse = |reason| {
        Err(LendingError::Repayment {
            amount: repay,
            reason,
        })
    };
    if repay == 0 || repay > debt {
        return Err(LendingError::InvalidAmount {
            amount: repay,
            max: debt,
        });
    }
    let after = debt - repay;
    let fee = |debt| rules.get_already_repaid_protocol_fee(debt);
    let (total_fee, fee_repaid) = (rules.get_total_protocol_fee(), fee(after) - fee(debt));
    let paying_interest = |debt| terms.debt() - debt < terms.interest();

    if repay == fee_repaid {
        return refuse("nothing would be left for the lender");
    }
    if paying_interest(debt) && fee_repaid == 0 {
        return refuse("too small, the protocol's share would round to zero");
    }
    if after > 0 {
        if paying_interest(after) && fee(after) == total_fee {
            return refuse("it would stop just short of paying the interest, repay a little more");
        }
        if (terms.debt() - after)
            .checked_mul(terms.collateral_amount)
            .is_none()
        {
            return refuse("the loan is too large to repay this much in parts, repay everything");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lwk_wollet::elements::AssetId;

    #[test]
    fn only_repayments_the_contract_can_take() {
        let terms = |principal_amount, collateral_amount, interest_bps| LendingTerms {
            principal_asset: AssetId::from_byte_array([1; 32]),
            principal_amount,
            collateral_asset: AssetId::from_byte_array([2; 32]),
            collateral_amount,
            interest_bps,
            expiration_height: 500,
        };
        let small = terms(10_000, 200_000, 2_005);
        let large = terms(5_000_000_000, 5_000_000_000, 2_000);
        for (terms, debt, repay, ok) in [
            (small, 12_005, 0, false),
            (small, 12_005, 12_006, false),
            (small, 12_005, 9, false),
            (small, 12_005, 10, true),
            (small, 12_005, 1_999, true),
            (small, 12_005, 2_000, false),
            (small, 12_005, 2_004, false),
            (small, 12_005, 2_005, true),
            (small, 12_005, 12_005, true),
            (small, 10_000, 1, true),
            (large, 6_000_000_000, 3_000_000_000, true),
            (large, 6_000_000_000, 4_000_000_000, false),
            (large, 6_000_000_000, 6_000_000_000, true),
        ] {
            let result = check_repayment(&terms, &terms.to_contract(), debt, repay);
            assert_eq!(result.is_ok(), ok, "{debt} {repay} {result:?}");
        }
    }
}
