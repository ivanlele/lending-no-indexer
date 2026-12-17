//! Whole loans on a local node. Every `world.loan(..)` restores the wallet from its descriptor
//! first, so the loan comes from the wallet and the chain, never from memory.
mod common;
use common::*;
use lending_no_indexer::*;
use lwk_wollet::{
    blocking::BlockchainBackend,
    elements::{pset::PartiallySignedTransaction, Address},
};

fn full_loan<B: BlockchainBackend>(mut w: World<B>) {
    let terms = w.terms(w.height() + 500);

    // Borrower offers. A second offer shows that the factory is found again after use.
    let offer = w.offer(&terms);
    let loan = w.loan(Borrower);
    assert_eq!(loan.offer().txid(), offer);
    assert_eq!(
        (loan.stage(), loan.role()),
        (LoanStage::Pending, LoanRole::Borrower)
    );
    assert_eq!(loan.actions(), [LoanAction::CancelOffer]);
    let second = w.offer(&terms);
    assert_eq!(w.loans(Borrower).len(), 2);
    let cancel = w.loans(Borrower);
    let cancel = cancel.iter().find(|l| l.offer().txid() == second).unwrap();
    let tx = w
        .session()
        .cancel_offer(w.wollet(Borrower), cancel)
        .unwrap();
    w.send(Borrower, tx);

    // Lender knows the txid and nothing else
    assert!(w.loans(Lender).is_empty());
    assert_eq!(w.session().fetch_offer(offer).unwrap().terms(), &terms);
    w.accept(offer);

    // Borrower sees it, and cannot lose the principal by repaying too early
    let loan = w.loan(Borrower);
    assert_eq!(loan.actions(), [LoanAction::ClaimPrincipal]);
    let refused = w.session().repay_loan(w.wollet(Borrower), &loan, DEBT);
    assert!(matches!(refused, Err(LendingError::UnclaimedPrincipal)));
    w.claim();

    // Repay in parts. The lender withdraws in between, which moves the repaid money around.
    let (mut owed, mut received) = (DEBT, 0);
    for (amount, withdraw) in [(500, true), (700, false), (800, true), (6_000, true)] {
        w.repay(amount);
        owed -= amount;
        for who in [Borrower, Lender] {
            let loan = w.loan(who);
            assert_eq!((loan.stage(), loan.debt()), (LoanStage::Active, owed));
            let unlocked = COLLATERAL as u128 * (DEBT - owed) as u128 / DEBT as u128;
            assert_eq!(loan.collateral(), COLLATERAL - unlocked as u64);
        }
        if withdraw {
            let loan = w.loan(Lender);
            assert_eq!(loan.actions(), [LoanAction::ClaimRepayment]);
            let claimed = loan.claimable_repayment();
            let tx = w.session().claim_repayment(w.wollet(Lender), &loan);
            w.send(Lender, tx.unwrap());
            received += claimed;
        }
    }
    w.repay(owed);

    // The borrower is done, the lender collects the rest
    assert!(w.loans(Borrower).is_empty());
    let loan = w.loan(Lender);
    assert_eq!((loan.stage(), loan.debt()), (LoanStage::Repaid, 0));
    assert_eq!(loan.actions(), [LoanAction::ClaimRepayment]);
    received += loan.claimable_repayment();
    let tx = w
        .session()
        .claim_repayment(w.wollet(Lender), &loan)
        .unwrap();
    w.send(Lender, tx);
    assert_eq!(received, LENDER_GETS);
    assert!(w.loans(Lender).is_empty());
}

#[test]
fn full_loan_electrum() {
    full_loan(electrum());
}

#[test]
fn full_loan_esplora() {
    full_loan(esplora());
}

#[test]
fn liquidate_after_partial_repayment() {
    let mut w = electrum();
    let offer = w.offer(&w.terms(w.height() + 20));
    w.accept(offer);
    w.claim();
    w.repay(3_000);

    let loan = w.loan(Lender);
    assert!(!loan.actions().contains(&LoanAction::LiquidateLoan));
    let early = w.session().liquidate_loan(w.wollet(Lender), &loan);
    assert!(matches!(early, Err(LendingError::NotAllowed(_))));

    w.mine(20);
    let loan = w.loan(Lender);
    assert!(loan.actions().contains(&LoanAction::LiquidateLoan));
    let tx = w.session().liquidate_loan(w.wollet(Lender), &loan).unwrap();
    // a quarter was repaid, so a quarter of the collateral already went back
    assert_eq!(tx.balance()[&w.collateral], COLLATERAL as i64 * 3 / 4);
    // 3_000 repaid minus 10% of the interest part. The contract keeps one unit.
    assert_eq!(tx.balance()[&w.principal], 3_000 - 200 - 1);
    w.send(Lender, tx);
    assert!(w.loans(Lender).is_empty());
    assert_eq!(w.loan(Borrower).stage(), LoanStage::Liquidated);
    assert!(w.loan(Borrower).actions().is_empty());
}

#[test]
fn liquidated_borrower_can_still_claim() {
    let mut w = electrum();
    let offer = w.offer(&w.terms(w.height() + 12));
    w.accept(offer);
    w.mine(20);
    let loan = w.loan(Lender);
    let tx = w.session().liquidate_loan(w.wollet(Lender), &loan).unwrap();
    w.send(Lender, tx);

    assert_eq!(w.loan(Borrower).stage(), LoanStage::Liquidated);
    assert_eq!(w.loan(Borrower).actions(), [LoanAction::ClaimPrincipal]);
    w.claim();
    assert!(w.loan(Borrower).actions().is_empty());
}

#[test]
fn refuses_dangerous_requests() {
    let mut w = electrum();
    let height = w.height();

    // Expired, about to expire, never expiring, and a timestamp in place of a height
    w.offer(&w.terms(height + 500));
    for expiry in [1, height, height + 2, 400_000_000, 4_000_000_000] {
        let refused = w
            .session()
            .create_offer(w.wollet(Borrower), &w.terms(expiry));
        assert!(
            matches!(refused, Err(LendingError::Expiration { .. })),
            "{expiry}"
        );
    }

    // This contract version cannot handle a loan without interest
    let mut free = w.terms(height + 500);
    free.interest_bps = 0;
    let refused = w.session().create_offer(w.wollet(Borrower), &free);
    assert!(matches!(refused, Err(LendingError::BadTerms(_))));

    // The lender is protected even if the borrower's software is not
    let offer = w.offer(&w.terms(w.height() + 20));
    w.mine(17);
    let loaded = w.session().fetch_offer(offer).unwrap();
    let refused = w.session().accept_offer(w.wollet(Lender), &loaded);
    assert!(matches!(refused, Err(LendingError::Expiration { .. })));

    // A transaction that is not an offer
    let funding = w.lender.wollet.transactions().unwrap()[0].txid;
    let refused = w.session().fetch_offer(funding);
    assert!(matches!(refused, Err(LendingError::InvalidOffer { .. })));

    // An offer that is gone
    let offer = w.offer(&w.terms(w.height() + 500));
    let loaded = w.session().fetch_offer(offer).unwrap();
    w.accept(offer);
    let refused = w.session().accept_offer(w.wollet(Lender), &loaded);
    assert!(matches!(refused, Err(LendingError::OfferTaken)));

    // Acting on a loan as it was before
    let find = |loans: Vec<Loan>| loans.into_iter().find(|l| l.offer().txid() == offer);
    let old = find(w.loans(Borrower)).unwrap();
    let tx = w
        .session()
        .claim_principal(w.wollet(Borrower), &old)
        .unwrap();
    w.send(Borrower, tx);
    let refused = w.session().claim_principal(w.wollet(Borrower), &old);
    assert!(matches!(refused, Err(LendingError::NotAllowed(_))));
    let old = find(w.loans(Borrower)).unwrap();
    let tx = w
        .session()
        .repay_loan(w.wollet(Borrower), &old, 1_000)
        .unwrap();
    w.send(Borrower, tx);
    let refused = w.session().repay_loan(w.wollet(Borrower), &old, 1_000);
    assert!(matches!(refused, Err(LendingError::Stale)));

    // The wrong side, and amounts that make no sense
    let lender_view = w.loan(Lender);
    let refused = w
        .session()
        .repay_loan(w.wollet(Lender), &lender_view, 1_000);
    assert!(matches!(refused, Err(LendingError::NotAllowed(_))));
    let loan = find(w.loans(Borrower)).unwrap();
    for amount in [0, loan.debt() + 1, u64::MAX] {
        let refused = w.session().repay_loan(w.wollet(Borrower), &loan, amount);
        assert!(matches!(refused, Err(LendingError::InvalidAmount { .. })));
    }
}

#[test]
fn repayments_that_round() {
    // 2_005 of interest, so the protocol gets 200 and not 200.5
    let mut w = electrum();
    let mut terms = w.terms(w.height() + 500);
    terms.interest_bps = 2_005;
    let offer = w.offer(&terms);
    w.accept(offer);
    w.claim();

    let refused = |w: &mut World<_>, amount| {
        let loan = w.loan(Borrower);
        let tx = w.session().repay_loan(w.wollet(Borrower), &loan, amount);
        assert!(
            matches!(tx, Err(LendingError::Repayment { .. })),
            "{amount}"
        );
    };
    // the protocol's share would be zero
    refused(&mut w, 9);
    // 10% of 505 is 50, and 10% of the 1_010 repaid after the second time is 101
    w.repay(505);
    w.repay(505);
    assert_eq!(w.loan(Lender).debt(), 12_005 - 1_010);
    // the protocol would have everything while interest is still owed
    refused(&mut w, 992);
    w.repay(995);
    w.repay(1);
    let rest = w.loan(Borrower).debt();
    assert_eq!(rest, 12_005 - 2_006);
    w.repay(rest);
    let loan = w.loan(Lender);
    let tx = w
        .session()
        .claim_repayment(w.wollet(Lender), &loan)
        .unwrap();
    assert_eq!(tx.balance()[&w.principal], 12_005 - 200);
    w.send(Lender, tx);
}

#[test]
fn unconfirmed_changes_are_seen() {
    let mut w = electrum();
    let offer = w.offer(&w.terms(w.height() + 500));
    let loaded = w.session().fetch_offer(offer).unwrap();
    let tx = w.session().accept_offer(w.wollet(Lender), &loaded).unwrap();
    let txid = w.client.broadcast(&w.sign(Lender, &tx)).unwrap();

    // no block is mined
    let script = &loaded_script(&w, txid);
    for _ in 0..100 {
        if w.client.script_history(script).unwrap().contains(&txid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(w.loan(Borrower).stage(), LoanStage::Active);
    assert_eq!(w.loan(Borrower).actions(), [LoanAction::ClaimPrincipal]);
}

fn loaded_script<B: BlockchainBackend>(
    w: &World<B>,
    txid: lwk_wollet::elements::Txid,
) -> lwk_wollet::elements::Script {
    let tx = w.client.get_transaction(txid).unwrap();
    tx.output[0].script_pubkey.clone()
}

#[test]
fn loan_follows_its_nft_to_another_wallet() {
    let mut w = electrum();
    let offer = w.offer(&w.terms(w.height() + 500));
    w.accept(offer);
    w.claim();
    w.repay(3_000);

    // The lender hands the loan to someone else by sending the NFT, unblinded
    let buyer = party(w.network);
    let nft = w.lender.wollet.explicit_utxos().unwrap().remove(0);
    let asset = nft.unblinded.asset;
    let to: Address = buyer
        .wollet
        .address(None)
        .unwrap()
        .address()
        .to_unconfidential();
    let mut pset: PartiallySignedTransaction = w
        .lender
        .wollet
        .tx_builder()
        .add_external_utxos(vec![nft])
        .unwrap()
        .add_explicit_recipient(&to, 1, asset)
        .unwrap()
        .finish()
        .unwrap();
    w.lender.wollet.add_details(&mut pset).unwrap();
    lwk_common::Signer::sign(&w.lender.signer, &mut pset).unwrap();
    let tx = w.lender.wollet.finalize(&mut pset).unwrap();
    w.client.broadcast(&tx).unwrap();
    w.mine(1);

    assert!(w.loans(Lender).is_empty());
    w.lender = buyer;
    w.mine(1);
    let loan = w.loan(Lender);
    assert_eq!((loan.role(), loan.debt()), (LoanRole::Lender, DEBT - 3_000));
    assert_eq!(loan.claimable_repayment(), 3_000 - 200 - 1);
}
