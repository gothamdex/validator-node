//! Micro-batches, certificates, settlement rounds and the table.
//!
//! These are the objects validators agree on off-chain. Their bytes are
//! specified in `spec/batch.md` and checked against `vectors/batch.json`,
//! which a second implementation in TypeScript produces.
//!
//! Every object has exactly one byte form (borsh). Some lists must also be
//! in a fixed order; `check_form` rejects an object that is not. A node
//! checks the form of every object it receives before it uses or signs it.

use alloc::vec::Vec;

use alloy_primitives::{Address, B256, FixedBytes, Keccak256};
use borsh::{BorshDeserialize, BorshSerialize};

use crate::FORMAT_VERSION;
use crate::auth::SignedAction;

/// Number of a shard. Shards are numbered from 0 in the order they were
/// created and are never merged, so a number is never reused.
pub type ShardId = u16;

/// Market id from the on-chain market registry.
pub type MarketId = u32;

/// An aggregated BLS12-381 signature: a compressed point of G2.
pub type BlsSignature = FixedBytes<96>;

/// First bytes of everything that is hashed into an id.
pub const ID_PREFIX: [u8; 9] = *b"GothamDEX";

/// What an id is the id of. The byte is hashed into the id, so the id of
/// one kind of object is never the id of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    MicroBatch,
    Ordered,
    Executed,
    Round,
    Table,
}

impl Kind {
    /// The byte that stands for the kind.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::MicroBatch => 1,
            Self::Ordered => 2,
            Self::Executed => 3,
            Self::Round => 4,
            Self::Table => 5,
        }
    }
}

/// The deployment an object belongs to. It is hashed into every id, so a
/// signature made on a testnet is not valid on mainnet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deployment {
    pub chain_id: u64,
    /// Address of the contract that receives batch headers on L1.
    pub inbox: Address,
}

/// A list is too long to encode: more than `u32::MAX` items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeError;

/// The bytes are not the encoding of a value of the type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeError;

/// Why an object that decodes is still not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormError {
    /// A height or a round number is 0. They start at 1.
    Zero,
    /// The first object of a chain has a parent, or a later one has none.
    Parent,
    /// A list that must be in strictly ascending order is not.
    Order,
    /// A list that must have an item is empty.
    Empty,
    /// The same voter is named twice.
    Duplicate,
    /// A shard is named that the table does not have.
    UnknownShard,
    /// Markets move from a shard to the same shard, or a market that moves
    /// is not listed under the shard it moves to.
    Move,
    /// The count of resets goes back in the seats of a shard, or is not 0
    /// in the settlement.
    Start,
    /// More shards than a shard number can name.
    TooManyShards,
}

/// Encodes a value into its one byte form.
///
/// # Errors
///
/// Returns [`EncodeError`] if a list has more than `u32::MAX` items.
pub fn encode<T: BorshSerialize>(value: &T) -> Result<Vec<u8>, EncodeError> {
    borsh::to_vec(value).map_err(|_| EncodeError)
}

/// Decodes a value. Bytes left over after the value are an error, and so is
/// every byte that the encoder would not have written.
///
/// # Errors
///
/// Returns [`DecodeError`] if `bytes` is not exactly the encoding of a `T`.
pub fn decode<T: BorshDeserialize>(bytes: &[u8]) -> Result<T, DecodeError> {
    borsh::from_slice(bytes).map_err(|_| DecodeError)
}

/// `keccak256(ID_PREFIX ‖ FORMAT_VERSION ‖ kind ‖ chain id ‖ inbox ‖ encoding)`.
///
/// # Errors
///
/// Returns [`EncodeError`] if the value cannot be encoded.
pub fn id<T: BorshSerialize>(
    deployment: &Deployment,
    kind: Kind,
    value: &T,
) -> Result<B256, EncodeError> {
    let mut hasher = Keccak256::new();
    hasher.update(ID_PREFIX);
    hasher.update(FORMAT_VERSION.to_le_bytes());
    hasher.update([kind.tag()]);
    hasher.update(deployment.chain_id.to_le_bytes());
    hasher.update(deployment.inbox);
    hasher.update(encode(value)?);
    Ok(hasher.finalize())
}

/// The ordered list of user messages a shard decides at one height.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MicroBatch {
    pub shard: ShardId,
    /// How many times the shard has been reset. A reset drops what the
    /// shard decided after its last settled micro-batch, so the same height
    /// is decided again; the count keeps a certificate for the dropped
    /// micro-batch from standing for the new one.
    pub start: u32,
    /// Position in the chain of the shard. The first micro-batch has height 1.
    pub height: u64,
    /// Id of the micro-batch at `height - 1`; zero at height 1. After a
    /// reset this is the last settled micro-batch of the shard.
    pub parent: B256,
    /// Unix time in milliseconds, set by the proposer. Deadlines of the
    /// messages are judged against it.
    pub time_ms: u64,
    /// Set in the first micro-batch in which a new shard matches the
    /// markets moved to it.
    pub takes_over: bool,
    /// In the order in which they are executed.
    pub actions: Vec<SignedAction>,
}

impl MicroBatch {
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the micro-batch cannot be encoded.
    pub fn id(&self, deployment: &Deployment) -> Result<B256, EncodeError> {
        id(deployment, Kind::MicroBatch, self)
    }

    /// # Errors
    ///
    /// Returns a [`FormError`] if the height is 0 or the parent does not fit
    /// the height.
    pub fn check_form(&self) -> Result<(), FormError> {
        check_chain(self.height, &self.parent)
    }
}

/// What the voters of a shard sign to fix the order: this micro-batch, and
/// no other, is the one at this height of this shard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Ordered {
    pub shard: ShardId,
    /// As in [`MicroBatch::start`].
    pub start: u32,
    pub height: u64,
    pub micro_batch: B256,
}

impl Ordered {
    /// The hash that is signed.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the message cannot be encoded.
    pub fn id(&self, deployment: &Deployment) -> Result<B256, EncodeError> {
        id(deployment, Kind::Ordered, self)
    }
}

/// What the voters of a shard sign after matching a micro-batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Executed {
    pub shard: ShardId,
    /// As in [`MicroBatch::start`].
    pub start: u32,
    pub height: u64,
    pub micro_batch: B256,
    /// Number of the settlement round that reserved collateral for the
    /// micro-batch. A micro-batch whose reservation ran out is reserved for
    /// again by a later round, and matching it then gives another result.
    pub round: u64,
    /// Root of what the matching produced, in order.
    pub result_root: B256,
    /// Root of the order books of the shard after the micro-batch.
    pub book_root: B256,
}

impl Executed {
    /// The hash that is signed.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the message cannot be encoded.
    pub fn id(&self, deployment: &Deployment) -> Result<B256, EncodeError> {
        id(deployment, Kind::Executed, self)
    }
}

/// Proof that the voters of a shard fixed the order of a micro-batch.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct OrderingCert {
    pub ordered: Ordered,
    /// Who signed: bit `i` stands for voter `i` of the shard at that height.
    /// See [`signers_well_formed`].
    pub signers: Vec<u8>,
    pub signature: BlsSignature,
}

/// Proof that the voters of a shard agree on the result of a micro-batch.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct FillCert {
    pub executed: Executed,
    /// As in [`OrderingCert::signers`].
    pub signers: Vec<u8>,
    pub signature: BlsSignature,
}

/// Whether `signers` is the one accepted form for a list of `voters`
/// voters: one bit per voter, the first voter in the lowest bit of the first
/// byte, no byte more than needed and no bit set beyond the last voter.
#[must_use]
pub fn signers_well_formed(signers: &[u8], voters: usize) -> bool {
    if signers.len() != voters.div_ceil(8) {
        return false;
    }
    let used = voters % 8;
    match signers.last() {
        Some(last) if used != 0 => last.checked_shr(used_bits(used)) == Some(0),
        _ => true,
    }
}

/// Whether voter `index` is among `signers`.
#[must_use]
pub fn has_signed(signers: &[u8], index: usize) -> bool {
    signers
        .get(index / 8)
        .and_then(|byte| byte.checked_shr(used_bits(index % 8)))
        .is_some_and(|shifted| shifted & 1 == 1)
}

/// How many voters are among `signers`.
#[must_use]
pub fn signer_count(signers: &[u8]) -> u32 {
    signers.iter().fold(0, |count: u32, byte| {
        count.saturating_add(byte.count_ones())
    })
}

/// A number below 8 as a shift width.
fn used_bits(below_eight: usize) -> u32 {
    u32::try_from(below_eight).unwrap_or(u32::MAX)
}

/// A change of the table, decided by a settlement round.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum Command {
    /// A new shard is created with the voters of `from` and takes these
    /// markets from it. It gets the next free shard number.
    Split {
        from: ShardId,
        markets: Vec<MarketId>,
    } = 0,
    /// These validators, and no others, vote in the shard.
    Voters {
        shard: ShardId,
        voters: Vec<Address>,
    } = 1,
    /// The shard starts again after its last settled micro-batch with these
    /// voters. What it decided after that micro-batch is dropped.
    Reset {
        shard: ShardId,
        voters: Vec<Address>,
    } = 2,
    /// These validators, and no others, vote in the settlement.
    SettlementVoters { voters: Vec<Address> } = 3,
}

impl Command {
    /// # Errors
    ///
    /// Returns a [`FormError`] if a list is empty, the markets are not in
    /// ascending order or a voter is named twice.
    pub fn check_form(&self) -> Result<(), FormError> {
        match self {
            Self::Split { markets, .. } => check_ascending(markets.iter()),
            Self::Voters { voters, .. }
            | Self::Reset { voters, .. }
            | Self::SettlementVoters { voters } => check_voters(voters),
        }
    }
}

/// The value the settlement decides at one height.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Round {
    /// The first round has number 1.
    pub number: u64,
    /// Id of round `number - 1`; zero for round 1.
    pub parent: B256,
    /// Unix time in milliseconds, set by the proposer.
    pub time_ms: u64,
    /// Micro-batches whose orders this round reserves collateral for: at
    /// most one for a shard, in ascending order of shard.
    pub reserve: Vec<OrderingCert>,
    /// Results this round applies to the accounts: at most one for a shard,
    /// in ascending order of shard. They are applied in that order.
    pub settle: Vec<FillCert>,
    /// At most one change of the table.
    pub command: Option<Command>,
    /// Id of the table after `command`.
    pub table: B256,
}

impl Round {
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the round cannot be encoded.
    pub fn id(&self, deployment: &Deployment) -> Result<B256, EncodeError> {
        id(deployment, Kind::Round, self)
    }

    /// # Errors
    ///
    /// Returns a [`FormError`] if the number is 0, the parent does not fit
    /// the number, a shard appears twice or out of order in a list, or the
    /// command is not well formed.
    pub fn check_form(&self) -> Result<(), FormError> {
        check_chain(self.number, &self.parent)?;
        if !strictly_ascending(self.reserve.iter().map(|cert| cert.ordered.shard))
            || !strictly_ascending(self.settle.iter().map(|cert| cert.executed.shard))
        {
            return Err(FormError::Order);
        }
        match &self.command {
            Some(command) => command.check_form(),
            None => Ok(()),
        }
    }
}

/// Who votes in a shard, or in the settlement, from a height on.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Seat {
    /// First height (of the shard) or round (of the settlement) these
    /// voters decide. They decide until the next seat begins.
    pub from: u64,
    /// For a shard: its count of resets from this height on. A statement
    /// about a height is valid only with the `start` of the seat that
    /// decides the height. Always 0 for the settlement.
    pub start: u32,
    /// Operator addresses from the validator registry. The position in this
    /// list is the voter's bit in the `signers` of a certificate.
    pub voters: Vec<Address>,
}

/// The shard that matches a market.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MarketHome {
    pub market: MarketId,
    pub shard: ShardId,
}

/// Markets on their way from one shard to a new one.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Move {
    /// In ascending order.
    pub markets: Vec<MarketId>,
    pub from: ShardId,
    pub to: ShardId,
    /// `from` no longer matches the markets from this height on. `to`
    /// matches them from its first micro-batch with `takes_over` set, which
    /// it may propose once height `gone_from - 1` of `from` is settled.
    pub gone_from: u64,
}

/// Which shard matches which market and who votes where, as fixed by the
/// commands decided so far.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Table {
    /// Number of commands applied.
    pub version: u64,
    /// Voters of the settlement, in ascending order of `from`.
    pub settlement: Vec<Seat>,
    /// Voters of each shard, in ascending order of `from`. The position in
    /// this list is the shard number.
    pub shards: Vec<Vec<Seat>>,
    /// Every market once, in ascending order of market. A market that is
    /// moving is listed under the shard it moves to.
    pub markets: Vec<MarketHome>,
    /// The move under way, if any. There is at most one at a time.
    pub moving: Option<Move>,
}

impl Table {
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the table cannot be encoded.
    pub fn id(&self, deployment: &Deployment) -> Result<B256, EncodeError> {
        id(deployment, Kind::Table, self)
    }

    /// # Errors
    ///
    /// Returns a [`FormError`] if a list is empty or out of order, a voter
    /// is named twice in a seat, a shard is named that the table does not
    /// have, or the move does not fit the list of markets.
    pub fn check_form(&self) -> Result<(), FormError> {
        check_seats(&self.settlement)?;
        if self.settlement.iter().any(|seat| seat.start != 0) {
            return Err(FormError::Start);
        }
        let Some(last_shard) = self.shards.len().checked_sub(1) else {
            return Err(FormError::Empty);
        };
        if ShardId::try_from(last_shard).is_err() {
            return Err(FormError::TooManyShards);
        }
        for seats in &self.shards {
            check_seats(seats)?;
        }
        if !strictly_ascending(self.markets.iter().map(|home| home.market)) {
            return Err(FormError::Order);
        }
        if self.markets.iter().any(|home| !self.has_shard(home.shard)) {
            return Err(FormError::UnknownShard);
        }
        let Some(moving) = &self.moving else {
            return Ok(());
        };
        check_ascending(moving.markets.iter())?;
        if !self.has_shard(moving.from) || !self.has_shard(moving.to) {
            return Err(FormError::UnknownShard);
        }
        let listed_under_new_shard = moving.markets.iter().all(|market| {
            self.markets
                .binary_search_by_key(market, |home| home.market)
                .ok()
                .and_then(|at| self.markets.get(at))
                .is_some_and(|home| home.shard == moving.to)
        });
        if moving.from == moving.to || moving.gone_from == 0 || !listed_under_new_shard {
            return Err(FormError::Move);
        }
        Ok(())
    }

    fn has_shard(&self, shard: ShardId) -> bool {
        usize::from(shard) < self.shards.len()
    }
}

/// The first object of a chain has number 1 and no parent; every later one
/// has a parent.
fn check_chain(number: u64, parent: &B256) -> Result<(), FormError> {
    if number == 0 {
        return Err(FormError::Zero);
    }
    if (number == 1) != parent.is_zero() {
        return Err(FormError::Parent);
    }
    Ok(())
}

fn check_seats(seats: &[Seat]) -> Result<(), FormError> {
    if seats.is_empty() {
        return Err(FormError::Empty);
    }
    if !strictly_ascending(seats.iter().map(|seat| seat.from)) {
        return Err(FormError::Order);
    }
    if !seats.is_sorted_by_key(|seat| seat.start) {
        return Err(FormError::Start);
    }
    seats.iter().try_for_each(|seat| check_voters(&seat.voters))
}

fn check_voters(voters: &[Address]) -> Result<(), FormError> {
    if voters.is_empty() {
        return Err(FormError::Empty);
    }
    let mut sorted = voters.to_vec();
    sorted.sort_unstable();
    if !strictly_ascending(sorted.iter()) {
        return Err(FormError::Duplicate);
    }
    Ok(())
}

/// A list that must have an item and be in strictly ascending order.
fn check_ascending<K: Ord>(keys: impl ExactSizeIterator<Item = K>) -> Result<(), FormError> {
    if keys.len() == 0 {
        return Err(FormError::Empty);
    }
    if !strictly_ascending(keys) {
        return Err(FormError::Order);
    }
    Ok(())
}

fn strictly_ascending<K: Ord>(mut keys: impl Iterator<Item = K>) -> bool {
    let Some(mut last) = keys.next() else {
        return true;
    };
    for key in keys {
        if key <= last {
            return false;
        }
        last = key;
    }
    true
}
