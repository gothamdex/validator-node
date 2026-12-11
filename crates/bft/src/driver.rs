//! The application side of one instance: answers what Malachite asks.
//!
//! What a value is, and what follows from deciding one, is the [`Logic`] of
//! the instance. Everything the instances share is here: sending and
//! taking proposals, storing decisions, serving them to nodes that catch
//! up, and keeping the pace.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_primitives::B256;
use anyhow::{Context as _, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use malachitebft_app_channel::app::consensus::{SignedConsensusMsg, VoteExtensionError};
use malachitebft_app_channel::app::engine::host::{HeightParams, SyncedValueOutcome};
use malachitebft_app_channel::app::engine::util::events::Event;
use malachitebft_app_channel::app::streaming::{StreamContent, StreamId, StreamMessage};
use malachitebft_app_channel::app::types::core::{
    Context as _, ExtendedCommitCertificate, LinearTimeouts, Round, Validity, VoteExtensionPolicy,
};
use malachitebft_app_channel::app::types::sync::RawDecidedValue;
use malachitebft_app_channel::app::types::{LocallyProposedValue, ProposedValue};
use malachitebft_app_channel::{AppMsg, NetworkMsg};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::codec::{decode_certificate, encode_certificate};
use crate::context::Ctx;
use crate::instance::Running;
use crate::store::{Decision, Decisions};
use crate::types::{Height, Operator, Parcel, Value, ValueId};

/// A value this node proposes.
#[derive(Debug, Clone)]
pub struct Proposed {
    /// What is sent to the other nodes.
    pub body: Vec<u8>,
    /// The value in full, as it is stored once decided.
    pub value: Vec<u8>,
}

/// A value another node proposed, as this node made it out.
#[derive(Debug, Clone)]
pub struct Received {
    pub value: Vec<u8>,
    /// Whether this node votes for it.
    pub valid: bool,
}

/// What one kind of instance does with values.
#[async_trait]
pub trait Logic: Send {
    /// The value to propose at `height`, within `within`. `None` when the
    /// node has nothing it may propose now: the round then passes to the
    /// next proposer.
    async fn propose(
        &mut self,
        height: u64,
        round: u32,
        within: Duration,
    ) -> anyhow::Result<Option<Proposed>>;

    /// Makes the value out of what `proposer` sent and judges it. `None`
    /// when no value can be made of it.
    async fn receive(
        &mut self,
        height: u64,
        proposer: Operator,
        body: &[u8],
    ) -> anyhow::Result<Option<Received>>;

    /// The id of a value in full; `None` when the bytes are not a value.
    fn id(&self, value: &[u8]) -> Option<B256>;

    /// What this voter attaches to its precommit for `value`.
    async fn extend(&mut self, height: u64, value: B256) -> anyhow::Result<Vec<u8>>;

    /// Whether what `voter` attached to its precommit is acceptable.
    fn extension_holds(&self, height: u64, value: B256, voter: &Operator, extension: &[u8])
    -> bool;

    /// `value` is final at `height`. `extensions` is what the voters
    /// attached to the precommits that decided it. May come again for a
    /// height already handled.
    async fn decided(
        &mut self,
        height: u64,
        value: &[u8],
        extensions: &[(Operator, Vec<u8>)],
    ) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// The least time from the start of a height to the start of the next.
    pub pace: Duration,
    pub timeouts: LinearTimeouts,
    /// The last height the state of the node already holds.
    pub applied: u64,
}

/// Parcels of later heights kept until their height starts.
const WAITING: usize = 256;
/// Decided values given to a node that catches up, in one answer.
const SERVED: u64 = 64;

struct Driver<L> {
    running: Running,
    logic: L,
    decisions: Decisions,
    options: Options,
    /// The last height the logic holds: what the state held at the start
    /// and what was handed to it again from the store.
    resumed: u64,
    height: u64,
    round: u32,
    /// Values in full by id, with their height, until the height is over.
    values: HashMap<B256, (u64, Vec<u8>)>,
    /// What was sent or received for a value, to send it again when asked.
    parcels: HashMap<B256, (u64, Parcel)>,
    /// Values known for a round that is not decided.
    seen: BTreeMap<(u64, u32), Vec<ProposedValue<Ctx>>>,
    waiting: Vec<Parcel>,
    /// When the height that runs was started, or will be.
    started: Instant,
    /// The latest height each voter was heard at.
    heard: Arc<Mutex<BTreeMap<Operator, u64>>>,
}

fn stream_of(height: u64, round: u32) -> StreamId {
    let mut bytes = Vec::with_capacity(12);
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&round.to_be_bytes());
    StreamId::new(Bytes::from(bytes))
}

impl<L: Logic> Driver<L> {
    fn params(&self) -> HeightParams<Ctx> {
        HeightParams::new(self.running.voters.clone(), self.options.timeouts, None)
            .with_vote_extension_policy(VoteExtensionPolicy::Required)
    }

    async fn publish(&self, parcel: &Parcel) -> anyhow::Result<()> {
        let stream = stream_of(parcel.height, parcel.round);
        for (sequence, content) in [
            (0, StreamContent::Data(parcel.clone())),
            (1, StreamContent::Fin),
        ] {
            self.running
                .channels
                .network
                .send(NetworkMsg::PublishProposalPart(StreamMessage::new(
                    stream.clone(),
                    sequence,
                    content,
                )))
                .await
                .map_err(|_| anyhow!("the network of the instance is gone"))?;
        }
        Ok(())
    }

    fn remember(&mut self, value: &ProposedValue<Ctx>) {
        let known = self
            .seen
            .entry((value.height.0, value.round.as_u32().unwrap_or(0)))
            .or_default();
        if !known.contains(value) {
            known.push(value.clone());
        }
    }

    /// Takes a parcel of the height that runs: checks who sent it, lets the
    /// logic make the value, and keeps it.
    async fn admit(&mut self, parcel: Parcel) -> anyhow::Result<Option<ProposedValue<Ctx>>> {
        let height = Height(parcel.height);
        let round = Round::new(parcel.round);
        let expected = self
            .running
            .ctx
            .select_proposer(&self.running.voters, height, round);
        if expected.operator != parcel.proposer {
            warn!(
                %height, round = parcel.round, from = %parcel.proposer,
                "a proposal from a node whose turn it is not; dropped"
            );
            return Ok(None);
        }
        if !self.running.checker.parcel(&parcel, &expected.key) {
            warn!(%height, round = parcel.round, "a proposal with a wrong signature; dropped");
            return Ok(None);
        }
        let Some(received) = self
            .logic
            .receive(parcel.height, parcel.proposer, &parcel.body)
            .await?
        else {
            warn!(%height, round = parcel.round, "a proposal no value can be made of; dropped");
            return Ok(None);
        };
        let Some(id) = self.logic.id(&received.value) else {
            return Ok(None);
        };
        let value = ProposedValue {
            height,
            round,
            valid_round: parcel.pol_round.map_or(Round::Nil, Round::new),
            proposer: parcel.proposer,
            value: Value(ValueId(id)),
            validity: if received.valid {
                Validity::Valid
            } else {
                Validity::Invalid
            },
        };
        self.values.insert(id, (parcel.height, received.value));
        self.parcels.insert(id, (parcel.height, parcel));
        self.remember(&value);
        Ok(Some(value))
    }

    async fn take(&mut self, parcel: Parcel) -> anyhow::Result<Option<ProposedValue<Ctx>>> {
        if parcel.height < self.height {
            return Ok(None);
        }
        if parcel.height > self.height {
            if self.waiting.len() < WAITING {
                self.waiting.push(parcel);
            }
            return Ok(None);
        }
        self.admit(parcel).await
    }

    fn enter(&mut self, height: u64) {
        if height == self.height {
            return;
        }
        self.height = height;
        self.values.retain(|_, (at, _)| *at >= height);
        self.parcels.retain(|_, (at, _)| *at >= height);
        self.seen.retain(|(at, _), _| *at >= height);
        self.waiting.retain(|parcel| parcel.height >= height);
    }

    async fn propose(
        &mut self,
        height: u64,
        round: u32,
        within: Duration,
    ) -> anyhow::Result<Option<(B256, Parcel)>> {
        let me = self.running.me;
        // A value this node already proposed in the round, as after a
        // restart, is proposed again and not replaced.
        let again = self.seen.get(&(height, round)).and_then(|known| {
            known
                .iter()
                .find(|value| value.proposer == me)
                .map(|value| value.value.0.0)
        });
        if let Some(id) = again
            && let Some((_, parcel)) = self.parcels.get(&id)
        {
            return Ok(Some((id, parcel.clone())));
        }
        let Some(keys) = self.running.keys.clone() else {
            return Ok(None);
        };
        let Some(proposed) = self.logic.propose(height, round, within).await? else {
            return Ok(None);
        };
        let id = self
            .logic
            .id(&proposed.value)
            .context("the value this node proposes has no id")?;
        let mut parcel = Parcel {
            height,
            round,
            pol_round: None,
            proposer: me,
            body: proposed.body,
            signature: [0; 64],
        };
        keys.seal(&mut parcel);
        self.values.insert(id, (height, proposed.value));
        self.parcels.insert(id, (height, parcel.clone()));
        self.remember(&ProposedValue {
            height: Height(height),
            round: Round::new(round),
            valid_round: Round::Nil,
            proposer: me,
            value: Value(ValueId(id)),
            validity: Validity::Valid,
        });
        Ok(Some((id, parcel)))
    }

    async fn handle(&mut self, msg: AppMsg<Ctx>) -> anyhow::Result<()> {
        match msg {
            AppMsg::ConsensusReady { reply } => {
                let start = self.resumed.saturating_add(1);
                self.enter(start);
                self.started = Instant::now();
                info!(instance = %self.running.instance.name(), height = start, "consensus starts");
                let _ = reply.send((Height(start), self.params()));
            }
            AppMsg::StartedRound {
                height,
                round,
                proposer,
                role,
                reply_value,
            } => {
                self.enter(height.0);
                self.round = round.as_u32().unwrap_or(0);
                debug!(
                    instance = %self.running.instance.name(),
                    %height, round = self.round, %proposer, ?role, "round started"
                );
                // What came before its height did.
                let (now, later): (Vec<Parcel>, Vec<Parcel>) = std::mem::take(&mut self.waiting)
                    .into_iter()
                    .partition(|parcel| parcel.height == height.0);
                self.waiting = later;
                for parcel in now {
                    self.admit(parcel).await?;
                }
                let known = self
                    .seen
                    .get(&(height.0, self.round))
                    .cloned()
                    .unwrap_or_default();
                let _ = reply_value.send(known);
            }
            AppMsg::GetValue {
                height,
                round,
                timeout,
                reply,
            } => {
                let turn = round.as_u32().unwrap_or(0);
                match self.propose(height.0, turn, timeout).await? {
                    Some((id, parcel)) => {
                        let value = LocallyProposedValue::new(height, round, Value(ValueId(id)));
                        if reply.send(value).is_ok() {
                            self.publish(&parcel).await?;
                        }
                    }
                    // Without an answer the round runs out and the next
                    // proposer has its turn.
                    None => debug!(%height, round = turn, "nothing to propose"),
                }
            }
            AppMsg::ReceivedProposalPart { part, reply, .. } => {
                let value = match part.content {
                    StreamContent::Data(parcel) => self.take(parcel).await?,
                    StreamContent::Fin => None,
                };
                let _ = reply.send(value);
            }
            AppMsg::ExtendVote {
                height,
                value_id,
                reply,
                ..
            } => {
                let extension = self.logic.extend(height.0, value_id.0).await?;
                let _ = reply.send(Some(Bytes::from(extension)));
            }
            AppMsg::VerifyVoteExtensions {
                height,
                value_id,
                extensions,
                reply,
                ..
            } => {
                let verdicts = extensions
                    .iter()
                    .map(|(voter, extension)| {
                        let holds = self
                            .logic
                            .extension_holds(height.0, value_id.0, voter, extension);
                        let verdict = if holds {
                            Ok(())
                        } else {
                            Err(VoteExtensionError::InvalidVoteExtension)
                        };
                        (*voter, verdict)
                    })
                    .collect();
                let _ = reply.send(verdicts);
            }
            AppMsg::RestreamProposal {
                height, value_id, ..
            } => match self.parcels.get(&value_id.0) {
                Some((_, parcel)) => {
                    let parcel = parcel.clone();
                    self.publish(&parcel).await?;
                }
                None => {
                    debug!(%height, value = %value_id, "asked to send a proposal this node does not hold")
                }
            },
            AppMsg::Decided {
                certificate,
                extensions,
                reply,
            } => {
                let height = certificate.height.0;
                let id = certificate.value_id.0;
                let value = self
                    .values
                    .get(&id)
                    .map(|(_, value)| value.clone())
                    .with_context(|| {
                        format!("height {height} decided a value this node does not hold")
                    })?;
                let attached: Vec<(Operator, Vec<u8>)> = extensions
                    .extensions
                    .iter()
                    .map(|(voter, extension)| (*voter, extension.message.to_vec()))
                    .collect();
                let certificate = ExtendedCommitCertificate::from_commit_certificate_and_extensions(
                    certificate,
                    extensions,
                );
                // On disk before anything is done with it: after a stop
                // between the two, the start reads it back and goes on.
                self.decisions.put(
                    height,
                    &Decision {
                        id: id.0,
                        value: value.clone(),
                        certificate: encode_certificate(&certificate)
                            .map_err(|error| anyhow!("encoding a certificate: {error}"))?,
                    },
                )?;
                self.logic.decided(height, &value, &attached).await?;
                self.resumed = self.resumed.max(height);
                let _ = reply.send(());
            }
            AppMsg::Finalized {
                certificate, reply, ..
            } => {
                // Every node keeps the pace from its own clock: the next
                // height starts once the pace has passed since this one
                // started, or at once when more voters than can be faulty
                // are already past it (decision 0003, point 4).
                let done = certificate.height.0;
                let due = (self.started + self.options.pace).max(Instant::now());
                self.started = due;
                let params = self.params();
                let heard = Arc::clone(&self.heard);
                let faulty = self.running.voters.faulty();
                tokio::spawn(async move {
                    loop {
                        if Instant::now() >= due {
                            break;
                        }
                        let ahead = heard.lock().map_or(0, |heard| {
                            heard.values().filter(|height| **height > done).count()
                        });
                        if ahead > faulty {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let _ = reply.send(params);
                });
            }
            AppMsg::GetHistoryMinHeight { reply } => {
                let first = self.decisions.first()?.unwrap_or(0);
                let _ = reply.send(Height(first));
            }
            AppMsg::GetDecidedValues { range, reply } => {
                let from = range.start().0;
                let to = range.end().0.min(from.saturating_add(SERVED));
                let mut values = Vec::new();
                for height in from..=to {
                    let Some(decision) = self.decisions.get(height)? else {
                        break;
                    };
                    let certificate = decode_certificate(&decision.certificate)
                        .map_err(|error| anyhow!("a stored certificate: {error}"))?;
                    values.push(RawDecidedValue::new(
                        Bytes::from(decision.value),
                        certificate,
                    ));
                }
                let _ = reply.send(values);
            }
            AppMsg::ProcessSyncedValue {
                height,
                round,
                proposer,
                value_bytes,
                certificate_value_id,
                reply,
            } => {
                // The votes that come with the value are checked by
                // Malachite; here only that the value is the one they are for.
                let outcome = match self.logic.id(&value_bytes) {
                    Some(id) if id == certificate_value_id.0 => {
                        self.values.insert(id, (height.0, value_bytes.to_vec()));
                        SyncedValueOutcome::Verdict(ProposedValue {
                            height,
                            round,
                            valid_round: Round::Nil,
                            proposer,
                            value: Value(ValueId(id)),
                            validity: Validity::Valid,
                        })
                    }
                    _ => {
                        warn!(%height, "a peer sent a value that is not the decided one");
                        SyncedValueOutcome::PeerFault
                    }
                };
                let _ = reply.send(outcome);
            }
        }
        Ok(())
    }
}

/// Runs the application of an instance until Malachite stops or a step
/// cannot be taken. An error means the node cannot go on in this instance.
pub async fn run<L: Logic>(
    running: Running,
    logic: L,
    decisions: Decisions,
    options: Options,
) -> anyhow::Result<()> {
    let heard = Arc::new(Mutex::new(BTreeMap::new()));
    let mut events = running.channels.events.subscribe();
    let listener = Arc::clone(&heard);
    tokio::spawn(async move {
        loop {
            let (voter, height) = match events.recv().await {
                Ok(Event::Received(SignedConsensusMsg::Vote(vote))) => {
                    (vote.message.voter, vote.message.height.0)
                }
                Ok(Event::Received(SignedConsensusMsg::Proposal(proposal))) => {
                    (proposal.message.proposer, proposal.message.height.0)
                }
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            if let Ok(mut heard) = listener.lock() {
                let latest: &mut u64 = heard.entry(voter).or_default();
                *latest = (*latest).max(height);
            }
        }
    });

    let name = running.instance.name();
    let mut logic = logic;
    // Decisions stored and not yet in the state, as after a stop between
    // the two: handed to the logic again, in order, before anything new.
    let last = decisions.last()?.unwrap_or(0);
    let mut resumed = options.applied;
    for height in options.applied.saturating_add(1)..=last {
        let Some(decision) = decisions.get(height)? else {
            // A gap: the heights from here on are fetched from the others.
            warn!(instance = %name, height, "a decision is missing from the store");
            break;
        };
        let certificate = decode_certificate(&decision.certificate)
            .map_err(|error| anyhow!("a stored certificate: {error}"))?;
        let attached: Vec<(Operator, Vec<u8>)> = certificate
            .commit_signatures
            .iter()
            .filter_map(|signed| {
                let extension = signed.extension.as_ref()?;
                Some((signed.address, extension.message.to_vec()))
            })
            .collect();
        logic.decided(height, &decision.value, &attached).await?;
        resumed = height;
    }
    let mut driver = Driver {
        running,
        logic,
        decisions,
        options,
        resumed,
        height: 0,
        round: 0,
        values: HashMap::new(),
        parcels: HashMap::new(),
        seen: BTreeMap::new(),
        waiting: Vec::new(),
        started: Instant::now(),
        heard,
    };
    while let Some(msg) = driver.running.channels.consensus.recv().await {
        if let Err(error) = driver.handle(msg).await {
            error!(instance = %name, error = %format!("{error:#}"), "the instance stops");
            return Err(error);
        }
    }
    Err(anyhow!("the consensus of the {name} stopped"))
}
