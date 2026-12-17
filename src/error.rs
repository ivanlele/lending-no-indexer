use lwk_wollet::elements::{AssetId, OutPoint, Txid};

/// Why the session refused to do something.
#[derive(thiserror::Error, Debug)]
#[allow(missing_docs)]
pub enum Error {
    #[error("wallet or blockchain server: {0}")]
    Wallet(#[from] lwk_wollet::Error),

    #[error("the server returned a different transaction than {0}")]
    WrongTransaction(Txid),

    #[error("output {0} does not exist")]
    MissingOutput(OutPoint),

    #[error("{txid} is not a valid lending offer: {reason}")]
    InvalidOffer { txid: Txid, reason: String },

    #[error("bad terms: {0}")]
    BadTerms(&'static str),

    #[error("the offer expires at block {expiry}, outside the allowed range {min} to {max}")]
    Expiry { expiry: u32, min: u32, max: u32 },

    #[error("the offer was already accepted or cancelled")]
    OfferTaken,

    #[error("the loan changed since it was loaded, load it again")]
    Stale,

    #[error("not possible now, allowed actions: {0:?}")]
    NotAllowed(Vec<crate::Action>),

    #[error("claim the principal first: a full repayment burns the only key to it")]
    UnclaimedPrincipal,

    #[error("invalid amount {amount}, must be between 1 and {max}")]
    InvalidAmount { amount: u64, max: u64 },

    #[error("cannot repay {amount} now: {reason}")]
    Repayment { amount: u64, reason: &'static str },

    #[error("not enough of {asset}: need {needed}, have {available}")]
    InsufficientFunds {
        asset: AssetId,
        needed: u64,
        available: u64,
    },

    #[error("no issuance factory in this wallet, call setup_factory first")]
    NoFactory,

    #[error("fee of {0} sats is above the configured limit")]
    FeeTooHigh(u64),

    #[error("the transaction would not do what was asked: {0}")]
    UnexpectedEffect(String),

    #[error("{0} spends the loan in a way this contract version does not know")]
    UnknownSpend(Txid),

    #[error("cannot build the transaction: {0}")]
    Build(String),
}
