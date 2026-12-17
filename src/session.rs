use lending_contracts::{
    programs::{
        asset_auth::AssetAuthWitnessParams,
        issuance_factory::{IssuanceFactory, IssuanceFactoryParameters},
        lending::{LendingOffer as OfferContract, LendingOfferParameters},
        program::SimplexProgram,
    },
    utils::get_random_seed,
};
use lwk_common::{FeeRate, Network};
use lwk_wollet::{
    elements::{AssetId, Script, Txid},
    ExternalUtxo, TxBuilder, Wollet,
};
use simplex::{
    provider::SimplicityNetwork,
    transaction::{
        partial_input::IssuanceInput, PartialInput, PartialOutput, RequiredSignature, UTXO,
    },
};

use crate::{
    chain::{fetch, has_fixed_supply, issuance_of, spender, utxo},
    loan::{amount as value, check_repayment, follow},
    tx::Builder,
    ChainSource, LendingError, LendingOffer, LendingTerms, LendingTx, Loan, LoanAction, LoanRole,
    LoanStage,
};

/// Units of a factory asset: one locked in the factory, one that is its key.
const FACTORY_SUPPLY: u64 = 2;

/// Goes through a loan as a borrower or a lender.
///
/// It keeps no record of loans, so there is nothing to store or lose. Methods that take a wallet
/// expect it to be synced, and use the block height of that sync.
pub struct LendingSession<'a, C: ChainSource> {
    network: Network,
    client: &'a C,
    protocol_fee_asset: AssetId,
    fee_rate: FeeRate,
    min_blocks: u32,
    max_blocks: u32,
}

/// Builder for [`LendingSession`]. These settings ship with the app and must never come from a
/// website.
pub struct LendingSessionBuilder<'a, C: ChainSource> {
    network: Network,
    client: &'a C,
    protocol_fee_asset: Option<AssetId>,
    fee_rate: FeeRate,
    allow_high_fee_rate: bool,
    min_blocks: u32,
    max_blocks: u32,
}

impl<'a, C: ChainSource> LendingSessionBuilder<'a, C> {
    /// Create a builder with the required parameters.
    pub fn new(network: Network, client: &'a C) -> Self {
        Self {
            network,
            client,
            protocol_fee_asset: None,
            fee_rate: FeeRate::default(),
            allow_high_fee_rate: false,
            // at one block per minute, between one hour and one year
            min_blocks: 60,
            max_blocks: 365 * 24 * 60,
        }
    }

    /// Asset whose holder collects the protocol fee. Offers with another one are refused.
    pub fn protocol_fee_asset(mut self, asset: AssetId) -> Self {
        self.protocol_fee_asset = Some(asset);
        self
    }

    /// Fee rate in sats/kvb, `None` for the default.
    pub fn fee_rate(mut self, fee_rate: Option<FeeRate>) -> Self {
        self.fee_rate = fee_rate.unwrap_or_default();
        self
    }

    /// Allow a fee rate higher than [`TxBuilder::MAX_FEE_RATE`].
    pub fn allow_high_fee_rate(mut self) -> Self {
        self.allow_high_fee_rate = true;
        self
    }

    /// Refuse offers that expire in fewer or more blocks than this.
    pub fn loan_duration(mut self, min_blocks: u32, max_blocks: u32) -> Self {
        self.min_blocks = min_blocks;
        self.max_blocks = max_blocks;
        self
    }

    /// Build the session.
    pub fn build(self) -> Result<LendingSession<'a, C>, LendingError> {
        if self.fee_rate.to_sat_kvb() > TxBuilder::MAX_FEE_RATE && !self.allow_high_fee_rate {
            return Err(LendingError::FeeRateTooHigh);
        }
        Ok(LendingSession {
            network: self.network,
            client: self.client,
            protocol_fee_asset: self
                .protocol_fee_asset
                .ok_or(LendingError::MissingProtocolFeeAsset)?,
            fee_rate: self.fee_rate,
            min_blocks: self.min_blocks,
            max_blocks: self.max_blocks,
        })
    }
}

impl<'a, C: ChainSource> LendingSession<'a, C> {
    /// Create a builder, from a network and a blockchain client.
    pub fn builder(network: Network, client: &'a C) -> LendingSessionBuilder<'a, C> {
        LendingSessionBuilder::new(network, client)
    }

    // Reading

    /// Download an offer and verify it. The txid is all that is needed from whoever found it.
    pub fn fetch_offer(&self, txid: Txid) -> Result<LendingOffer, LendingError> {
        let tx = fetch(self.client, txid)?;
        LendingOffer::from_tx(tx, self.protocol_fee_asset, contract_network(self.network))
    }

    /// Where an offer stands now and what is still owed, without taking part in it.
    pub fn fetch_status(&self, offer: &LendingOffer) -> Result<(LoanStage, u64), LendingError> {
        let state = follow(self.client, offer)?;
        Ok((state.stage, state.debt))
    }

    /// All open loans of this wallet.
    ///
    /// Each side of a loan holds an NFT. It leads back to the offer, and the offer leads forward
    /// to the loan's latest state.
    pub fn fetch_loans(&self, wollet: &Wollet) -> Result<Vec<Loan>, LendingError> {
        let mut loans = vec![];
        for nft in Self::single_units(wollet)? {
            let asset = nft.unblinded.asset;
            let tx = fetch(self.client, nft.outpoint.txid)?;
            let Some(origin) = issuance_of(self.client, asset, tx)? else {
                continue;
            };
            // Anyone can send junk assets, skip what is not a loan
            let Ok(offer) = LendingOffer::from_tx(
                origin,
                self.protocol_fee_asset,
                contract_network(self.network),
            ) else {
                continue;
            };
            let role = match asset {
                a if a == offer.params.borrower_nft_asset_id => LoanRole::Borrower,
                a if a == offer.params.lender_nft_asset_id => LoanRole::Lender,
                _ => continue,
            };
            loans.push(Loan {
                role,
                state: follow(self.client, &offer)?,
                offer,
                nft: signable(nft),
                height: wollet.tip().height(),
            });
        }
        Ok(loans)
    }

    // Borrower

    /// Whether the wallet can create offers, see [`LendingSession::prepare_borrower`].
    pub fn is_borrower_ready(&self, wollet: &Wollet) -> Result<bool, LendingError> {
        Ok(self.find_factory(wollet)?.is_some())
    }

    /// Needed once per wallet before creating offers.
    ///
    /// This is a transaction of its own: it makes the contract that issues loan NFTs, which the
    /// offer then spends. It costs only the network fee.
    pub fn prepare_borrower(&self, wollet: &Wollet) -> Result<LendingTx, LendingError> {
        let policy = *self.network.policy_asset();
        let mut b = self.start(wollet)?;
        let mut coins = b.pick(policy, 1)?.into_iter();
        let first = coins.next().ok_or(LendingError::BorrowerNotReady)?;
        let issued = b.ft.add_issuance_input(
            PartialInput::new(first),
            IssuanceInput::new_issuance(FACTORY_SUPPLY, 0, get_random_seed()),
            RequiredSignature::NativeEcdsa,
        );
        b.keep_nft(issued.asset_id)?;
        self.factory()
            .attach_creation(&mut b.ft, issued.asset_id, 1);
        self.finish(b, &[(issued.asset_id, 1)])
    }

    /// LendingOffer collateral for a loan.
    pub fn create_offer(
        &self,
        wollet: &Wollet,
        terms: &LendingTerms,
    ) -> Result<LendingTx, LendingError> {
        terms.check()?;
        self.check_expiration(wollet, terms)?;
        let (auth, program) = self
            .find_factory(wollet)?
            .ok_or(LendingError::BorrowerNotReady)?;
        let factory_asset = program.explicit_asset();
        let seed = get_random_seed();

        let mut b = self.start(wollet)?;
        b.spend(auth);
        b.keep_nft(factory_asset)?;
        let borrower_nft = self
            .factory()
            .attach_assets_issuance(&mut b.ft, program, IssuanceInput::new_issuance(1, 0, seed))
            .asset_id;

        let mut coins = b
            .pick(terms.collateral_asset, terms.collateral_amount)?
            .into_iter();
        let first = coins
            .next()
            .ok_or(LendingError::BadTerms("no collateral"))?;
        let lender_nft =
            b.ft.add_issuance_input(
                PartialInput::new(first),
                IssuanceInput::new_issuance(1, 0, seed),
                RequiredSignature::NativeEcdsa,
            )
            .asset_id;
        coins.for_each(|coin| b.spend(coin));

        b.keep_nft(borrower_nft)?;
        OfferContract::new_pending(LendingOfferParameters {
            collateral_asset_id: terms.collateral_asset,
            principal_asset_id: terms.principal_asset,
            borrower_nft_asset_id: borrower_nft,
            lender_nft_asset_id: lender_nft,
            protocol_fee_keeper_asset_id: self.protocol_fee_asset,
            offer_parameters: terms.to_contract(),
            network: contract_network(self.network),
        })
        .attach_creation(&mut b.ft);

        self.finish(
            b,
            &[
                (terms.collateral_asset, -signed(terms.collateral_amount)?),
                (borrower_nft, 1),
            ],
        )
    }

    /// Take back an offer nobody accepted.
    pub fn cancel_offer(&self, wollet: &Wollet, loan: &Loan) -> Result<LendingTx, LendingError> {
        let loan = self.refresh(wollet, loan, LoanAction::CancelOffer)?;
        let params = loan.offer.params;
        let lender_nft = utxo(
            &loan.offer.tx,
            OfferContract::CREATION_LENDER_NFT_OUTPUT_INDEX as u32,
        )?;

        let mut b = self.start(wollet)?;
        OfferContract::new_pending(params).attach_cancellation(
            &mut b.ft,
            loan.state.collateral,
            lender_nft,
        );
        b.spend(loan.nft);
        let collateral = loan.offer.terms().collateral_amount;
        b.receive(params.collateral_asset_id, collateral)?;

        self.finish(
            b,
            &[
                (params.collateral_asset_id, signed(collateral)?),
                (params.borrower_nft_asset_id, -1),
            ],
        )
    }

    /// Receive the principal after a lender accepted.
    pub fn claim_principal(&self, wollet: &Wollet, loan: &Loan) -> Result<LendingTx, LendingError> {
        let loan = self.refresh(wollet, loan, LoanAction::ClaimPrincipal)?;
        let params = loan.offer.params;
        let principal = loan.state.principal.ok_or(LendingError::Stale)?;
        let received = value(&principal);

        let mut b = self.start(wollet)?;
        params.get_principal_output_asset_auth().attach_unlocking(
            &mut b.ft,
            principal,
            AssetAuthWitnessParams::new(1, 0),
        );
        b.spend(loan.nft);
        b.keep_nft(params.borrower_nft_asset_id)?;
        b.receive(params.principal_asset_id, received)?;
        self.finish(b, &[(params.principal_asset_id, signed(received)?)])
    }

    /// Repay `amount`, up to the whole debt. Unlocks collateral in proportion.
    pub fn repay_loan(
        &self,
        wollet: &Wollet,
        loan: &Loan,
        amount: u64,
    ) -> Result<LendingTx, LendingError> {
        // A full repayment burns the NFT that unlocks the principal
        if loan.role == LoanRole::Borrower && loan.state.principal.is_some() {
            return Err(LendingError::UnclaimedPrincipal);
        }
        let loan = self.refresh(wollet, loan, LoanAction::RepayLoan)?;
        let params = loan.offer.params;
        let (debt, locked) = (loan.state.debt, value(&loan.state.collateral));
        check_repayment(loan.offer.terms(), &params.offer_parameters, debt, amount)?;
        let full = amount == debt;

        let mut b = self.start(wollet)?;
        b.spend(loan.nft);
        if !full {
            b.keep_nft(params.borrower_nft_asset_id)?;
        }
        OfferContract::new_active(params, debt).attach_partial_repayment(
            &mut b.ft,
            loan.state.collateral,
            loan.state.lender_vault,
            loan.state.fee_vault,
            amount,
        );
        b.fund(params.principal_asset_id, amount)?;
        let unlocked = match full {
            true => locked,
            false => {
                let unlocked_at = |d| params.offer_parameters.get_already_unlocked_collateral(d);
                unlocked_at(debt - amount) - unlocked_at(debt)
            }
        };
        b.receive(params.collateral_asset_id, unlocked)?;

        let mut expected = vec![
            (params.principal_asset_id, -signed(amount)?),
            (params.collateral_asset_id, signed(unlocked)?),
        ];
        if full {
            expected.push((params.borrower_nft_asset_id, -1));
        }
        self.finish(b, &expected)
    }

    // Lender

    /// Lend the principal of an offer.
    pub fn accept_offer(
        &self,
        wollet: &Wollet,
        offer: &LendingOffer,
    ) -> Result<LendingTx, LendingError> {
        self.check_expiration(wollet, offer.terms())?;
        let pending = utxo(
            &offer.tx,
            OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX as u32,
        )?;
        if spender(self.client, &pending)?.is_some() {
            return Err(LendingError::OfferTaken);
        }
        let params = offer.params;
        let lender_nft = utxo(
            &offer.tx,
            OfferContract::CREATION_LENDER_NFT_OUTPUT_INDEX as u32,
        )?;

        let mut b = self.start(wollet)?;
        OfferContract::new_pending(params).attach_acceptance(&mut b.ft, pending, lender_nft);
        b.keep_nft(params.lender_nft_asset_id)?;
        b.fund(params.principal_asset_id, offer.terms().principal_amount)?;
        self.finish(
            b,
            &[
                (
                    params.principal_asset_id,
                    -signed(offer.terms().principal_amount)?,
                ),
                (params.lender_nft_asset_id, 1),
            ],
        )
    }

    /// After expiry: take the collateral that is left, and what was repaid.
    ///
    /// Liquidating burns the NFT, which is also the key to the repaid money. The contract only
    /// lets all but one unit out before the loan ends, so that is taken in the same transaction.
    pub fn liquidate_loan(&self, wollet: &Wollet, loan: &Loan) -> Result<LendingTx, LendingError> {
        let loan = self.refresh(wollet, loan, LoanAction::LiquidateLoan)?;
        let params = loan.offer.params;
        let collateral = loan.collateral();
        let repaid = loan.claimable_repayment();

        let mut b = self.start(wollet)?;
        OfferContract::new_active(params, loan.state.debt)
            .attach_liquidation(&mut b.ft, loan.state.collateral);
        b.spend(loan.nft);
        if let (Some(vault), 1..) = (loan.state.lender_vault, repaid) {
            params
                .get_lender_vault(loan.state.debt)
                .attach_partial_withdrawing(&mut b.ft, vault, 1, 0, repaid);
        }
        b.receive(params.collateral_asset_id, collateral)?;
        b.receive(params.principal_asset_id, repaid)?;
        self.finish(
            b,
            &[
                (params.collateral_asset_id, signed(collateral)?),
                (params.principal_asset_id, signed(repaid)?),
                (params.lender_nft_asset_id, -1),
            ],
        )
    }

    /// Receive what was repaid so far, see [`Loan::claimable_repayment`].
    ///
    /// Possible while the loan is running. After a full repayment this also ends the loan.
    pub fn claim_repayment(&self, wollet: &Wollet, loan: &Loan) -> Result<LendingTx, LendingError> {
        let loan = self.refresh(wollet, loan, LoanAction::ClaimRepayment)?;
        let params = loan.offer.params;
        let nft = params.lender_nft_asset_id;
        let claimed = loan.claimable_repayment();
        let finished = loan.state.stage == LoanStage::Repaid;
        let vault = loan.state.lender_vault.ok_or(LendingError::Stale)?;
        let contract = params.get_lender_vault(loan.state.debt);

        let mut b = self.start(wollet)?;
        if finished {
            contract.attach_withdrawing_all(&mut b.ft, vault, 1, 0);
            b.spend(loan.nft);
            b.ft.add_output(PartialOutput::new(Script::new_op_return(b"burn"), 1, nft));
        } else {
            contract.attach_partial_withdrawing(&mut b.ft, vault, 1, 1, claimed);
            b.spend(loan.nft);
            b.keep_nft(nft)?;
        }
        b.receive(params.principal_asset_id, claimed)?;
        self.finish(
            b,
            &[
                (params.principal_asset_id, signed(claimed)?),
                (nft, if finished { -1 } else { 0 }),
            ],
        )
    }

    // Helpers

    fn start<'w>(&self, wollet: &'w Wollet) -> Result<Builder<'w>, LendingError> {
        if wollet.network() != self.network {
            return Err(LendingError::WrongNetwork);
        }
        Ok(Builder::new(wollet, contract_network(self.network)))
    }

    fn finish(
        &self,
        builder: Builder,
        expected: &[(AssetId, i64)],
    ) -> Result<LendingTx, LendingError> {
        builder.finish(expected, self.fee_rate)
    }

    fn check_expiration(&self, wollet: &Wollet, terms: &LendingTerms) -> Result<(), LendingError> {
        let min = wollet.tip().height().saturating_add(self.min_blocks);
        let max = wollet.tip().height().saturating_add(self.max_blocks);
        match (min..=max).contains(&terms.expiration_height) {
            true => Ok(()),
            false => Err(LendingError::Expiration {
                height: terms.expiration_height,
                min,
                max,
            }),
        }
    }

    /// The other side may have acted since the loan was loaded, so look again before building.
    fn refresh(
        &self,
        wollet: &Wollet,
        loan: &Loan,
        action: LoanAction,
    ) -> Result<Loan, LendingError> {
        let now = Loan {
            state: follow(self.client, &loan.offer)?,
            height: wollet.tip().height(),
            ..loan.clone()
        };
        let moved = now.state.collateral.outpoint != loan.state.collateral.outpoint;
        if moved || now.state.stage != loan.state.stage {
            return Err(LendingError::Stale);
        }
        let actions = now.actions();
        match actions.contains(&action) {
            true => Ok(now),
            false => Err(LendingError::NotAllowed(actions)),
        }
    }

    /// Explicit outputs of one unit: loan NFTs and factory keys look like this.
    fn single_units(wollet: &Wollet) -> Result<Vec<ExternalUtxo>, LendingError> {
        let mut utxos = wollet.explicit_utxos()?;
        utxos.retain(|u| u.unblinded.value == 1);
        Ok(utxos)
    }

    fn factory(&self) -> IssuanceFactory {
        IssuanceFactory::new(IssuanceFactoryParameters {
            issuing_utxos_count: 2,
            reissuance_flags: 0,
            network: contract_network(self.network),
        })
    }

    /// The factory's key is in the wallet, and the factory is always an output of the same
    /// transaction. It can only be spent together with the key, so both are unspent.
    fn find_factory(&self, wollet: &Wollet) -> Result<Option<(UTXO, UTXO)>, LendingError> {
        let script = self.factory().get_script_pubkey();
        for key in Self::single_units(wollet)? {
            let asset = key.unblinded.asset;
            let tx = fetch(self.client, key.outpoint.txid)?;
            let program = tx.output.iter().position(|o| {
                o.script_pubkey == script
                    && o.asset.explicit() == Some(asset)
                    && o.value.explicit() == Some(1)
            });
            let Some(vout) = program else {
                continue;
            };
            let program = utxo(&tx, vout as u32)?;
            let supply = FACTORY_SUPPLY;
            let origin = issuance_of(self.client, asset, tx)?;
            if origin.is_some_and(|tx| has_fixed_supply(&tx, asset, supply)) {
                return Ok(Some((signable(key), program)));
            }
        }
        Ok(None)
    }
}

fn signable(utxo: ExternalUtxo) -> UTXO {
    UTXO {
        outpoint: utxo.outpoint,
        txout: utxo.txout,
        secrets: Some(utxo.unblinded),
    }
}

fn signed(amount: u64) -> Result<i64, LendingError> {
    i64::try_from(amount).map_err(|_| LendingError::BadTerms("amount is too large"))
}

fn contract_network(network: Network) -> SimplicityNetwork {
    match network {
        Network::Liquid => SimplicityNetwork::Liquid,
        Network::TestnetLiquid => SimplicityNetwork::LiquidTestnet,
        custom => SimplicityNetwork::ElementsRegtest {
            policy_asset: *custom.policy_asset(),
        },
    }
}
