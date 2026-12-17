use std::collections::{BTreeMap, HashSet};

use lwk_common::{calculate_fee, FeeRate, SignedBalance};
use lwk_wollet::{
    elements::{bitcoin::PublicKey, pset::PartiallySignedTransaction, AssetId, OutPoint, Script},
    Wollet, EC,
};
use simplex::{
    provider::SimplicityNetwork,
    transaction::{FinalTransaction, PartialInput, PartialOutput, RequiredSignature, UTXO},
};

use crate::LendingError;

/// Weight of the signature and key the signer adds to each wallet input.
const SIGNATURE_WEIGHT: usize = 110;

/// A transaction of a loan, ready to be signed, with what it does to the wallet.
#[derive(Debug, Clone)]
pub struct LendingTx {
    pset: PartiallySignedTransaction,
    balance: SignedBalance,
    fee: u64,
}

impl LendingTx {
    /// The transaction. Contract inputs are already satisfied, wallet inputs need signatures.
    pub fn pset(&self) -> &PartiallySignedTransaction {
        &self.pset
    }

    /// Net effect on the wallet, fee included. Read back from the transaction and checked against
    /// what was asked.
    pub fn balance(&self) -> &SignedBalance {
        &self.balance
    }

    /// Network fee in satoshi, already part of the balance.
    pub fn fee(&self) -> u64 {
        self.fee
    }
}

/// Puts a transaction together: contract parts first, then coins, change and fee.
pub(crate) struct Builder<'a> {
    pub ft: FinalTransaction,
    wollet: &'a Wollet,
    network: SimplicityNetwork,
    used: HashSet<OutPoint>,
    change: Vec<PartialOutput>,
    addresses: u32,
}

impl<'a> Builder<'a> {
    pub fn new(wollet: &'a Wollet, network: SimplicityNetwork) -> Self {
        Self {
            ft: FinalTransaction::new(),
            wollet,
            network,
            used: HashSet::new(),
            change: vec![],
            addresses: 0,
        }
    }

    /// Wallet coins worth at least `amount`, largest first. Change is returned at the end.
    pub fn pick(&mut self, asset: AssetId, amount: u64) -> Result<Vec<UTXO>, LendingError> {
        let mut coins = self.wollet.utxos()?;
        coins.retain(|c| c.unblinded.asset == asset && !self.used.contains(&c.outpoint));
        coins.sort_by_key(|c| std::cmp::Reverse(c.unblinded.value));

        let (mut picked, mut total) = (vec![], 0u64);
        for coin in coins {
            if total >= amount && !picked.is_empty() {
                break;
            }
            let tx = self
                .wollet
                .transaction(&coin.outpoint.txid)?
                .ok_or(LendingError::MissingOutput(coin.outpoint))?;
            let txout = tx.tx.output.get(coin.outpoint.vout as usize).cloned();
            total = total.saturating_add(coin.unblinded.value);
            self.used.insert(coin.outpoint);
            picked.push(UTXO {
                outpoint: coin.outpoint,
                txout: txout.ok_or(LendingError::MissingOutput(coin.outpoint))?,
                secrets: Some(coin.unblinded),
            });
        }
        if total < amount || picked.is_empty() {
            return Err(LendingError::InsufficientFunds {
                asset,
                needed: amount,
                available: total,
            });
        }
        // L-BTC change is left over for the fee and returned by `finish`
        if total > amount && asset != self.network.policy_asset() {
            let (script, key) = self.address(true)?;
            let change = PartialOutput::new(script, total - amount, asset).with_blinding_key(key);
            self.change.push(change);
        }
        Ok(picked)
    }

    /// Spend an output the wallet signs for.
    pub fn spend(&mut self, utxo: UTXO) {
        self.ft
            .add_input(PartialInput::new(utxo), RequiredSignature::NativeEcdsa);
    }

    /// Pay `amount` from the wallet into the transaction.
    pub fn fund(&mut self, asset: AssetId, amount: u64) -> Result<(), LendingError> {
        for coin in self.pick(asset, amount)? {
            self.spend(coin);
        }
        Ok(())
    }

    /// Send a loan NFT back to the wallet. Contracts need to read it, so it is not blinded.
    pub fn keep_nft(&mut self, asset: AssetId) -> Result<(), LendingError> {
        let (script, _) = self.address(false)?;
        self.ft.add_output(PartialOutput::new(script, 1, asset));
        Ok(())
    }

    /// Send `amount` to the wallet, blinded.
    pub fn receive(&mut self, asset: AssetId, amount: u64) -> Result<(), LendingError> {
        if amount > 0 {
            let (script, key) = self.address(false)?;
            let output = PartialOutput::new(script, amount, asset).with_blinding_key(key);
            self.ft.add_output(output);
        }
        Ok(())
    }

    /// Add change and fee, blind, satisfy the contracts, and check the result against `expected`,
    /// the wanted change of the wallet's balance without the fee.
    pub fn finish(
        mut self,
        expected: &[(AssetId, i64)],
        fee_rate: FeeRate,
    ) -> Result<LendingTx, LendingError> {
        for output in std::mem::take(&mut self.change) {
            self.ft.add_output(output);
        }

        let mut fee = 1;
        let pset = loop {
            while self.spare() <= fee as i64 {
                self.fund(self.network.policy_asset(), 1)?;
            }
            let (pset, needed) = self.assemble(fee, fee_rate)?;
            if needed <= fee {
                break pset;
            }
            // proofs vary by a few bytes between attempts
            fee = needed + 2;
        };

        let effect = self.effect(&pset);
        let mut wanted: BTreeMap<AssetId, i64> = BTreeMap::new();
        for (asset, amount) in expected {
            *wanted.entry(*asset).or_default() += amount;
        }
        *wanted.entry(self.network.policy_asset()).or_default() -= fee as i64;
        wanted.retain(|_, amount| *amount != 0);
        if effect != wanted {
            return Err(LendingError::UnexpectedEffect(format!(
                "expected {wanted:?}, got {effect:?}"
            )));
        }
        Ok(LendingTx {
            pset,
            balance: effect.into(),
            fee,
        })
    }

    /// L-BTC that is left for the fee and change.
    fn spare(&self) -> i64 {
        self.ft.calculate_fee_delta(&self.network)
    }

    fn assemble(
        &self,
        fee: u64,
        fee_rate: FeeRate,
    ) -> Result<(PartiallySignedTransaction, u64), LendingError> {
        let policy = self.network.policy_asset();
        let mut ft = self.ft.clone();
        let change = self.spare() as u64 - fee;
        let (script, key) = self.address_at(true, self.addresses)?;
        ft.add_output(PartialOutput::new(Script::new(), fee, policy));
        ft.add_output(PartialOutput::new(script, change, policy).with_blinding_key(key));

        let (mut pset, secrets) = ft.extract_pst();
        pset.blind_last(&mut rand::thread_rng(), &EC, &secrets)
            .map_err(build)?;
        self.wollet.add_details(&mut pset)?;

        let mut signatures = 0;
        for (index, input) in ft.inputs().iter().enumerate() {
            match &input.program_input {
                Some(contract) => {
                    let witness = contract
                        .program
                        .finalize(&pset, &contract.witness, index, &self.network)
                        .map_err(build)?;
                    pset.inputs_mut()[index].final_script_witness = Some(witness.into());
                }
                None => signatures += 1,
            }
        }
        let tx = pset.extract_tx().map_err(build)?;
        let weight = tx.discount_weight() + signatures * SIGNATURE_WEIGHT;
        Ok((pset, calculate_fee(weight, fee_rate.to_sat_kvb())))
    }

    /// What the finished transaction does to the wallet. The wallet marked its own inputs and
    /// outputs in `assemble`, so this does not rely on how the transaction was built.
    fn effect(&self, pset: &PartiallySignedTransaction) -> BTreeMap<AssetId, i64> {
        let mut effect: BTreeMap<AssetId, i64> = BTreeMap::new();
        for (input, built) in pset.inputs().iter().zip(self.ft.inputs()) {
            if !input.bip32_derivation.is_empty() {
                let spent = &built.partial_input;
                let hidden = spent.secrets.map(|s| (s.asset, s.value));
                if let Some((asset, amount)) = hidden.or(spent.asset.zip(spent.amount)) {
                    *effect.entry(asset).or_default() -= amount as i64;
                }
            }
        }
        for output in pset.outputs() {
            if !output.bip32_derivation.is_empty() {
                if let (Some(asset), Some(amount)) = (output.asset, output.amount) {
                    *effect.entry(asset).or_default() += amount as i64;
                }
            }
        }
        effect.retain(|_, amount| *amount != 0);
        effect
    }

    /// A fresh address for every output, so none is used twice in a transaction.
    fn address(&mut self, change: bool) -> Result<(Script, PublicKey), LendingError> {
        let address = self.address_at(change, self.addresses)?;
        self.addresses += 1;
        Ok(address)
    }

    fn address_at(&self, change: bool, offset: u32) -> Result<(Script, PublicKey), LendingError> {
        let get = |index| match change {
            true => self.wollet.change(index),
            false => self.wollet.address(index),
        };
        let next = get(None)?.index();
        let address = get(Some(next + offset))?;
        let key = address
            .address()
            .blinding_pubkey
            .ok_or_else(|| LendingError::Build("the wallet address has no blinding key".into()))?;
        Ok((address.address().script_pubkey(), PublicKey::new(key)))
    }
}

pub(crate) fn build(error: impl std::fmt::Display) -> LendingError {
    LendingError::Build(error.to_string())
}
