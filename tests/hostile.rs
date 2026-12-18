//! Offers made to cause harm. These need no node, because verifying is separate from fetching.
use lending_contracts::programs::lending::{
    LendingOffer as OfferContract, LendingOfferParameters, OfferParameters,
};
use lending_no_indexer::{LendingError, LendingOffer};
use lwk_wollet::elements::{
    confidential::{Asset, Nonce, Value},
    issuance::AssetEntropy,
    AssetBlindingNonce, AssetId, AssetIssuance, LockTime, OutPoint, Script, Sequence, Transaction,
    TxIn, TxOut, Txid,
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

/// An input, issuing one unit of a new asset if `issues`.
fn input(index: u8, issues: bool) -> TxIn {
    let mut asset_issuance = AssetIssuance::null();
    if issues {
        asset_issuance.amount = Value::Explicit(1);
        asset_issuance.asset_entropy = AssetEntropy::from_byte_array([7; 32]);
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

/// A well-formed offer. Inputs 1 and 2 issue the borrower and the lender NFT.
fn offer() -> Transaction {
    let inputs = vec![input(1, false), input(2, true), input(3, true)];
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
    let mut tx = offer();
    tx.output[METADATA].script_pubkey = Script::new_op_return(bytes);
    tx
}

#[test]
fn accepts_an_honest_offer() {
    let terms = *verify(offer()).unwrap().terms();
    assert_eq!(
        (terms.principal_amount, terms.collateral_amount),
        (10_000, 200_000)
    );
    assert_eq!((terms.debt(), terms.expiration_height), (12_000, 500));
}

#[test]
fn rejects_every_lie_about_the_terms() {
    let honest = metadata(&offer());
    assert_eq!(honest.len(), 50);
    for byte in 0..honest.len() {
        let mut lie = honest.clone();
        lie[byte] ^= 1;
        assert!(verify(with_metadata(&lie)).is_err(), "byte {byte}");
    }
}

#[test]
fn survives_garbage() {
    let honest = metadata(&offer());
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

/// A value hidden behind a commitment.
fn hidden() -> Value {
    let mut bytes = [0x08; 33];
    bytes[1..].copy_from_slice(&[
        0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b,
        0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8,
        0x17, 0x98,
    ]);
    Value::from_commitment(&bytes).unwrap()
}

/// The NFTs are the keys to the loan, so each must be one of a kind: issued in the offer itself,
/// as a new asset, as one visible unit, and with nothing that could make more.
#[test]
fn rejects_nfts_that_are_not_one_of_a_kind() {
    type Change = fn(&mut TxIn);
    let cases: [(&str, Change); 6] = [
        ("two units", |i| {
            i.asset_issuance.amount = Value::Explicit(2)
        }),
        ("hidden amount", |i| i.asset_issuance.amount = hidden()),
        ("reissuance tokens", |i| {
            i.asset_issuance.inflation_keys = Value::Explicit(1)
        }),
        ("hidden reissuance tokens", |i| {
            i.asset_issuance.inflation_keys = hidden()
        }),
        ("more units of an existing asset", |i| {
            let contract = i.asset_issuance.asset_entropy.into_contract_hash();
            i.asset_issuance.asset_entropy =
                AssetId::generate_asset_entropy(i.previous_output, contract);
            i.asset_issuance.asset_blinding_nonce = AssetBlindingNonce::from_byte_array([5; 32]);
        }),
        ("not issued in the offer", |i| {
            i.asset_issuance = AssetIssuance::null()
        }),
    ];

    let mut accepted = vec![];
    for (nft, issuer) in [("borrower", 1), ("lender", 2)] {
        for (case, change) in cases {
            let mut tx = offer();
            let asset = tx.input[issuer].issuance_ids().0;
            change(&mut tx.input[issuer]);
            // The asset id stays the same, so nothing but the changed field can be the reason
            if tx.input[issuer].has_issuance() {
                assert_eq!(tx.input[issuer].issuance_ids().0, asset, "{case}");
            }
            match verify(tx) {
                Err(LendingError::InvalidOffer { reason, .. }) if reason.contains("copies") => {}
                other => accepted.push(format!("{nft} NFT, {case}: {:?}", other.map(|_| ()))),
            }
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:#?}");
}

#[test]
fn rejects_a_different_protocol_fee_asset() {
    let other = AssetId::from_byte_array([8; 32]);
    assert!(LendingOffer::from_tx(offer(), other, NETWORK).is_err());
}

#[test]
fn rejects_missing_collateral() {
    let mut tx = offer();
    tx.output[OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX].value = Value::Explicit(199_999);
    assert!(verify(tx).is_err());
    // the right amount, locked by some other script
    let mut tx = offer();
    tx.output[OfferContract::CREATION_PENDING_OFFER_OUTPUT_INDEX].script_pubkey =
        Script::from(vec![0x51]);
    assert!(verify(tx).is_err());
}
