use lending_contracts::programs::lending::{LendingOffer, LendingOfferSpend};
use lwk_wollet::elements::Transaction;
use simplex::transaction::UTXO;

use crate::{
    chain::{fetch, spender, utxo},
    Chain, Error, Offer, Terms,
};

/// Which side of the loan the wallet is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Role {
    Borrower,
    Lender,
}

/// How far the loan got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Stage {
    Pending,
    Cancelled,
    Active,
    Repaid,
    Liquidated,
}

/// What the user can do with a loan right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Borrower: take the offer back.
    Cancel,
    /// Borrower: receive the principal.
    ClaimPrincipal,
    /// Borrower: repay a part or everything.
    Repay,
    /// Lender: take money that was already repaid, before the loan ends.
    WithdrawRepaid,
    /// Lender: the loan expired, take the collateral and whatever was repaid.
    Liquidate,
    /// Lender: everything was repaid, take it.
    Collect,
}

/// Where a loan stands, worked out from its transactions.
#[derive(Debug, Clone)]
pub(crate) struct State {
    pub stage: Stage,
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

/// One of the user's loans, as it was when [`crate::Session::loans`] was called.
#[derive(Debug, Clone)]
pub struct Loan {
    pub(crate) role: Role,
    pub(crate) offer: Offer,
    pub(crate) nft: UTXO,
    pub(crate) state: State,
    pub(crate) height: u32,
}

impl Loan {
    /// Which side the wallet is on.
    pub fn role(&self) -> Role {
        self.role
    }

    /// The verified terms.
    pub fn terms(&self) -> &Terms {
        self.offer.terms()
    }

    /// The offer the loan started from.
    pub fn offer(&self) -> &Offer {
        &self.offer
    }

    /// How far the loan got.
    pub fn stage(&self) -> Stage {
        self.state.stage
    }

    /// What is still owed.
    pub fn debt(&self) -> u64 {
        self.state.debt
    }

    /// Collateral still locked.
    pub fn collateral(&self) -> u64 {
        match self.state.stage {
            Stage::Pending | Stage::Active => amount(&self.state.collateral),
            _ => 0,
        }
    }

    /// Repaid money the lender has not taken yet.
    pub fn repaid_waiting(&self) -> u64 {
        self.state.lender_vault.as_ref().map_or(0, amount)
    }

    /// What the user can do now.
    pub fn actions(&self) -> Vec<Action> {
        let mut actions = vec![];
        match (self.role, self.state.stage) {
            (Role::Borrower, Stage::Pending) => actions.push(Action::Cancel),
            (Role::Borrower, Stage::Active | Stage::Liquidated)
                if self.state.principal.is_some() =>
            {
                actions.push(Action::ClaimPrincipal)
            }
            (Role::Borrower, Stage::Active) => actions.push(Action::Repay),
            (Role::Lender, Stage::Active) => {
                if self.repaid_waiting() > 1 {
                    actions.push(Action::WithdrawRepaid);
                }
                if self.height >= self.terms().expiry {
                    actions.push(Action::Liquidate);
                }
            }
            (Role::Lender, Stage::Repaid) if self.state.lender_vault.is_some() => {
                actions.push(Action::Collect)
            }
            _ => {}
        }
        actions
    }
}

pub(crate) fn amount(utxo: &UTXO) -> u64 {
    utxo.amount().unwrap_or(0)
}

/// Follow a loan from its offer to its latest state, using only the chain.
///
/// Every state of a loan has its own script, so its history shows what happened next.
pub(crate) fn follow(chain: &impl Chain, offer: &Offer) -> Result<State, Error> {
    let params = offer.params;
    let rules = params.offer_parameters;
    let mut contract = LendingOffer::new_pending(params);
    let mut state = State {
        stage: Stage::Pending,
        debt: offer.terms().debt(),
        collateral: utxo(
            &offer.tx,
            LendingOffer::CREATION_PENDING_OFFER_OUTPUT_INDEX as u32,
        )?,
        principal: None,
        lender_vault: None,
        fee_vault: None,
    };

    while let Some((tx, input)) = spender(chain, &state.collateral)? {
        let vaults_before = match rules.has_lender_vault(state.debt) {
            true => spent_amount(chain, &tx, 2)?.map(|lender| {
                let fee = spent_amount(chain, &tx, 3).ok().flatten();
                (lender, fee)
            }),
            false => None,
        };
        let spend = contract
            .classify_spend(&tx, input, vaults_before)
            .map_err(|e| Error::Build(e.to_string()))?;

        match spend {
            LendingOfferSpend::Cancellation(_) => {
                state.stage = Stage::Cancelled;
                break;
            }
            LendingOfferSpend::Acceptance(scan) => {
                state.stage = Stage::Active;
                state.collateral = utxo(&tx, scan.active_offer_vout)?;
                state.principal = Some(utxo(&tx, scan.borrower_principal_vout)?);
            }
            LendingOfferSpend::PartialRepayment(scan) => {
                let vout = scan
                    .continuing_offer_vout
                    .ok_or_else(|| Error::Build("repayment without a loan output".into()))?;
                state.debt = scan.debt_after;
                state.collateral = utxo(&tx, vout)?;
                state.lender_vault = Some(utxo(&tx, scan.lender_vault_vout)?);
                if let Some(vout) = scan.protocol_fee_vault_vout {
                    state.fee_vault = Some(utxo(&tx, vout)?);
                }
            }
            LendingOfferSpend::FullRepayment(scan) => {
                state.stage = Stage::Repaid;
                state.debt = 0;
                state.lender_vault = Some(utxo(&tx, scan.lender_vault_vout)?);
                break;
            }
            LendingOfferSpend::Liquidation(_) => {
                state.stage = Stage::Liquidated;
                break;
            }
        }
        contract = LendingOffer::new_active(params, state.debt);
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

/// Explicit amount spent by input `index`, if there is one.
fn spent_amount(chain: &impl Chain, tx: &Transaction, index: usize) -> Result<Option<u64>, Error> {
    let Some(input) = tx.input.get(index) else {
        return Ok(None);
    };
    let previous = fetch(chain, input.previous_output.txid)?;
    let output = previous.output.get(input.previous_output.vout as usize);
    Ok(output.and_then(|o| o.value.explicit()))
}

/// The owner of a vault can withdraw a part, which moves the rest to a new output with the same
/// script. Find where it is now, or `None` if it was emptied.
fn latest(chain: &impl Chain, vault: Option<UTXO>) -> Result<Option<UTXO>, Error> {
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
