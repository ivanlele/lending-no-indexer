//! A loan from offer to payout on a local node, printing everything the session asks the outside
//! world. Every loan is also looked up with a wallet just restored from its descriptor.
#[path = "../tests/common/mod.rs"]
mod common;

use std::cell::Cell;

use common::*;
use lending_no_indexer::*;
use lwk_wollet::{
    elements::{Script, Transaction, Txid},
    ElectrumClient, Wollet,
};

/// Passes requests on to the blockchain server and counts them. `Chain` has no other method, so
/// nothing can go around it.
struct Counted<'a> {
    server: &'a ElectrumClient,
    transactions: Cell<u32>,
    histories: Cell<u32>,
}

impl ChainSource for Counted<'_> {
    fn transaction(&self, txid: Txid) -> Result<Transaction, LendingError> {
        self.transactions.set(self.transactions.get() + 1);
        self.server.transaction(txid)
    }

    fn script_history(&self, script: &Script) -> Result<Vec<Txid>, LendingError> {
        self.histories.set(self.histories.get() + 1);
        self.server.script_history(script)
    }
}

type Step<'a> =
    &'a dyn Fn(&LendingSession<Counted>, &Wollet, Option<&Loan>) -> Result<LendingTx, LendingError>;

fn step(w: &mut World<ElectrumClient>, who: Who, title: &str, action: Step) -> Txid {
    let restored = w.loans(who).into_iter().next();
    let client = Counted {
        server: &w.client,
        transactions: Cell::new(0),
        histories: Cell::new(0),
    };
    let tx = {
        let (session, wollet) = (session(w.network, &client), w.wollet(who));
        let found = session.fetch_loans(wollet).unwrap().into_iter().next();
        assert_eq!(
            found.as_ref().map(Loan::debt),
            restored.as_ref().map(Loan::debt)
        );
        action(&session, wollet, found.as_ref()).unwrap()
    };
    let amount = |asset| tx.balance().get(&asset).copied().unwrap_or(0);
    println!(
        "{:<9} {:<27} {:>+9} {:>+11} {:>5}   {:>3} transactions, {:>2} script histories",
        format!("{who:?}"),
        title,
        amount(w.principal),
        amount(w.collateral),
        tx.fee(),
        client.transactions.get(),
        client.histories.get()
    );
    w.send(who, tx)
}

fn main() {
    println!("Starting a local Liquid node and an Electrum server. No indexer, no website.\n");
    let mut w = electrum();
    let terms = w.terms(w.height() + 500);
    println!(
        "{:<9} {:<27} {:>9} {:>11} {:>5}   asked the blockchain server for",
        "", "", "principal", "collateral", "fee"
    );

    step(&mut w, Borrower, "prepares, once per wallet", &|s, w, _| {
        s.prepare_borrower(w)
    });
    let offer = step(&mut w, Borrower, "offers collateral", &|s, w, _| {
        s.create_offer(w, &terms)
    });
    step(&mut w, Lender, "accepts, given only a txid", &|s, w, _| {
        let offer = s.fetch_offer(offer)?;
        assert_eq!(offer.terms(), &terms);
        s.accept_offer(w, &offer)
    });
    step(&mut w, Borrower, "claims the principal", &|s, w, l| {
        s.claim_principal(w, l.unwrap())
    });
    step(&mut w, Borrower, "repays 3000", &|s, w, l| {
        s.repay_loan(w, l.unwrap(), 3_000)
    });
    step(&mut w, Lender, "claims what was repaid", &|s, w, l| {
        s.claim_repayment(w, l.unwrap())
    });
    step(&mut w, Borrower, "repays the rest", &|s, w, l| {
        s.repay_loan(w, l.unwrap(), l.unwrap().debt())
    });
    step(&mut w, Lender, "claims the rest", &|s, w, l| {
        s.claim_repayment(w, l.unwrap())
    });

    println!(
        "\nThe lender lent 10000 and got 11800 back, 2000 of interest minus the protocol's 10%."
    );
    println!("The borrower has all the collateral back.");
}
