//! Reference prices from Pyth (plan, M1-NODE-02).
//!
//! A price update is taken only if it proves itself: the Wormhole guardians
//! signed a Merkle root (enough of the configured guardian set, in order,
//! each once), the message came from the configured Pyth emitter, and the
//! price is under that root. The Merkle check is the Pyth SDK's. A price
//! older than the configured age is not used.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_primitives::{B256, Signature, U256, hex, keccak256};
use anyhow::{Context, bail, ensure};
use byteorder::BE;
use gothamdex_engine::market::Prices;
use gothamdex_types::batch::MarketId;
use pythnet_sdk::accumulators::merkle::MerkleRoot;
use pythnet_sdk::hashers::keccak256_160::Keccak160;
use pythnet_sdk::messages::{Message, PriceFeedMessage};
use pythnet_sdk::wire::from_slice;
use pythnet_sdk::wire::v1::{AccumulatorUpdateData, Proof, WormholeMessage, WormholePayload};
use serde::Deserialize;
use tracing::warn;

use gothamdex_verifier::genesis::{Feed, Oracle};

#[derive(Debug, Clone, Copy)]
struct Quote {
    /// In ticks of the market.
    price: u64,
    /// Unix seconds.
    publish_time: u64,
}

/// The latest verified price of each market.
#[derive(Debug, Clone, Default)]
pub struct PriceBoard(Arc<Mutex<BTreeMap<MarketId, Quote>>>);

impl PriceBoard {
    /// Prices published no more than `max_age` seconds before `now`.
    pub fn fresh(&self, now: u64, max_age: u64) -> Prices {
        let Ok(quotes) = self.0.lock() else {
            return Prices::new();
        };
        quotes
            .iter()
            .filter(|(_, quote)| now.saturating_sub(quote.publish_time) <= max_age)
            .map(|(market, quote)| (*market, quote.price))
            .collect()
    }

    fn set(&self, market: MarketId, quote: Quote) {
        if let Ok(mut quotes) = self.0.lock() {
            // Never replace a price by an older one.
            let newer = quotes
                .get(&market)
                .is_none_or(|old| quote.publish_time >= old.publish_time);
            if newer {
                quotes.insert(market, quote);
            }
        }
    }
}

/// A Pyth price as ticks of a market: `price × 10^exponent` USD, with one
/// tick worth `10^tick_exponent` USD, rounded down. `None` for a price that
/// is not positive or does not fit.
pub fn to_ticks(price: i64, exponent: i32, tick_exponent: i32) -> Option<u64> {
    let price = u128::try_from(price).ok().filter(|price| *price > 0)?;
    let shift = exponent.checked_sub(tick_exponent)?;
    let scale = 10_u128.checked_pow(shift.unsigned_abs())?;
    let ticks = if shift >= 0 {
        price.checked_mul(scale)?
    } else {
        price / scale
    };
    u64::try_from(ticks).ok().filter(|ticks| *ticks > 0)
}

const SIGNATURE_LEN: usize = 66;
const BODY_HEADER_LEN: usize = 51;

/// Checks the guardian signatures of a Wormhole message (VAA, version 1)
/// and returns its payload.
fn verified_payload<'a>(vaa: &'a [u8], oracle: &Oracle) -> anyhow::Result<&'a [u8]> {
    ensure!(vaa.first() == Some(&1), "not a version 1 Wormhole message");
    let set = vaa.get(1..5).context("short Wormhole message")?;
    ensure!(
        u32::from_be_bytes(set.try_into()?) == oracle.guardian_set_index,
        "signed by another guardian set"
    );
    let count = usize::from(*vaa.get(5).context("short Wormhole message")?);
    let body_start = 6 + count * SIGNATURE_LEN;
    let signatures = vaa.get(6..body_start).context("short Wormhole message")?;
    let body = vaa.get(body_start..).context("short Wormhole message")?;
    ensure!(body.len() >= BODY_HEADER_LEN, "short Wormhole message body");

    let digest = keccak256(keccak256(body));
    let quorum = oracle.guardians.len() * 2 / 3 + 1;
    ensure!(count >= quorum, "{count} signatures, {quorum} needed");
    let mut previous: Option<usize> = None;
    for signature in signatures.as_chunks::<SIGNATURE_LEN>().0 {
        let index = usize::from(signature[0]);
        // Ascending guardian indices: no guardian counts twice.
        ensure!(
            previous.is_none_or(|p| index > p),
            "guardian signatures out of order"
        );
        previous = Some(index);
        let guardian = oracle
            .guardians
            .get(index)
            .context("unknown guardian index")?;
        let r = U256::from_be_slice(&signature[1..33]);
        let s = U256::from_be_slice(&signature[33..65]);
        let parity = match signature[65] {
            0 => false,
            1 => true,
            _ => bail!("malformed guardian signature"),
        };
        let signer = Signature::new(r, s, parity)
            .recover_address_from_prehash(&digest)
            .context("guardian signature does not recover")?;
        ensure!(signer == *guardian, "signature is not by guardian {index}");
    }

    let chain = u16::from_be_bytes(body[8..10].try_into()?);
    let emitter = B256::from_slice(&body[10..42]);
    ensure!(
        chain == oracle.emitter_chain && emitter == oracle.emitter_address,
        "not from the Pyth emitter"
    );
    Ok(&body[BODY_HEADER_LEN..])
}

/// Checks one update from the price service and returns the prices it proves.
pub fn verify_update(bytes: &[u8], oracle: &Oracle) -> anyhow::Result<Vec<PriceFeedMessage>> {
    let update = AccumulatorUpdateData::try_from_slice(bytes)
        .map_err(|error| anyhow::anyhow!("malformed price update: {error:?}"))?;
    let Proof::WormholeMerkle { vaa, updates } = update.proof;
    let vaa: Vec<u8> = vaa.into();
    let payload = verified_payload(&vaa, oracle)?;
    let message = WormholeMessage::try_from_bytes(payload)
        .map_err(|error| anyhow::anyhow!("malformed Pyth message: {error:?}"))?;
    let WormholePayload::Merkle(merkle) = message.payload;
    let root: MerkleRoot<Keccak160> = MerkleRoot::new(merkle.root);

    let mut prices = Vec::new();
    for update in updates {
        let item: Vec<u8> = update.message.into();
        ensure!(
            root.check(update.proof, &item),
            "price is not under the signed root"
        );
        let message = from_slice::<BE, Message>(&item)
            .map_err(|error| anyhow::anyhow!("malformed price message: {error:?}"))?;
        if let Message::PriceFeedMessage(price) = message {
            prices.push(price);
        }
    }
    Ok(prices)
}

#[derive(Deserialize)]
struct Latest {
    binary: Binary,
}

#[derive(Deserialize)]
struct Binary {
    data: Vec<String>,
}

async fn poll(
    client: &reqwest::Client,
    oracle: &Oracle,
    feeds: &[(MarketId, Feed)],
    board: &PriceBoard,
) -> anyhow::Result<()> {
    let mut query: Vec<(&str, String)> = feeds
        .iter()
        .map(|(_, feed)| ("ids[]", feed.id.to_string()))
        .collect();
    query.push(("encoding", "hex".into()));
    query.push(("parsed", "false".into()));
    let url = format!(
        "{}/v2/updates/price/latest",
        oracle.hermes.trim_end_matches('/')
    );
    let latest: Latest = client
        .get(url)
        .query(&query)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    for data in latest.binary.data {
        let bytes = hex::decode(data).context("price update is not hex")?;
        for price in verify_update(&bytes, oracle)? {
            for (market, feed) in feeds.iter().filter(|(_, feed)| feed.id.0 == price.feed_id) {
                let ticks = to_ticks(price.price, price.exponent, feed.tick_exponent);
                let time = u64::try_from(price.publish_time).ok();
                if let (Some(price), Some(publish_time)) = (ticks, time) {
                    board.set(
                        *market,
                        Quote {
                            price,
                            publish_time,
                        },
                    );
                }
            }
        }
    }
    Ok(())
}

/// Keeps the board up to date for as long as the node runs. A failed poll is
/// logged and tried again; the prices on the board simply grow old, and old
/// prices are not used.
pub async fn follow(oracle: Oracle, feeds: Vec<(MarketId, Feed)>, board: PriceBoard) {
    if feeds.is_empty() {
        return;
    }
    let client = reqwest::Client::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(oracle.poll_ms.max(100)));
    loop {
        ticker.tick().await;
        if let Err(error) = poll(&client, &oracle, &feeds, &board).await {
            warn!(%error, "price update refused");
        }
    }
}
