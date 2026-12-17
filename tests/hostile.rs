//! Offers made to cause harm. These need no node, because verifying is separate from fetching.
use lending_contracts::programs::lending::{
    LendingOffer as OfferContract, LendingOfferParameters, OfferParameters,
};
use lending_no_indexer::{LendingError, LendingOffer};
use lwk_wollet::elements::{
    confidential::{Asset, Nonce, Value},
    issuance::AssetEntropy,
    AssetId, AssetIssuance, LockTime, OutPoint, Script, Sequence, Transaction, TxIn, TxOut, Txid,
};
use rand::{Rng, RngCore};
use simplex::{provider::SimplicityNetwork, transaction::FinalTransaction};

const KEEPER: AssetId = AssetId::from_byte_array([1; 32]);
const NETWORK: SimplicityNetwork = SimplicityNetwork::LiquidTestnet;

fn output(asset: AssetId, value: u64, script: Script) -> TxOut {
    TxOut {
        asset: Asset::Explicit(asset),
        value: Value::Explicit(value),
        nonce: Nonce::Null,
        script_pubkey: script,
        witness: Default::default(),
    }
}

/// An input, issuing `supply` units of an asset if it is not zero.
fn input(index: u8, supply: u64, reissuable: bool) -> TxIn {
    let mut asset_issuance = AssetIssuance::null();
    if supply > 0 {
        asset_issuance.amount = Value::Explicit(supply);
        asset_issuance.asset_entropy = AssetEntropy::from_byte_array([7; 32]);
        if reissuable {
            asset_issuance.inflation_keys = Value::Explicit(1);
        }
    }
    TxIn {
        previous_output: OutPoint::new(Txid::from_byte_array([index; 32]), 0),
        is_pegin: false,
        script_sig: Script::new(),
        sequence: Sequence::MAX,
        asset_issuance,
        witness: Default::default(),
    }
}

/// A well-formed offer, apart from what the arguments change.
fn offer(lender_nft_supply: u64, reissuable: bool) -> Transaction {
    let inputs = vec![
        input(1, 0, false),
        input(2, 1, false),
        input(3, lender_nft_supply, reissuable),
    ];
    let params = LendingOfferParameters {
        collateral_asset_id: AssetId::from_byte_array([2; 32]),
        principal_asset_id: AssetId::from_byte_array([3; 32]),
        borrower_nft_asset_id: inputs[1].issuance_ids().0,
        lender_nft_asset_id: inputs[2].issuance_ids().0,
        protocol_fee_keeper_asset_id: KEEPER,
        offer_parameters: OfferParameters {
            collateral_amount: 200_000,
            principal_amount: 10_000,
            loan_expiration_time: 500,
            principal_interest_rate: 2_000,
        },
        network: NETWORK,
    };
    let mut contract = FinalTransaction::new();
    OfferContract::new_pending(params).attach_creation(&mut contract);

    let anyone = Script::from(vec![0x51]);
    let factory = AssetId::from_byte_array([9; 32]);
    let mut outputs = vec![
        output(factory, 1, anyone.clone()),
        output(factory, 1, anyone.clone()),
        output(params.borrower_nft_asset_id, 1, anyone),
    ];
    outputs.extend(contract.outputs().iter().map(|o| o.to_output().to_txout()));
    Transaction {
        version: 2,
        lock_time: LockTime::ZERO,
        input: inputs,
        output: outputs,
    }
}

fn verify(tx: Transaction) -> Result<LendingOffer, LendingError> {
    LendingOffer::from_tx(tx, KEEPER, NETWORK)
}

const METADATA: usize = OfferContract::CREATION_METADATA_OUTPUT_INDEX;

fn metadata(tx: &Transaction) -> Vec<u8> {
    let script = &tx.output[METADATA].script_pubkey;
    lending_contracts::utils::op_return_payload(script)
        .unwrap()
        .to_vec()
}

fn with_metadata(bytes: &[u8]) -> Transaction {
    let mut tx = offer(1, false);
    tx.output[METADATA].script_pubkey = Script::new_op_return(bytes);
    tx
}

#[test]
fn accepts_an_honest_offer() {
    let terms = *verify(offer(1, false)).unwrap().terms();
    assert_eq!(
        (terms.principal_amount, terms.collateral_amount),
        (10_000, 200_000)
    );
    assert_eq!((terms.debt(), terms.expiration_height), (12_000, 500));
}

#[test]
fn rejects_every_lie_about_the_terms() {
    let honest = metadata(&offer(1, false));
    assert_eq!(honest.len(), 50);
    for byte in 0..honest.len() {
        let mut lie = honest.clone();
        lie[byte] ^= 1;
        assert!(verify(with_metadata(&lie)).is_err(), "byte {byte}");
    }
}

#[test]
fn survives_garbage() {
    let honest = metadata(&offer(1, false));
    let mut rng = rand::thread_rng();
    for _ in 0..50 {
        let mut garbage = honest.clone();
        // keep the contract id, so that the rest gets looked at
        rng.fill_bytes(&mut garbage[4..]);
        assert!(verify(with_metadata(&garbage)).is_err());
        let length = rng.gen_range(0..80);
        garbage.resize(length, 0xff);
        assert!(verify(with_metadata(&garbage)).is_err());
    }
    // amounts that do not fit the arithmetic, and loans without interest
    for (principal, rate) in [(u64::MAX, u16::MAX), (u64::MAX, 1), (0, 0), (10_000, 0)] {
        let mut bytes = honest.clone();
        bytes[36..44].copy_from_slice(&principal.to_le_bytes());
        bytes[48..50].copy_from_slice(&rate.to_le_bytes());
        assert!(verify(with_metadata(&bytes)).is_err());
    }
}

#[test]
fn rejects_copies_of_the_lender_nft() {
    // A borrower holding a copy could take the repayment back
    assert!(verify(offer(2, false)).is_err());
    assert!(verify(offer(1, true)).is_err());
}

#[test]
fn rejects_a_different_protocol_fee_asset() {
    let other = AssetId::from_byte_array([8; 32]);
    assert!(LendingOffer::from_tx(offer(1, false), other, NETWORK).is_err());
}

#[test]
fn rejects_missing_collateral() {
    let mut tx = offer(1, false);
    tx.output[OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX].value = Value::Explicit(199_999);
    assert!(verify(tx).is_err());
    // the right amount, locked by some other script
    let mut tx = offer(1, false);
    tx.output[OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX].script_pubkey =
        Script::from(vec![0x51]);
    assert!(verify(tx).is_err());
}
