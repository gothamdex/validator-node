//! Replays one batch and compares the result with the header L1 holds.
//!
//! The data of a batch is the input of each of its steps. Nothing says a
//! source served the inputs the committee signed for, except that applying
//! them gives the header on L1: the header commits to every input and to
//! what the engine decided for every message (`dataRoot`), and to the state
//! after (`stateRoot`). So a header that differs means one of two things,
//! which this code cannot tell apart: the committee signed a wrong batch,
//! or the source served other data. It can tell one case for sure, because
//! L1 itself judges it: a message the committee took though its signature
//! does not hold (`FraudProofs.proveBadSignature`).

use alloy_primitives::B256;
use anyhow::{Context, bail, ensure};
use gothamdex_engine::evidence::{self, MessageLeaf};
use gothamdex_engine::settlement::{Reject, Verdict};
use gothamdex_types::header::BatchHeader;

use crate::core::{Core, Input, StepEvidence};

/// A message the engine refused because of its signature.
#[derive(Debug, Clone)]
pub struct Unsigned {
    /// Its place among the leaves of its step.
    pub place: usize,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ReplayedStep {
    pub evidence: StepEvidence,
    pub unsigned: Vec<Unsigned>,
}

/// What the engine gives for the data of a batch.
#[derive(Debug, Clone)]
pub struct Replayed {
    pub header: BatchHeader,
    pub steps: Vec<ReplayedStep>,
}

/// Checks that the inputs can be the steps of the next batch, before any
/// of them is applied: they follow the state step by step, and only the
/// last one ends a batch. An error here leaves the state as it was.
pub fn check_form(core: &Core, inputs: &[Input]) -> anyhow::Result<()> {
    ensure!(!inputs.is_empty(), "a batch has at least one step");
    let mut step = core.step();
    for (place, input) in inputs.iter().enumerate() {
        step = step.checked_add(1).context("step number overflow")?;
        ensure!(
            input.step == step,
            "the data holds step {} where step {step} belongs",
            input.step
        );
        let last = place.checked_add(1) == Some(inputs.len());
        ensure!(
            input.seal.is_some() == last,
            "the data ends a batch at step {}, not at the last step",
            input.step
        );
    }
    Ok(())
}

/// Applies the steps of a batch to the state. An error after the first
/// step was applied leaves the state part of the way through the batch.
pub fn replay(core: &mut Core, inputs: &[Input]) -> anyhow::Result<Replayed> {
    check_form(core, inputs)?;
    let mut steps = Vec::with_capacity(inputs.len());
    for input in inputs {
        let output = core
            .run(input)
            .with_context(|| format!("applying step {}", input.step))?;
        let mut unsigned = Vec::new();
        let mut place = 0usize;
        for (batch, verdicts) in input.batches.iter().zip(&output.verdicts) {
            for (signed, verdict) in batch.actions.iter().zip(verdicts) {
                if matches!(verdict, Verdict::Rejected(Reject::Signature(_))) {
                    unsigned.push(Unsigned {
                        place,
                        signature: signed.signature.to_vec(),
                    });
                }
                place = place.saturating_add(1);
            }
        }
        steps.push(ReplayedStep {
            evidence: output.evidence,
            unsigned,
        });
    }
    let Some(sealed) = core.sealed()? else {
        bail!("the steps do not end a batch");
    };
    Ok(Replayed {
        header: sealed.header,
        steps,
    })
}

/// A message the header says the committee took, whose signature does not
/// hold: everything `FraudProofs.proveBadSignature` asks for.
#[derive(Debug, Clone)]
pub struct BadSignature {
    /// The leaf as the header commits to it: accepted.
    pub message: MessageLeaf,
    pub signature: Vec<u8>,
    /// The data chain before the step of the message.
    pub before: B256,
    pub input_hash: B256,
    /// Root of the message leaves of the step.
    pub root: B256,
    /// Path of the leaf to `root`.
    pub proof: Vec<B256>,
    /// The data items of the later steps of the batch.
    pub later: Vec<B256>,
}

/// How a header compares with what the engine gives for the same data.
#[derive(Debug, Clone)]
pub enum Finding {
    Agrees,
    /// The header is what the engine would give had it taken the messages
    /// whose signatures do not hold. L1 can be shown the first of them.
    BadSignature(Box<BadSignature>),
    /// The header differs in these fields, and no proof by kind explains
    /// how.
    Differs(Vec<&'static str>),
}

/// Compares the header L1 holds with the replay of its data.
pub fn compare(theirs: &BatchHeader, replayed: &Replayed) -> Finding {
    let ours = &replayed.header;
    if theirs.hash() == ours.hash() {
        return Finding::Agrees;
    }
    if let Some(proof) = bad_signature(theirs, replayed) {
        return Finding::BadSignature(Box::new(proof));
    }
    let mut fields = Vec::new();
    let mut differs = |name: &'static str, same: bool| {
        if !same {
            fields.push(name);
        }
    };
    differs("batchId", theirs.batchId == ours.batchId);
    differs("epoch", theirs.epoch == ours.epoch);
    differs("engineVersion", theirs.engineVersion == ours.engineVersion);
    differs("round", theirs.round == ours.round);
    differs("prevStateRoot", theirs.prevStateRoot == ours.prevStateRoot);
    differs("stateRoot", theirs.stateRoot == ours.stateRoot);
    differs("accountsRoot", theirs.accountsRoot == ours.accountsRoot);
    differs("shardRoots", theirs.shardRoots == ours.shardRoots);
    differs("dataRoot", theirs.dataRoot == ours.dataRoot);
    differs("eventsRoot", theirs.eventsRoot == ours.eventsRoot);
    differs(
        "withdrawalsRoot",
        theirs.withdrawalsRoot == ours.withdrawalsRoot,
    );
    differs("pricesRoot", theirs.pricesRoot == ours.pricesRoot);
    differs("depositCount", theirs.depositCount == ours.depositCount);
    differs(
        "depositQueueHash",
        theirs.depositQueueHash == ours.depositQueueHash,
    );
    differs("forcedCount", theirs.forcedCount == ours.forcedCount);
    differs(
        "forcedQueueHash",
        theirs.forcedQueueHash == ours.forcedQueueHash,
    );
    differs(
        "totalLiabilities",
        theirs.totalLiabilities == ours.totalLiabilities,
    );
    Finding::Differs(fields)
}

/// Tries one explanation of a different `dataRoot`: the committee took
/// every message whose signature fails, and decided every other message as
/// the engine does. If the chain of that is the header's, the first such
/// message is proof. A forged message that changed what the committee
/// decided for a later message of the batch is not found this way.
fn bad_signature(theirs: &BatchHeader, replayed: &Replayed) -> Option<BadSignature> {
    let mut chain = replayed.steps.first()?.evidence.before;
    let mut found: Option<BadSignature> = None;
    for step in &replayed.steps {
        let mut leaves = step.evidence.messages.clone();
        for unsigned in &step.unsigned {
            leaves.get_mut(unsigned.place)?.accepted = true;
        }
        let hashes: Vec<B256> = leaves.iter().map(MessageLeaf::hash).collect();
        let root = evidence::leaves_root(&hashes);
        let item = evidence::data_item(step.evidence.input_hash, root);
        match (&mut found, step.unsigned.first()) {
            (Some(found), _) => found.later.push(item),
            (None, Some(first)) => {
                found = Some(BadSignature {
                    message: leaves.get(first.place)?.clone(),
                    signature: first.signature.clone(),
                    before: chain,
                    input_hash: step.evidence.input_hash,
                    root,
                    proof: evidence::leaf_proof(&hashes, first.place)?,
                    later: Vec::new(),
                });
            }
            (None, None) => {}
        }
        chain = evidence::link(chain, item);
    }
    if chain == theirs.dataRoot {
        found
    } else {
        None
    }
}
