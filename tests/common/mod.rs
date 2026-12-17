//! A borrower and a lender on a local Liquid regtest node. No indexer is ever started.
#![allow(dead_code)]
use std::{str::FromStr, thread::sleep, time::Duration};

use lending_no_indexer::*;
use lwk_common::{Network, Signer};
use lwk_signer::SwSigner;
use lwk_test_util::{generate_mnemonic, generate_view_key, TestEnv, TestEnvBuilder};
use lwk_wollet::{
    blocking::{BlockchainBackend, EsploraClient},
    elements::{AssetId, Transaction, Txid},
    ElectrumClient, ElectrumUrl, Wollet, WolletBuilder, WolletDescriptor,
};

pub const PRINCIPAL: u64 = 10_000;
pub const COLLATERAL: u64 = 200_000;
/// 20% interest on 10_000
pub const DEBT: u64 = 12_000;
/// The debt without the protocol's 10% of the interest
pub const LENDER_GETS: u64 = 11_800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Borrower,
    Lender,
}
pub use Who::*;

pub struct Party {
    pub signer: SwSigner,
    pub descriptor: WolletDescriptor,
    pub wollet: Wollet,
}

pub struct World<B: BlockchainBackend> {
    pub env: TestEnv,
    pub client: B,
    pub network: Network,
    pub principal: AssetId,
    pub collateral: AssetId,
    pub borrower: Party,
    pub lender: Party,
}

pub fn electrum() -> World<ElectrumClient> {
    let env = TestEnvBuilder::from_env().with_electrum().build();
    let url = ElectrumUrl::from_str(&env.electrum_url()).unwrap();
    let client = ElectrumClient::new(&url).unwrap();
    World::new(env, client)
}

pub fn esplora() -> World<EsploraClient> {
    let env = TestEnvBuilder::from_env().with_esplora().build();
    let client = EsploraClient::new(&env.esplora_url(), env.elementsd_network()).unwrap();
    World::new(env, client)
}

pub fn party(network: Network) -> Party {
    let signer = SwSigner::new_with_network(&generate_mnemonic(), network).unwrap();
    let descriptor = format!("ct({},elwpkh({}/*))", generate_view_key(), signer.xpub());
    let descriptor = WolletDescriptor::from_str(&descriptor).unwrap();
    let wollet = new_wollet(network, &descriptor);
    Party {
        signer,
        descriptor,
        wollet,
    }
}

fn new_wollet(network: Network, descriptor: &WolletDescriptor) -> Wollet {
    WolletBuilder::new(network, descriptor.clone())
        .build()
        .unwrap()
}

/// A session as an app would make it. The asset stands for the one that would ship with the app.
pub fn session<C: ChainSource>(network: Network, client: &C) -> LendingSession<'_, C> {
    LendingSession::builder(network, client)
        .protocol_fee_asset(AssetId::from_byte_array([1; 32]))
        .loan_duration(5, 100_000)
        .build()
        .unwrap()
}

pub fn sync<B: BlockchainBackend>(client: &mut B, wollet: &mut Wollet) {
    if let Some(update) = client.full_scan(wollet).unwrap() {
        wollet.apply_update(update).unwrap();
    }
}

impl<B: BlockchainBackend> World<B> {
    pub fn new(env: TestEnv, client: B) -> Self {
        let network = env.elementsd_network();
        let principal = env.elementsd_issueasset(10_000_000);
        let collateral = env.elementsd_issueasset(10_000_000);
        let (borrower, lender) = (party(network), party(network));
        for who in [&borrower, &lender] {
            let address = who.wollet.address(None).unwrap();
            for _ in 0..3 {
                env.elementsd_sendtoaddress(address.address(), 100_000, None);
            }
            // small coins, so that amounts need more than one
            for _ in 0..4 {
                env.elementsd_sendtoaddress(address.address(), 5_000, Some(principal));
                env.elementsd_sendtoaddress(address.address(), 150_000, Some(collateral));
            }
        }
        let mut world = Self {
            env,
            client,
            network,
            principal,
            collateral,
            borrower,
            lender,
        };
        world.mine(1);
        world
    }

    pub fn party(&self, who: Who) -> &Party {
        match who {
            Borrower => &self.borrower,
            Lender => &self.lender,
        }
    }

    pub fn height(&self) -> u32 {
        self.env.elementsd_height() as u32
    }

    pub fn mine(&mut self, blocks: u32) {
        self.env.elementsd_generate(blocks);
        let height = self.height();
        for _ in 0..200 {
            if self.client.tip().unwrap().height == height {
                sync(&mut self.client, &mut self.borrower.wollet);
                sync(&mut self.client, &mut self.lender.wollet);
                return;
            }
            sleep(Duration::from_millis(200));
        }
        panic!("the blockchain server did not catch up");
    }

    pub fn terms(&self, expiration_height: u32) -> LendingTerms {
        LendingTerms {
            principal_asset: self.principal,
            principal_amount: PRINCIPAL,
            collateral_asset: self.collateral,
            collateral_amount: COLLATERAL,
            interest_bps: 2_000,
            expiration_height,
        }
    }

    pub fn session(&self) -> LendingSession<'_, B> {
        session(self.network, &self.client)
    }

    pub fn wollet(&self, who: Who) -> &Wollet {
        &self.party(who).wollet
    }

    /// The loans of a wallet that was just restored from its descriptor.
    pub fn loans(&mut self, who: Who) -> Vec<Loan> {
        let descriptor = self.party(who).descriptor.clone();
        let mut wollet = new_wollet(self.network, &descriptor);
        sync(&mut self.client, &mut wollet);
        self.session().fetch_loans(&wollet).unwrap()
    }

    /// The only loan of a restored wallet.
    pub fn loan(&mut self, who: Who) -> Loan {
        let mut loans = self.loans(who);
        assert_eq!(loans.len(), 1, "{loans:?}");
        loans.remove(0)
    }

    pub fn sign(&self, who: Who, tx: &LendingTx) -> Transaction {
        let party = self.party(who);
        let mut pset = tx.pset().clone();
        party.signer.sign(&mut pset).unwrap();
        party.wollet.finalize(&mut pset).unwrap()
    }

    /// Sign, broadcast and confirm. Checks that the balance changed as promised.
    pub fn send(&mut self, who: Who, tx: LendingTx) -> Txid {
        let balance = |w: &Self, asset| {
            let balance = w.party(who).wollet.balance().unwrap();
            balance.get(&asset).copied().unwrap_or(0) as i64
        };
        let assets = [
            self.principal,
            self.collateral,
            *self.network.policy_asset(),
        ];
        let before = assets.map(|a| balance(self, a));

        let txid = self.client.broadcast(&self.sign(who, &tx)).unwrap();
        self.mine(1);

        for (asset, before) in assets.into_iter().zip(before) {
            let promised = tx.balance().get(&asset).copied().unwrap_or(0);
            assert_eq!(balance(self, asset) - before, promised);
        }
        txid
    }

    /// Borrower sets up and creates an offer.
    pub fn offer(&mut self, terms: &LendingTerms) -> Txid {
        if !self
            .session()
            .is_borrower_ready(self.wollet(Borrower))
            .unwrap()
        {
            let tx = self
                .session()
                .prepare_borrower(self.wollet(Borrower))
                .unwrap();
            self.send(Borrower, tx);
        }
        let tx = self
            .session()
            .create_offer(self.wollet(Borrower), terms)
            .unwrap();
        self.send(Borrower, tx)
    }

    /// Lender accepts, knowing only the txid.
    pub fn accept(&mut self, txid: Txid) -> Txid {
        let offer = self.session().fetch_offer(txid).unwrap();
        let tx = self
            .session()
            .accept_offer(self.wollet(Lender), &offer)
            .unwrap();
        self.send(Lender, tx)
    }

    pub fn claim(&mut self) {
        let loan = self.loan(Borrower);
        let tx = self
            .session()
            .claim_principal(self.wollet(Borrower), &loan)
            .unwrap();
        self.send(Borrower, tx);
    }

    pub fn repay(&mut self, amount: u64) {
        let loan = self.loan(Borrower);
        let tx = self
            .session()
            .repay_loan(self.wollet(Borrower), &loan, amount)
            .unwrap();
        self.send(Borrower, tx);
    }
}
