# Lending session without an indexer

A proof of concept. It shows that a borrower and a lender can go through every step of a loan with
only **their own wallet** and **a blockchain server** (Electrum or Esplora). There is no indexer,
no website, and the app keeps no records.

It uses the same contracts and the same Simplex revision as LWK's `LendingSession`. The branch
`newest-contracts` has the same proof on the newest contracts.

Not for real funds: nobody has reviewed this code.

## Why this is a proof and not a claim

1. **The types enforce it.** The session can only reach the outside world through one trait with
   two methods ([src/chain.rs](src/chain.rs)): get a transaction, and get a script's history. The
   app passes in whatever implements it. (Simplex, which builds the contract transactions, ships
   HTTP clients of its own. Nothing here calls them.)
2. **Nothing can be remembered.** The tests look up every loan with a wallet that was just restored
   from its descriptor, so it is found again from scratch each time.
3. **It reads loans it did not make.** `cargo run --example testnet` verifies 15 real loans on
   Liquid testnet and follows each to its current state, from a public Esplora server. Twelve were
   fully repaid, some in several parts.

The one thing a lender needs from someone else is the txid of an offer. The session reads the real
terms from the blockchain.

## Try it

```bash
cargo run --example testnet
```

The rest runs on a local node and needs `elementsd` and the Liquid build of `electrs`:

```bash
export ELEMENTSD_EXEC=/path/to/elementsd ELECTRS_LIQUID_EXEC=/path/to/electrs
```

```bash
cargo run --example demo
```

```bash
cargo test
```

The demo prints a whole loan, and everything the session asked for at each step:

```text
                                      principal  collateral   fee   asked the blockchain server for
Borrower  prepares, once per wallet          +0          +0    49     0 transactions,  0 script histories
Borrower  offers collateral                  +0     -200000   154     2 transactions,  0 script histories
Lender    accepts, given only a txid     -10000          +0   108     1 transactions,  1 script histories
Borrower  claims the principal           +10000          +0    56     5 transactions,  6 script histories
Borrower  repays 3000                     -3000      +50000   142     9 transactions,  6 script histories
Lender    claims what was repaid          +2799          +0    82     9 transactions, 12 script histories
Borrower  repays the rest                 -9000     +150000   165    16 transactions, 14 script histories
Lender    claims the rest                 +9001          +0    71    13 transactions, 12 script histories
```

## The interface

Names and patterns follow the rest of LWK.

```rust
let session = LendingSession::builder(network, &client)
    .protocol_fee_asset(asset)                       // ships with the app
    .build()?;

let offer = session.fetch_offer(txid)?;              // downloads and verifies
show_user(offer.terms());                            // what the contract really says
let tx = session.accept_offer(&wollet, &offer)?;     // takes only a verified offer

for loan in session.fetch_loans(&wollet)? {          // found from the wallet's NFTs
    show_user(loan.stage(), loan.debt(), loan.actions());
}
let tx = session.repay_loan(&wollet, &loan, amount)?;
```

Every action returns a `LendingTx`: the PSET to sign, its net effect on the wallet's balance, and
the fee. The balance is read back from the finished transaction and compared with what was asked.

## How it works

- **Finding a loan.** Each side holds an NFT. Walking back to where it was issued gives the offer.
- **Verifying it.** The terms in the offer are only a claim. The session rebuilds the contract from
  them and compares its script with the one holding the collateral. It also checks that nobody can
  hold a copy of an NFT.
- **Following it.** Every state of a loan has its own script, so the script's history shows what
  happened next, up to the latest state.

## What is tested

On a local node, [tests/loans.rs](tests/loans.rs):

- a full loan with partial repayments and early withdrawals, over Electrum and over Esplora
- cancelling, and liquidating with and without earlier repayments
- claiming the principal after a liquidation
- repayments that do not divide evenly
- changes that are not confirmed yet
- a loan whose NFT was sent to another wallet
- refusing: bad expiry dates, repaying in full before claiming, an offer that is gone, an outdated
  loan, the wrong side, impossible amounts, a loan without interest

Without a node, [tests/hostile.rs](tests/hostile.rs): altered terms, garbage, copied NFTs, a
different fee asset, and missing collateral.

## Limits

- **Browsing offers still needs an indexer or a website.** It stays outside the session.
- The server can hide transactions, so a loan may look older than it is. It cannot change them.
- The block height is the one of the wallet's last sync.
- Only one contract version is supported. Other offers are refused, so a real library needs to
  support several.
- Finished loans are not listed, because their NFT is burned.
- An NFT can only be followed while its transfers are unblinded.
- Stages do not say whether the last change is confirmed.
- Asset names are not checked. The app must identify assets by their ID.
- Nothing is cached, so a loan with many repayments needs more requests.

And from this contract version:

- A liquidation leaves one unit of the repaid money behind.
- Loans need some interest, and a few repayment amounts are refused because of rounding.
- Very large loans can only be repaid in parts up to a point, then all at once.

## Contents

| Path | |
|---|---|
| `src/chain.rs` | The only door to the outside world |
| `src/offer.rs` | Verifying an offer, no network |
| `src/loan.rs` | Following a loan, and what the user can do |
| `src/session.rs` | The interface |
| `src/tx.rs` | Coins, fee, blinding, and the final check |

The contracts come from a [fork](https://github.com/gerau/simplicity-lending) of
[simplicity-lending](https://github.com/BlockstreamResearch/simplicity-lending), the one LWK uses.
