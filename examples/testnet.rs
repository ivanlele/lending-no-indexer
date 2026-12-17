//! Reads real loans on Liquid testnet from a public Esplora server. Nothing is sent.
//!
//! Other people made these loans, with other software. Pass txids as arguments to look at others.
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
const OFFERS: [&str; 15] = [
    "c884f548bc295ea9e8ae3992c3f8414d569a9883c136237acae1943645a3027a",
    "2405bc16347791b1ce0dbad9a0606ddca27f2bfc9bc8977cf3e417b1c31bb96a",
    "e3f8be0b5e5fe028322fcce10dfb69d50dac8da051a117389f33bec485e4ba51",
    "f87df00bf7fa950be25ee0cb2d1a258def3d43a441cf287408b443c772f659c0",
    "41e088431e7b89954980338cbce598fb5d60f0f13ca3c4141d0caace6bab2d8a",
    "9ae09ecf23943f9c1312923eaec78bbdb73e5f8822032f1ff2da4d2977997b38",
    "34d203a3a5e25b9fa2f7e5b1822e7caa2cc3264b901b3aa66751fa7502545c60",
    "d26ca8637d0be7cfbf26bcbe6d309b80833e5e1aeaa35c320de4289192c6f82a",
    "0bb8ad931e7ef2c3bc911b642279729ec19b6577cb19facf6f684f2128362c2d",
    "4e9b867475fde11c4b3a93a72ddc82394b374813365ca8505e62b5e56499ba7f",
    "32b1faad70447ae8e14e596706f3f757bdd94b3c2cdb8f32b70fd7fe3be5e2c4",
    "cc2384861a9df266887f3b4f4e2179bc596015b4302772434bb09d1aec2d3eae",
    "af4ac8cdf4c54126f014da5b02d921c2eec19c712b89774845558b77b97aa30a",
    "da616a2397d5dadc861d2606243f7758f2ff0bb8384732d44576d5f0cb22119f",
    "652c9fae525318479237504d859661565a7a1f735edb54515e836bf832bff69e",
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
                    "{}..  lends {:>5}, {:>2}% interest, {} collateral, expires {}: {stage:?}{owes}",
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
