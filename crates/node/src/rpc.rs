//! Temporary HTTP interface of a one-node network (plan, M1-NODE-03): send
//! a signed message, read a book, an account and the state of the node. The
//! access node replaces it.
//!
//! Integers that may not fit a JSON number (prices, quantities, amounts,
//! nonces) are decimal strings in answers and may be strings or numbers in
//! requests.

use std::sync::mpsc::Sender;

use alloy_primitives::{Address, B256, Bytes, keccak256};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use gothamdex_engine::merkle;
use gothamdex_types::auth::SignedAction;
use gothamdex_wire::{SignedBody, u128_field};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tower_http::cors::CorsLayer;

use crate::cluster::{ASKED_AT_ONCE, Shared};
use crate::runner::{Command, Receipt};

#[derive(Clone)]
pub struct Api {
    pub commands: Sender<Command>,
    /// Whether the development endpoints are on.
    pub dev: bool,
    /// What the network is: chain, contracts, tokens and markets. Fixed
    /// while the node runs.
    pub info: std::sync::Arc<Value>,
    /// Committee node: what the validators ask each other for.
    pub cluster: Option<std::sync::Arc<Shared>>,
}

type Failure = (StatusCode, Json<Value>);

fn failure(status: StatusCode, message: &str) -> Failure {
    (status, Json(json!({ "error": message })))
}

/// Sends a command to the thread that owns the state and waits for its answer.
async fn ask<T>(api: &Api, make: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T, Failure> {
    let (reply, answer) = oneshot::channel();
    api.commands
        .send(make(reply))
        .map_err(|_| failure(StatusCode::SERVICE_UNAVAILABLE, "the node is stopping"))?;
    answer
        .await
        .map_err(|_| failure(StatusCode::SERVICE_UNAVAILABLE, "the node is stopping"))
}

async fn submit(
    State(api): State<Api>,
    Json(body): Json<SignedBody>,
) -> Result<Json<Value>, Failure> {
    let signed = SignedAction::try_from(body)
        .map_err(|error| failure(StatusCode::BAD_REQUEST, &error.to_string()))?;
    queue(&api, signed).await
}

/// The same as `submit` for a message in the engine's own encoding (borsh):
/// what an access node forwards.
async fn submit_raw(
    State(api): State<Api>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Failure> {
    let signed: SignedAction = borsh::from_slice(&body)
        .map_err(|_| failure(StatusCode::BAD_REQUEST, "not a signed message"))?;
    queue(&api, signed).await
}

async fn queue(api: &Api, signed: SignedAction) -> Result<Json<Value>, Failure> {
    match ask(api, |reply| Command::Submit(Box::new(signed), reply)).await? {
        Some(id) => Ok(Json(json!({ "id": id }))),
        None => Err(failure(StatusCode::TOO_MANY_REQUESTS, "the queue is full")),
    }
}

async fn receipt(State(api): State<Api>, Path(id): Path<B256>) -> Result<Json<Value>, Failure> {
    match ask(&api, |reply| Command::Receipt(id, reply)).await? {
        Some(Receipt::Queued) => Ok(Json(json!({ "status": "queued" }))),
        Some(Receipt::Accepted { step }) => Ok(Json(json!({ "status": "accepted", "step": step }))),
        Some(Receipt::Rejected { step, reason }) => Ok(Json(
            json!({ "status": "rejected", "step": step, "reason": reason }),
        )),
        None => Err(failure(StatusCode::NOT_FOUND, "unknown message")),
    }
}

#[derive(Deserialize)]
struct Depth {
    depth: Option<usize>,
}

async fn book(
    State(api): State<Api>,
    Path(market): Path<u32>,
    Query(query): Query<Depth>,
) -> Result<Json<Value>, Failure> {
    let depth = query.depth.unwrap_or(20).min(200);
    let Some(view) = ask(&api, |reply| Command::Book(market, depth, reply)).await? else {
        return Err(failure(StatusCode::NOT_FOUND, "unknown market"));
    };
    let levels = |side: &[(u64, u128)]| -> Vec<Value> {
        side.iter()
            .map(|(price, qty)| json!([price.to_string(), qty.to_string()]))
            .collect()
    };
    let trades: Vec<Value> = view
        .trades
        .iter()
        .map(|(time_ms, trade)| {
            json!({
                "timeMs": time_ms,
                "price": trade.price.to_string(),
                "volume": trade.volume.to_string(),
            })
        })
        .collect();
    Ok(Json(json!({
        "market": market,
        "bids": levels(&view.bids),
        "asks": levels(&view.asks),
        "trades": trades,
    })))
}

async fn account(
    State(api): State<Api>,
    Path(address): Path<Address>,
) -> Result<Json<Value>, Failure> {
    let Some(account) = ask(&api, |reply| Command::Account(address, reply)).await? else {
        return Err(failure(
            StatusCode::NOT_FOUND,
            "the account never deposited",
        ));
    };
    let balances: Vec<Value> = account
        .balances
        .iter()
        .map(|(token, amount)| json!({ "token": token, "amount": amount.to_string() }))
        .collect();
    let positions: Vec<Value> = account
        .positions
        .iter()
        .map(|p| json!({ "market": p.market, "size": p.size.to_string(), "cost": p.cost.to_string() }))
        .collect();
    let orders: Vec<Value> = account
        .orders
        .iter()
        .map(|o| {
            json!({
                "market": o.market,
                "nonce": o.nonce.to_string(),
                "isBuy": o.is_buy,
                "price": o.price.to_string(),
                "qty": o.qty.to_string(),
                "flags": o.flags,
                "deadline": o.deadline.to_string(),
            })
        })
        .collect();
    let stops: Vec<Value> = account
        .triggers
        .iter()
        .map(|t| {
            json!({
                "market": t.market,
                "nonce": t.nonce.to_string(),
                "isBuy": t.is_buy,
                "triggerPrice": t.trigger_price.to_string(),
                "triggerAbove": t.above,
                "price": t.price.to_string(),
                "qty": t.qty.to_string(),
                "flags": t.flags,
                "deadline": t.deadline.to_string(),
            })
        })
        .collect();
    Ok(Json(json!({
        "address": account.address,
        "cancelEpoch": account.cancel_epoch,
        "balances": balances,
        "positions": positions,
        "orders": orders,
        "stops": stops,
        "lpShares": account.lp_shares.to_string(),
        "lpSharesLeaving": account.lp_locked.to_string(),
    })))
}

async fn info(State(api): State<Api>) -> Json<Value> {
    Json(api.info.as_ref().clone())
}

async fn status(State(api): State<Api>) -> Result<Json<Value>, Failure> {
    let status = ask(&api, Command::Status).await?;
    Ok(Json(json!({
        "step": status.step,
        "timeMs": status.time_ms,
        "stateRoot": status.state_root,
        "queued": status.queued,
        "accounts": status.accounts,
    })))
}

/// A sealed batch: its header and certificate, and each withdrawal it
/// grants with the proof `Vault.withdraw` takes once the batch is final.
async fn batch(State(api): State<Api>, Path(id): Path<u64>) -> Result<Json<Value>, Failure> {
    let record = ask(&api, |reply| Command::Batch(id, reply))
        .await?
        .ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such batch"))?;
    let withdrawals: Vec<Value> = record
        .withdrawals
        .iter()
        .enumerate()
        .map(|(place, w)| {
            json!({
                "index": w.index,
                "account": w.account,
                "to": w.to,
                "token": w.token,
                "amount": w.amount.to_string(),
                "proof": merkle::withdrawal_proof(&record.withdrawals, place).unwrap_or_default(),
            })
        })
        .collect();
    Ok(Json(json!({
        "id": record.id,
        "header": Bytes::from(record.header.clone()),
        "headerHash": keccak256(&record.header),
        "firstStep": record.first_step,
        "lastStep": record.last_step,
        "signers": Bytes::from(record.bitmap.clone()),
        "signature": Bytes::from(record.signature.clone()),
        "withdrawals": withdrawals,
    })))
}

/// The logged input of a step: with the inputs of all its steps a batch
/// can be executed again by anyone.
async fn step_input(State(api): State<Api>, Path(step): Path<u64>) -> Result<Json<Value>, Failure> {
    let input = ask(&api, |reply| Command::Input(step, reply))
        .await?
        .ok_or_else(|| failure(StatusCode::NOT_FOUND, "no such step"))?;
    Ok(Json(json!({ "step": step, "input": Bytes::from(input) })))
}

#[derive(Deserialize, Serialize)]
struct DevDeposit {
    account: Address,
    token: Address,
    #[serde(deserialize_with = "u128_field")]
    amount: u128,
}

async fn dev_deposit(
    State(api): State<Api>,
    Json(body): Json<DevDeposit>,
) -> Result<Json<Value>, Failure> {
    if !api.dev {
        return Err(failure(StatusCode::NOT_FOUND, "not a development network"));
    }
    api.commands
        .send(Command::DevDeposit {
            account: body.account,
            token: body.token,
            amount: body.amount,
        })
        .map_err(|_| failure(StatusCode::SERVICE_UNAVAILABLE, "the node is stopping"))?;
    Ok(Json(json!({ "queued": true })))
}

/// Between validators: the messages this node holds of those asked for by
/// id, in the engine's encoding. A voter asks for what a proposal names and
/// it lacks; what it gets it checks against the id.
async fn held_actions(
    State(api): State<Api>,
    body: axum::body::Bytes,
) -> Result<axum::body::Bytes, Failure> {
    let Some(cluster) = &api.cluster else {
        return Err(failure(StatusCode::NOT_FOUND, "not a committee node"));
    };
    let ids: Vec<B256> = borsh::from_slice(&body)
        .map_err(|_| failure(StatusCode::BAD_REQUEST, "not a list of ids"))?;
    if ids.len() > ASKED_AT_ONCE {
        return Err(failure(StatusCode::BAD_REQUEST, "too many ids"));
    }
    let held: Vec<SignedAction> = {
        let pool = cluster.pool();
        ids.iter().filter_map(|id| pool.get(id).cloned()).collect()
    };
    borsh::to_vec(&held)
        .map(axum::body::Bytes::from)
        .map_err(|_| failure(StatusCode::INTERNAL_SERVER_ERROR, "encoding failed"))
}

/// Between validators: messages another validator took from outside. They
/// wait here like the node's own and are not sent on.
async fn relayed(State(api): State<Api>, body: axum::body::Bytes) -> Result<StatusCode, Failure> {
    if api.cluster.is_none() {
        return Err(failure(StatusCode::NOT_FOUND, "not a committee node"));
    }
    let actions: Vec<SignedAction> = borsh::from_slice(&body)
        .map_err(|_| failure(StatusCode::BAD_REQUEST, "not a list of signed messages"))?;
    if actions.len() > ASKED_AT_ONCE {
        return Err(failure(StatusCode::BAD_REQUEST, "too many messages"));
    }
    api.commands
        .send(Command::Relayed(actions))
        .map_err(|_| failure(StatusCode::SERVICE_UNAVAILABLE, "the node is stopping"))?;
    Ok(StatusCode::ACCEPTED)
}

pub fn router(api: Api) -> Router {
    Router::new()
        .route("/v1/actions", post(submit))
        .route("/v1/actions/raw", post(submit_raw))
        .route("/v1/actions/{id}", get(receipt))
        .route("/v1/markets/{market}/book", get(book))
        .route("/v1/accounts/{address}", get(account))
        .route("/v1/info", get(info))
        .route("/v1/status", get(status))
        .route("/v1/batches/{id}", get(batch))
        .route("/v1/steps/{step}/input", get(step_input))
        .route("/v1/dev/deposit", post(dev_deposit))
        .route("/internal/actions", post(held_actions))
        .route("/internal/relay", post(relayed))
        .layer(CorsLayer::permissive())
        .with_state(api)
}
