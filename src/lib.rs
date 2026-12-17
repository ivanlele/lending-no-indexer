//! A lending session that needs only a wallet and a blockchain server.
//!
//! Proof of concept, not for real funds. It shows that a borrower and a lender can go through
//! every step of a loan without an indexer, a website or records kept by the app.
//!
//! The claim is checked by the types: [`LendingSession`] reaches the outside world only through
//! [`ChainSource`], which has two methods, "get a transaction" and "get a script's history". Any
//! Electrum or Esplora client provides both. The only thing a lender needs from someone else is
//! the txid of the offer, passed to [`LendingSession::fetch_offer`].
//!
//! ```no_run
//! # use lending_no_indexer::*;
//! # fn demo(network: lwk_common::Network, client: &impl ChainSource, asset: lwk_wollet::elements::AssetId, wollet: &lwk_wollet::Wollet, txid: lwk_wollet::elements::Txid) -> Result<(), LendingError> {
//! let session = LendingSession::builder(network, client)
//!     .protocol_fee_asset(asset)
//!     .build()?;
//!
//! let offer = session.fetch_offer(txid)?; // downloads and verifies
//! println!("{:?}", offer.terms()); // what the contract really says
//! let tx = session.accept_offer(wollet, &offer)?; // takes only a verified offer
//! // the app signs and broadcasts tx.pset()
//!
//! for loan in session.fetch_loans(wollet)? {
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

pub use chain::ChainSource;
pub use error::LendingError;
pub use loan::{Loan, LoanAction, LoanRole, LoanStage};
pub use offer::{LendingOffer, LendingTerms};
pub use session::{LendingSession, LendingSessionBuilder};
pub use tx::LendingTx;
