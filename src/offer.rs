use lending_contracts::{
    programs::{
        lending::{LendingOffer as OfferContract, LendingOfferParameters, OfferParameters},
        program::{MetadataProgram, SimplexProgram},
    },
    utils::op_return_payload,
};
use lwk_wollet::elements::{AssetId, Transaction, Txid};
use simplex::provider::SimplicityNetwork;

use crate::{chain::has_fixed_supply, LendingError};

const MAX_BPS: u16 = 10_000;
/// The contract gives this part of the interest to the protocol, in basis points.
const PROTOCOL_FEE_BPS: u64 = 1_000;

/// The terms of a loan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LendingTerms {
    /// Asset that is lent.
    pub principal_asset: AssetId,
    /// Amount that is lent.
    pub principal_amount: u64,
    /// Asset the borrower locks.
    pub collateral_asset: AssetId,
    /// Amount the borrower locks.
    pub collateral_amount: u64,
    /// Flat interest in basis points, 2_000 is 20%.
    pub interest_bps: u16,
    /// Block height after which the lender can take the collateral.
    pub expiration_height: u32,
}

impl LendingTerms {
    /// What the borrower owes in total.
    pub fn debt(&self) -> u64 {
        // `check` guarantees that this fits, and is called before a `Terms` is used
        self.principal_amount.saturating_add(self.interest())
    }

    /// The interest, as an amount.
    pub fn interest(&self) -> u64 {
        let interest = u128::from(self.principal_amount) * u128::from(self.interest_bps);
        u64::try_from(interest / u128::from(MAX_BPS)).unwrap_or(u64::MAX)
    }

    /// Reject terms that make no sense. The contract library assumes valid input, so this runs
    /// before it sees anything from outside.
    pub(crate) fn check(&self) -> Result<(), LendingError> {
        if self.principal_amount == 0 || self.collateral_amount == 0 {
            return Err(LendingError::BadTerms("amounts must not be zero"));
        }
        if self.principal_amount.checked_add(self.interest()).is_none() {
            return Err(LendingError::BadTerms("the debt is too large"));
        }
        // The contract multiplies these in 64 bits. If that overflows, nothing can spend it and
        // the collateral is lost.
        if self
            .principal_amount
            .checked_mul(self.interest_bps.into())
            .is_none()
        {
            return Err(LendingError::BadTerms("the principal is too large"));
        }
        if self.interest() * PROTOCOL_FEE_BPS / u64::from(MAX_BPS) == 0 {
            return Err(LendingError::BadTerms(
                "the interest is too low for this contract",
            ));
        }
        if self.principal_asset == self.collateral_asset {
            return Err(LendingError::BadTerms(
                "principal and collateral are the same",
            ));
        }
        Ok(())
    }

    pub(crate) fn to_contract(self) -> OfferParameters {
        OfferParameters {
            collateral_amount: self.collateral_amount,
            principal_amount: self.principal_amount,
            loan_expiration_time: self.expiration_height,
            principal_interest_rate: self.interest_bps,
        }
    }
}

/// An offer whose terms were checked against its contract.
///
/// It can only be made from the offer's transaction, so holding one means the terms are real. It
/// does not mean they are good: show them to the user.
#[derive(Debug, Clone)]
pub struct LendingOffer {
    pub(crate) params: LendingOfferParameters,
    pub(crate) tx: Transaction,
    terms: LendingTerms,
}

impl LendingOffer {
    /// Verify an offer from its transaction. No network access.
    pub fn from_tx(
        tx: Transaction,
        protocol_fee_asset: AssetId,
        network: SimplicityNetwork,
    ) -> Result<Self, LendingError> {
        let txid = tx.txid();
        let invalid = |reason: &str| LendingError::InvalidOffer {
            txid,
            reason: reason.to_string(),
        };

        // 1. Read what the offer claims
        let metadata = tx
            .output
            .get(OfferContract::CREATION_METADATA_OUTPUT_INDEX)
            .and_then(|o| op_return_payload(&o.script_pubkey))
            .ok_or_else(|| invalid("no metadata"))?;
        let metadata = OfferContract::decode_metadata_op_return(metadata.to_vec())
            .map_err(|e| invalid(&e.to_string()))?;
        if metadata.program_id != OfferContract::get_program_id() {
            return Err(invalid("unknown contract version"));
        }
        let locked = tx
            .output
            .get(OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX)
            .ok_or_else(|| invalid("no collateral"))?;
        let terms = LendingTerms {
            principal_asset: metadata.principal_asset_id,
            principal_amount: metadata.principal_amount,
            collateral_asset: locked
                .asset
                .explicit()
                .ok_or_else(|| invalid("hidden asset"))?,
            collateral_amount: locked
                .value
                .explicit()
                .ok_or_else(|| invalid("hidden amount"))?,
            interest_bps: metadata.principal_interest_rate,
            expiration_height: metadata.loan_expiration_time,
        };
        terms.check()?;

        // 2. Rebuild the contract from the claim. Its script must be the one holding the
        //    collateral, so a lie in the metadata is caught here.
        let creation = OfferContract::try_from_tx(&tx, protocol_fee_asset, network)
            .map_err(|e| invalid(&e.to_string()))?;
        let params = *creation.offer.get_parameters();

        // 3. The NFTs are the keys to the loan, so nobody may hold a copy.
        if !has_fixed_supply(&tx, params.borrower_nft_asset_id, 1)
            || !has_fixed_supply(&tx, params.lender_nft_asset_id, 1)
        {
            return Err(invalid("a loan NFT can have copies"));
        }

        Ok(Self { params, tx, terms })
    }

    /// The verified terms.
    pub fn terms(&self) -> &LendingTerms {
        &self.terms
    }

    /// The transaction that created the offer, which identifies it.
    pub fn txid(&self) -> Txid {
        self.tx.txid()
    }
}
