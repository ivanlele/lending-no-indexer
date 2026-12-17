//! Reads real loans on Liquid testnet from a public Esplora server. Nothing is sent.
//!
//! The txids were not created by this crate. Pass others as arguments to look at those.
use std::str::FromStr;

use lending_no_indexer::*;
use lwk_signer::SwSigner;
use lwk_test_util::{generate_mnemonic, generate_view_key};
use lwk_wollet::{
    blocking::EsploraClient,
    elements::{AssetId, Txid},
    Network, WolletBuilder, WolletDescriptor,
};

const SERVER: &str = "https://blockstream.info/liquidtestnet/api";
/// The protocol fee asset of these offers. An app would ship with it.
const PROTOCOL_FEE_ASSET: &str = "38fca2d939696061a8f76d4e6b5eecd54e3b4221c846f24a6b279e79952850a5";
const OFFERS: [&str; 6] = [
    "97900d407936a4a6646fed7da911b2274808357c85c122d92aca6d9855231e60",
    "b5f4bbcc1a09513a6f8ed1e27e43777892486d4d4f06e5f9ff7d601e7234800a",
    "162db2251a6867646c95aa9ea34ac28952897c30a0b1e44d44e8f687e5832155",
    "ef1ef2353d6d0e9f06b2ea3abd032820de681e44c35c997e83c44fb8026ddfa3",
    "f58186d0080710bfd960d090aeca96cb4fb7b54b905694651d50c4dd59ea532e",
    "72e00badd372d7097c681b31821d07fbc79705b60744c72abe359ac07565c4a3",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let network = Network::TestnetLiquid;
    let client = EsploraClient::new(SERVER, network)?;
    // Looking at someone else's loan needs no wallet, so a new empty one will do
    let signer = SwSigner::new_with_network(&generate_mnemonic(), network)?;
    let descriptor = format!("ct({},elwpkh({}/*))", generate_view_key(), signer.xpub());
    let wollet = WolletBuilder::new(network, WolletDescriptor::from_str(&descriptor)?).build()?;
    let config = Config::new(AssetId::from_str(PROTOCOL_FEE_ASSET)?);
    let session = Session::new(&wollet, &client, config);

    let mut txids: Vec<String> = std::env::args().skip(1).collect();
    if txids.is_empty() {
        txids = OFFERS.map(String::from).to_vec();
    }
    for txid in txids {
        match session.load_offer(Txid::from_str(&txid)?) {
            Ok(offer) => {
                let (stage, debt) = session.look_up(&offer)?;
                let t = offer.terms();
                let owes = match stage {
                    Stage::Active => format!(", {debt} still owed"),
                    _ => String::new(),
                };
                println!(
                    "{}..  lends {:>5}, {:>3}% interest, {:>6} collateral, expires {}: {stage:?}{owes}",
                    &txid[..10],
                    t.principal,
                    t.interest_bps / 100,
                    t.collateral,
                    t.expiry
                );
            }
            Err(e) => println!("{}..  refused: {e}", &txid[..10]),
        }
    }
    Ok(())
}
