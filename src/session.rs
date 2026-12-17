use lending_contracts::{
    programs::{
        asset_auth::AssetAuthWitnessParams,
        issuance_factory::{IssuanceFactory, IssuanceFactoryParameters},
        lending::{LendingOffer, LendingOfferParameters},
        program::SimplexProgram,
    },
    utils::get_random_seed,
};
use lwk_common::Network;
use lwk_wollet::{
    elements::{AssetId, Script, Txid},
    ExternalUtxo, Wollet,
};
use simplex::{
    provider::SimplicityNetwork,
    transaction::{
        partial_input::IssuanceInput, PartialInput, PartialOutput, RequiredSignature, UTXO,
    },
};

use crate::{
    chain::{fetch, has_fixed_supply, issuance_of, spender, utxo},
    loan::{amount, check_repayment, follow},
    tx::Builder,
    Action, Chain, Draft, Error, Loan, Offer, Role, Stage, Terms,
};

/// Units of a factory asset: one locked in the factory, one that is its key.
const FACTORY_SUPPLY: u64 = 2;

/// Settings that ship with the app. They must never come from a website.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Asset whose holder collects the protocol fee.
    pub protocol_fee_asset: AssetId,
    /// Fee rate in sats/kvB.
    pub fee_rate: f32,
    /// Refuse to build a transaction with a higher fee, in sats.
    pub max_fee: u64,
    /// Refuse offers that expire in fewer blocks than this.
    pub min_blocks: u32,
    /// Refuse offers that expire in more blocks than this.
    pub max_blocks: u32,
}

impl Config {
    /// Defaults for one block per minute: offers must last between one hour and one year.
    pub fn new(protocol_fee_asset: AssetId) -> Self {
        Self {
            protocol_fee_asset,
            fee_rate: lwk_common::DEFAULT_FEE_RATE,
            max_fee: 10_000,
            min_blocks: 60,
            max_blocks: 365 * 24 * 60,
        }
    }
}

/// Goes through a loan as a borrower or a lender.
///
/// It borrows the app's synced wallet and keeps nothing, so there is no state to store or lose.
/// The block height is the one of the wallet's last sync.
pub struct Session<'a, C: Chain> {
    wollet: &'a Wollet,
    chain: &'a C,
    config: Config,
    network: SimplicityNetwork,
}

impl<'a, C: Chain> Session<'a, C> {
    /// Create a session on top of a wallet and a blockchain server.
    pub fn new(wollet: &'a Wollet, chain: &'a C, config: Config) -> Self {
        let network = match wollet.network() {
            Network::Liquid => SimplicityNetwork::Liquid,
            Network::TestnetLiquid => SimplicityNetwork::LiquidTestnet,
            custom => SimplicityNetwork::ElementsRegtest {
                policy_asset: *custom.policy_asset(),
            },
        };
        Self {
            wollet,
            chain,
            config,
            network,
        }
    }

    // Reading

    /// Download an offer and verify it. The txid is all that is needed from whoever found it.
    pub fn load_offer(&self, txid: Txid) -> Result<Offer, Error> {
        let tx = fetch(self.chain, txid)?;
        Offer::from_tx(tx, self.config.protocol_fee_asset, self.network)
    }

    /// Where an offer stands now and what is still owed, without taking part in it.
    pub fn look_up(&self, offer: &Offer) -> Result<(Stage, u64), Error> {
        let state = follow(self.chain, offer)?;
        Ok((state.stage, state.debt))
    }

    /// All open loans of this wallet.
    ///
    /// Each side of a loan holds an NFT. It leads back to the offer, and the offer leads forward
    /// to the loan's latest state.
    pub fn loans(&self) -> Result<Vec<Loan>, Error> {
        let mut loans = vec![];
        for nft in self.single_units()? {
            let asset = nft.unblinded.asset;
            let tx = fetch(self.chain, nft.outpoint.txid)?;
            let Some(origin) = issuance_of(self.chain, asset, tx)? else {
                continue;
            };
            // Anyone can send junk assets, skip what is not a loan
            let Ok(offer) = Offer::from_tx(origin, self.config.protocol_fee_asset, self.network)
            else {
                continue;
            };
            let role = match asset {
                a if a == offer.params.borrower_nft_asset_id => Role::Borrower,
                a if a == offer.params.lender_nft_asset_id => Role::Lender,
                _ => continue,
            };
            loans.push(Loan {
                role,
                state: follow(self.chain, &offer)?,
                offer,
                nft: signable(nft),
                height: self.height(),
            });
        }
        Ok(loans)
    }

    // Borrower

    /// Whether the wallet can create offers, see [`Session::setup_factory`].
    pub fn has_factory(&self) -> Result<bool, Error> {
        Ok(self.find_factory()?.is_some())
    }

    /// Needed once per wallet before creating offers: makes the contract that issues loan NFTs.
    pub fn setup_factory(&self) -> Result<Draft, Error> {
        let policy = self.network.policy_asset();
        let mut b = self.builder();
        let mut coins = b.pick(policy, 1)?.into_iter();
        let first = coins.next().ok_or(Error::NoFactory)?;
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

    /// Offer collateral for a loan.
    pub fn create_offer(&self, terms: &Terms) -> Result<Draft, Error> {
        terms.check()?;
        self.check_expiry(terms)?;
        let (auth, program) = self.find_factory()?.ok_or(Error::NoFactory)?;
        let factory_asset = program.explicit_asset();
        let seed = get_random_seed();

        let mut b = self.builder();
        b.spend(auth);
        b.keep_nft(factory_asset)?;
        let borrower_nft = self
            .factory()
            .attach_assets_issuance(&mut b.ft, program, IssuanceInput::new_issuance(1, 0, seed))
            .asset_id;

        let mut coins = b
            .pick(terms.collateral_asset, terms.collateral)?
            .into_iter();
        let first = coins.next().ok_or(Error::BadTerms("no collateral"))?;
        let lender_nft =
            b.ft.add_issuance_input(
                PartialInput::new(first),
                IssuanceInput::new_issuance(1, 0, seed),
                RequiredSignature::NativeEcdsa,
            )
            .asset_id;
        coins.for_each(|coin| b.spend(coin));

        b.keep_nft(borrower_nft)?;
        LendingOffer::new_pending(LendingOfferParameters {
            collateral_asset_id: terms.collateral_asset,
            principal_asset_id: terms.principal_asset,
            borrower_nft_asset_id: borrower_nft,
            lender_nft_asset_id: lender_nft,
            protocol_fee_keeper_asset_id: self.config.protocol_fee_asset,
            offer_parameters: terms.to_contract(),
            network: self.network,
        })
        .attach_creation(&mut b.ft);

        self.finish(
            b,
            &[
                (terms.collateral_asset, -signed(terms.collateral)?),
                (borrower_nft, 1),
            ],
        )
    }

    /// Take back an offer nobody accepted.
    pub fn cancel(&self, loan: &Loan) -> Result<Draft, Error> {
        let loan = self.refresh(loan, Action::Cancel)?;
        let params = loan.offer.params;
        let lender_nft = utxo(
            &loan.offer.tx,
            LendingOffer::CREATION_LENDER_NFT_OUTPUT_INDEX as u32,
        )?;

        let mut b = self.builder();
        LendingOffer::new_pending(params).attach_cancellation(
            &mut b.ft,
            loan.state.collateral,
            lender_nft,
        );
        b.spend(loan.nft);
        let collateral = loan.offer.terms().collateral;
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
    pub fn claim_principal(&self, loan: &Loan) -> Result<Draft, Error> {
        let loan = self.refresh(loan, Action::ClaimPrincipal)?;
        let params = loan.offer.params;
        let principal = loan.state.principal.ok_or(Error::Stale)?;
        let received = amount(&principal);

        let mut b = self.builder();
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

    /// Repay `amount_to_repay`, up to the whole debt. Unlocks collateral in proportion.
    pub fn repay(&self, loan: &Loan, amount_to_repay: u64) -> Result<Draft, Error> {
        // A full repayment burns the NFT that unlocks the principal
        if loan.role == Role::Borrower && loan.state.principal.is_some() {
            return Err(Error::UnclaimedPrincipal);
        }
        let loan = self.refresh(loan, Action::Repay)?;
        let params = loan.offer.params;
        let (debt, locked) = (loan.state.debt, amount(&loan.state.collateral));
        check_repayment(
            loan.offer.terms(),
            &params.offer_parameters,
            debt,
            amount_to_repay,
        )?;
        let full = amount_to_repay == debt;

        let mut b = self.builder();
        b.spend(loan.nft);
        if !full {
            b.keep_nft(params.borrower_nft_asset_id)?;
        }
        LendingOffer::new_active(params, debt).attach_partial_repayment(
            &mut b.ft,
            loan.state.collateral,
            loan.state.lender_vault,
            loan.state.fee_vault,
            amount_to_repay,
        );
        b.fund(params.principal_asset_id, amount_to_repay)?;
        let unlocked = match full {
            true => locked,
            false => {
                let unlocked_at = |d| params.offer_parameters.get_already_unlocked_collateral(d);
                unlocked_at(debt - amount_to_repay) - unlocked_at(debt)
            }
        };
        b.receive(params.collateral_asset_id, unlocked)?;

        let mut expected = vec![
            (params.principal_asset_id, -signed(amount_to_repay)?),
            (params.collateral_asset_id, signed(unlocked)?),
        ];
        if full {
            expected.push((params.borrower_nft_asset_id, -1));
        }
        self.finish(b, &expected)
    }

    // Lender

    /// Lend the principal of an offer.
    pub fn accept(&self, offer: &Offer) -> Result<Draft, Error> {
        self.check_expiry(offer.terms())?;
        let pending = utxo(
            &offer.tx,
            LendingOffer::CREATION_PENDING_OFFER_OUTPUT_INDEX as u32,
        )?;
        if spender(self.chain, &pending)?.is_some() {
            return Err(Error::OfferTaken);
        }
        let params = offer.params;
        let lender_nft = utxo(
            &offer.tx,
            LendingOffer::CREATION_LENDER_NFT_OUTPUT_INDEX as u32,
        )?;

        let mut b = self.builder();
        LendingOffer::new_pending(params).attach_acceptance(&mut b.ft, pending, lender_nft);
        b.keep_nft(params.lender_nft_asset_id)?;
        b.fund(params.principal_asset_id, offer.terms().principal)?;
        self.finish(
            b,
            &[
                (params.principal_asset_id, -signed(offer.terms().principal)?),
                (params.lender_nft_asset_id, 1),
            ],
        )
    }

    /// Take money that was repaid while the loan is still running. The contract wants at least
    /// one unit to stay.
    pub fn withdraw_repaid(&self, loan: &Loan, withdraw: u64) -> Result<Draft, Error> {
        let loan = self.refresh(loan, Action::WithdrawRepaid)?;
        let params = loan.offer.params;
        let max = loan.repaid_waiting() - 1;
        if withdraw == 0 || withdraw > max {
            return Err(Error::InvalidAmount {
                amount: withdraw,
                max,
            });
        }
        let vault = loan.state.lender_vault.ok_or(Error::Stale)?;

        let mut b = self.builder();
        params
            .get_lender_vault(loan.state.debt)
            .attach_partial_withdrawing(&mut b.ft, vault, 1, 1, withdraw);
        b.spend(loan.nft);
        b.keep_nft(params.lender_nft_asset_id)?;
        b.receive(params.principal_asset_id, withdraw)?;
        self.finish(b, &[(params.principal_asset_id, signed(withdraw)?)])
    }

    /// After expiry: take the collateral that is left, and what was repaid.
    ///
    /// Liquidating burns the NFT, which is also the key to the repaid money. The contract only
    /// lets all but one unit out before the loan ends, so that is taken in the same transaction.
    pub fn liquidate(&self, loan: &Loan) -> Result<Draft, Error> {
        let loan = self.refresh(loan, Action::Liquidate)?;
        let params = loan.offer.params;
        let collateral = loan.collateral();
        let repaid = loan.repaid_waiting().saturating_sub(1);

        let mut b = self.builder();
        LendingOffer::new_active(params, loan.state.debt)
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

    /// After a full repayment: take the money.
    pub fn collect(&self, loan: &Loan) -> Result<Draft, Error> {
        let loan = self.refresh(loan, Action::Collect)?;
        let params = loan.offer.params;
        let repaid = loan.repaid_waiting();
        let vault = loan.state.lender_vault.ok_or(Error::Stale)?;

        let mut b = self.builder();
        params
            .get_lender_vault(0)
            .attach_withdrawing_all(&mut b.ft, vault, 1, 0);
        b.spend(loan.nft);
        b.ft.add_output(PartialOutput::new(
            Script::new_op_return(b"burn"),
            1,
            params.lender_nft_asset_id,
        ));
        b.receive(params.principal_asset_id, repaid)?;
        self.finish(
            b,
            &[
                (params.principal_asset_id, signed(repaid)?),
                (params.lender_nft_asset_id, -1),
            ],
        )
    }

    // Helpers

    fn height(&self) -> u32 {
        self.wollet.tip().height()
    }

    fn builder(&self) -> Builder<'a> {
        Builder::new(self.wollet, self.network)
    }

    fn finish(&self, builder: Builder, expected: &[(AssetId, i64)]) -> Result<Draft, Error> {
        builder.finish(expected, self.config.fee_rate, self.config.max_fee)
    }

    fn check_expiry(&self, terms: &Terms) -> Result<(), Error> {
        let min = self.height().saturating_add(self.config.min_blocks);
        let max = self.height().saturating_add(self.config.max_blocks);
        match (min..=max).contains(&terms.expiry) {
            true => Ok(()),
            false => Err(Error::Expiry {
                expiry: terms.expiry,
                min,
                max,
            }),
        }
    }

    /// The other side may have acted since the loan was loaded, so look again before building.
    fn refresh(&self, loan: &Loan, action: Action) -> Result<Loan, Error> {
        let now = Loan {
            state: follow(self.chain, &loan.offer)?,
            height: self.height(),
            ..loan.clone()
        };
        let moved = now.state.collateral.outpoint != loan.state.collateral.outpoint;
        if moved || now.state.stage != loan.state.stage {
            return Err(Error::Stale);
        }
        let actions = now.actions();
        match actions.contains(&action) {
            true => Ok(now),
            false => Err(Error::NotAllowed(actions)),
        }
    }

    /// Explicit outputs of one unit: loan NFTs and factory keys look like this.
    fn single_units(&self) -> Result<Vec<ExternalUtxo>, Error> {
        let mut utxos = self.wollet.explicit_utxos()?;
        utxos.retain(|u| u.unblinded.value == 1);
        Ok(utxos)
    }

    fn factory(&self) -> IssuanceFactory {
        IssuanceFactory::new(IssuanceFactoryParameters {
            issuing_utxos_count: 2,
            reissuance_flags: 0,
            network: self.network,
        })
    }

    /// The factory's key is in the wallet, and the factory is always an output of the same
    /// transaction. It can only be spent together with the key, so both are unspent.
    fn find_factory(&self) -> Result<Option<(UTXO, UTXO)>, Error> {
        let script = self.factory().get_script_pubkey();
        for key in self.single_units()? {
            let asset = key.unblinded.asset;
            let tx = fetch(self.chain, key.outpoint.txid)?;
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
            let origin = issuance_of(self.chain, asset, tx)?;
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

fn signed(amount: u64) -> Result<i64, Error> {
    i64::try_from(amount).map_err(|_| Error::BadTerms("amount is too large"))
}
