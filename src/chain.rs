use lwk_wollet::elements::{AssetId, OutPoint, Script, Transaction, TxIn, Txid};
use simplex::transaction::UTXO;

use crate::LendingError;

/// Everything the session can ask the outside world.
///
/// Implemented for every LWK blockchain client. The server is not trusted to be honest about a
/// transaction's contents, since the txid is checked. It can still hide transactions.
pub trait ChainSource {
    /// Get a transaction.
    fn transaction(&self, txid: Txid) -> Result<Transaction, LendingError>;

    /// Get the ids of the transactions that fund or spend a script.
    fn script_history(&self, script: &Script) -> Result<Vec<Txid>, LendingError>;
}

#[cfg(feature = "clients")]
impl<B: lwk_wollet::blocking::BlockchainBackend> ChainSource for B {
    fn transaction(&self, txid: Txid) -> Result<Transaction, LendingError> {
        Ok(self.get_transaction(txid)?)
    }

    fn script_history(&self, script: &Script) -> Result<Vec<Txid>, LendingError> {
        let history = self.get_scripts_history(&[script])?;
        Ok(history.into_iter().flatten().map(|h| h.txid).collect())
    }
}

/// How far back to look for the issuance of an NFT, so that a junk asset with a long history
/// cannot keep the session busy.
const MAX_HOPS: usize = 1_000;

pub(crate) fn fetch(chain: &impl ChainSource, txid: Txid) -> Result<Transaction, LendingError> {
    let tx = chain.transaction(txid)?;
    if tx.txid() != txid {
        return Err(LendingError::WrongTransaction(txid));
    }
    Ok(tx)
}

pub(crate) fn utxo(tx: &Transaction, vout: u32) -> Result<UTXO, LendingError> {
    let outpoint = OutPoint::new(tx.txid(), vout);
    let txout = tx.output.get(vout as usize).cloned();
    Ok(UTXO {
        outpoint,
        txout: txout.ok_or(LendingError::MissingOutput(outpoint))?,
        secrets: None,
    })
}

/// The transaction spending `utxo`, and the index of the input that does.
pub(crate) fn spender(
    chain: &impl ChainSource,
    utxo: &UTXO,
) -> Result<Option<(Transaction, u32)>, LendingError> {
    for txid in chain.script_history(&utxo.txout.script_pubkey)? {
        if txid == utxo.outpoint.txid {
            continue;
        }
        let tx = fetch(chain, txid)?;
        let input = tx
            .input
            .iter()
            .position(|i| i.previous_output == utxo.outpoint);
        if let Some(index) = input {
            return Ok(Some((tx, index as u32)));
        }
    }
    Ok(None)
}

/// Walk back from a transaction holding `asset` to the one that issued it.
pub(crate) fn issuance_of(
    chain: &impl ChainSource,
    asset: AssetId,
    mut tx: Transaction,
) -> Result<Option<Transaction>, LendingError> {
    for _ in 0..MAX_HOPS {
        if issuance_input(&tx, asset).is_some() {
            return Ok(Some(tx));
        }
        let mut previous = None;
        for input in tx.input.iter().filter(|i| !i.is_pegin) {
            let candidate = fetch(chain, input.previous_output.txid)?;
            let vout = input.previous_output.vout as usize;
            if candidate.output.get(vout).and_then(|o| o.asset.explicit()) == Some(asset) {
                previous = Some(candidate);
                break;
            }
        }
        match previous {
            Some(previous) => tx = previous,
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn issuance_input(tx: &Transaction, asset: AssetId) -> Option<&TxIn> {
    tx.input
        .iter()
        .find(|i| i.has_issuance() && i.issuance_ids().0 == asset)
}

/// Whether exactly `supply` units of `asset` can ever exist, judging from its issuance.
pub(crate) fn has_fixed_supply(tx: &Transaction, asset: AssetId, supply: u64) -> bool {
    issuance_input(tx, asset).is_some_and(|input| {
        let issuance = &input.asset_issuance;
        // An input that makes more units of an existing asset has the same asset id. It also
        // proves that the tokens for making more exist.
        issuance.asset_blinding_nonce.is_null()
            && issuance.amount.explicit() == Some(supply)
            && matches!(issuance.inflation_keys.explicit(), None | Some(0))
            && !issuance.inflation_keys.is_confidential()
    })
}
