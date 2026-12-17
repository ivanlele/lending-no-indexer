use lwk_wollet::elements::{AssetId, OutPoint, Txid};

/// Why the session refused to do something.
#[derive(thiserror::Error, Debug)]
#[allow(missing_docs)]
pub enum LendingError {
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

    #[error("the offer expires at block {height}, outside the allowed range {min} to {max}")]
    Expiration { height: u32, min: u32, max: u32 },

    #[error("the offer was already accepted or cancelled")]
    OfferTaken,

    #[error("the loan changed since it was fetched, fetch it again")]
    Stale,

    #[error("not possible now, allowed actions: {0:?}")]
    NotAllowed(Vec<crate::LoanAction>),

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

    #[error("this wallet cannot create offers yet, call prepare_borrower first")]
    BorrowerNotReady,

    #[error("the protocol fee asset is missing")]
    MissingProtocolFeeAsset,

    #[error("fee rate above the safety limit, see allow_high_fee_rate")]
    FeeRateTooHigh,

    #[error("the wallet is on a different network than the session")]
    WrongNetwork,

    #[error("the transaction would not do what was asked: {0}")]
    UnexpectedEffect(String),

    #[error("{0} spends the loan in a way this contract version does not know")]
    UnknownSpend(Txid),

    #[error("cannot build the transaction: {0}")]
    Build(String),
}
