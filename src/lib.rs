//! A lending session that needs only a wallet and a blockchain server.
//!
//! Proof of concept, not for real funds. It shows that a borrower and a lender can go through
//! every step of a loan without an indexer, a website or records kept by the app.
//!
//! The claim is checked by the types: [`Session`] reaches the outside world only through
//! [`Chain`], which has two methods, "get a transaction" and "get a script's history". Any
//! Electrum or Esplora client provides both. The only thing a lender needs from someone else is
//! the txid of the offer, passed to [`Session::load_offer`].
//!
//! ```no_run
//! # use lending_no_indexer::*;
//! # fn demo(wollet: &lwk_wollet::Wollet, client: &impl Chain, config: Config, txid: lwk_wollet::elements::Txid) -> Result<(), Error> {
//! let session = Session::new(wollet, client, config);
//!
//! let offer = session.load_offer(txid)?; // downloads and verifies
//! println!("{:?}", offer.terms()); // what the contract really says
//! let draft = session.accept(&offer)?; // takes only a verified offer
//! // the app signs and broadcasts draft.pset
//!
//! for loan in session.loans()? {
//!     println!("{:?} {:?} {:?}", loan.role(), loan.stage(), loan.actions());
//! }
//! # Ok(()) }
//! ```
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

mod chain;
mod error;
mod loan;
mod offer;
mod session;
mod tx;

pub use chain::Chain;
pub use error::Error;
pub use loan::{Action, Loan, Role, Stage};
pub use offer::{Offer, Terms};
pub use session::{Config, Session};
pub use tx::Draft;
