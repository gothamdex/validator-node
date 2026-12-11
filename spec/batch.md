# Micro-batches, certificates, settlement rounds and the batch header

Format version 0. The definitions in `crates/types/src/batch.rs` and
`crates/types/src/header.rs` are normative; this page describes them.
The rules these objects carry are in
[decisions/0003-multi-shard-rounds.md](decisions/0003-multi-shard-rounds.md).

Version 0 is not frozen. It changes with the tasks that build the engine and
the consensus, and is frozen before the public testnet. What is still
missing is listed under [Not in version 0](#not-in-version-0).

## Two encodings

| Objects | Encoding | Why |
| --- | --- | --- |
| Micro-batch, certificates, settlement round, command, table | [borsh](https://borsh.io) | Validators hash and sign them. Borsh gives every value exactly one byte form, and is small. |
| Batch header | Solidity ABI | The L1 contract hashes it with `keccak256(abi.encode(header))`. |

Every hash is keccak256.

### Borsh, as used here

| Type | Bytes |
| --- | --- |
| `u8`, `u16`, `u32`, `u64`, `u128` | 1, 2, 4, 8, 16 bytes, little-endian |
| `bool` | 1 byte: `00` or `01` |
| address | 20 bytes |
| hash, root | 32 bytes |
| BLS signature | 96 bytes |
| `bytes` | length as `u32`, then the bytes |
| list of `T` | number of items as `u32`, then each item |
| optional `T` | `00`, or `01` followed by the value |
| one of several kinds | 1 byte that names the kind, then its fields |
| struct | its fields in the order written, nothing between them |

A decoder rejects bytes that an encoder would not have written: bytes left
over after the value, a `bool` or an optional that is neither `00` nor `01`,
an unknown kind, a list that claims more items than there are bytes.

Some lists must also be in a fixed order. Those rules are under
[Form](#form). A node checks the form of every object before it uses or signs
it.

## Ids

```
id = keccak256("GothamDEX" ‖ format version: u32 ‖ kind: u8 ‖ chain id: u64 ‖ inbox: address ‖ encoding)
```

| Kind | Byte |
| --- | --- |
| micro-batch | 1 |
| `Ordered` | 2 |
| `Executed` | 3 |
| settlement round | 4 |
| table | 5 |

`inbox` is the L1 contract that receives batch headers. The chain and the
contract are hashed into every id, so a signature made on a testnet is not
valid on mainnet; the kind is hashed in, so the id of one kind of object is
never the id of another.

## Micro-batch

The ordered list of user messages that a shard decides at one height.

```
MicroBatch {
    shard: u16,
    start: u32,         // how many times the shard has been reset
    height: u64,        // 1 for the first micro-batch of the shard
    parent: hash,       // id of the micro-batch at height - 1; zero at height 1
    time_ms: u64,       // unix milliseconds, set by the proposer
    takes_over: bool,   // see "Table"
    actions: list of SignedAction,
}

SignedAction {
    auth: u8,           // 0 the signer is the account; 1 agent key (not enabled)
    sig_scheme: u8,     // 0 ECDSA secp256k1
    action: kind byte, then the message
    signature: bytes,   // for ECDSA: 65 bytes r ‖ s ‖ v, v 27 or 28, low s
}
```

Shards are numbered from 0 in the order they are created. They are never
merged, so a number is never reused.

After a reset of the shard, `parent` is the last settled micro-batch,
`height` continues after it and `start` is one higher. What the shard had
decided after that micro-batch is dropped, so a height is decided twice.
`start` tells the two apart: a certificate for the dropped micro-batch is
not a certificate for the new one, even when the same voters signed both.

The message is one of the [EIP-712 messages](eip712.md). Its fields are
written in the order of its EIP-712 type:

| Kind byte | Message | Fields | Bytes |
| --- | --- | --- | --- |
| 0 | `Order` | account, signer, market `u32`, isBuy `bool`, price `u64`, qty `u64`, flags `u8`, nonce `u64`, epoch `u32`, deadline `u64` | 82 |
| 1 | `Cancel` | account, signer, nonce `u64` | 48 |
| 2 | `CancelAll` | account, signer, newEpoch `u32`, deadline `u64` | 52 |
| 3 | `Withdraw` | account, signer, token, amount `u128`, to, nonce `u64`, deadline `u64` | 112 |
| 4 | `SetReferrer` | account, signer, referrer, nonce `u64`, deadline `u64` | 76 |
| 5 | `SetReferralSplit` | account, signer, referrerShareBps `u16`, nonce `u64`, deadline `u64` | 58 |

A signed order takes 154 bytes: 3 tag bytes, 82 of the message, 4 of the
signature length and 65 of the signature.

Example, an empty micro-batch at height 2 of shard 0 (59 bytes):

```
0000                                                              shard 0
00000000                                                          start 0
0200000000000000                                                  height 2
3b7b1f4e40b492c44880aa75ece02496edb1e9912d7f57d27265a92838e4cfd0  parent
c8ec3f5da2010000                                                  time 1796860800200
00                                                                takes_over: no
00000000                                                          0 messages
```

## Certificates

The voters of a shard sign two statements about a micro-batch.

```
Ordered {               // this micro-batch, and no other, is at this height
    shard: u16,
    start: u32,
    height: u64,
    micro_batch: hash,  // its id
}

Executed {              // matching it gave this result
    shard: u16,
    start: u32,
    height: u64,
    micro_batch: hash,
    round: u64,         // settlement round that reserved collateral for it
    result_root: hash,  // root of what the matching produced, in order
    book_root: hash,    // root of the order books of the shard afterwards
}
```

What is signed is the id of the statement. A certificate is the statement
with the signers and their aggregated signature:

```
OrderingCert { ordered: Ordered,   signers: bytes, signature: 96 bytes }
FillCert     { executed: Executed, signers: bytes, signature: 96 bytes }
```

`round` is part of `Executed` because a reservation that is not settled in
time is returned and the execution it covered is void (record 0003, point
3a). A later round reserves for the micro-batch again, and matching it then
may give another result. The round makes the two results different
statements.

`signers` has one bit for each voter of the shard at that height, in the
order of the table: voter `i` is bit `i mod 8`, counted from the lowest, of
byte `i / 8`. It has exactly as many bytes as the voters need, and no bit is
set beyond the last voter. For 16 voters of whom the first 11 signed:
`ff 07`.

The signature scheme is that of
[decisions/0001-consensus-library.md](decisions/0001-consensus-library.md):
BLS12-381, public keys in G1, signatures in G2. How votes carry these
signatures is proven in M2; until then the certificates are provisional.

## Settlement round

The value the settlement decides at one height.

```
Round {
    number: u64,            // 1 for the first round
    parent: hash,           // id of round number - 1; zero for round 1
    time_ms: u64,
    reserve: list of OrderingCert,
    settle: list of FillCert,
    command: optional Command,
    table: hash,            // id of the table after the command
}
```

- `reserve`: the micro-batches whose orders this round reserves collateral
  for, order by order. At most one for a shard.
- `settle`: the results this round applies to the accounts, in the order of
  the list. At most one for a shard.
- `command`: at most one change of the table.

A round is applied in this order: the results in `settle`, the command,
the return of reservations that are past their maximum age, then the
reservations in `reserve`.

A round carries certificates and not only shard numbers, so that a node that
does not vote in a shard can check that its voters decided the micro-batch
and agree on the result.

```
Command, kind byte then fields:
0  Split            { from: u16, markets: list of u32 }
1  Voters           { shard: u16, voters: list of address }
2  Reset            { shard: u16, voters: list of address }
3  SettlementVoters { voters: list of address }
```

- `Split`: a new shard is created with the voters of `from` and takes these
  markets from it. It gets the next free number.
- `Voters`: these validators, and no others, vote in the shard.
- `Reset`: the shard starts again after its last settled micro-batch with
  these voters.
- `SettlementVoters`: these validators, and no others, vote in the
  settlement.

## Table

Which shard matches which market and who votes where, as fixed by the
commands decided so far.

```
Table {
    version: u64,                   // number of commands applied
    settlement: list of Seat,
    shards: list of (list of Seat), // position in the list = shard number
    markets: list of MarketHome,
    moving: optional Move,
}

Seat       { from: u64, start: u32, voters: list of address }
MarketHome { market: u32, shard: u16 }
Move       { markets: list of u32, from: u16, to: u16, gone_from: u64 }
```

A seat says who decides from a height on (a height of the shard, or a round
of the settlement), until the next seat begins. Voters are the operator
addresses of the validator registry. The position of a voter in its seat is
its bit in `signers`.

`start` of a seat is the shard's count of resets from that height on. A
reset adds a seat that begins after the last settled micro-batch with the
count one higher, and removes the seats that began later. A statement about
a height is valid only if it carries the `start` of the seat that decides
the height. For the settlement `start` is always 0.

While markets move to a new shard, they are listed under the new shard and
`moving` says how far the move is: shard `from` matches them up to height
`gone_from - 1`. Shard `to` matches them from its first micro-batch with
`takes_over` set, which it may propose only once height `gone_from - 1` of
`from` is settled. A reset drops a take-over that was decided and not
settled. There is at most one move at a time.

## Form

An object that decodes is still rejected if:

| Object | Rule |
| --- | --- |
| Micro-batch, round | height or number is 0; the parent is zero and the number is not 1, or the reverse |
| Round | a shard appears twice or out of ascending order in `reserve` or in `settle`; the command is not well formed |
| Command | `markets` is empty or not strictly ascending; `voters` is empty or names a voter twice |
| Table | `settlement`, `shards` or the seats of a shard are empty; there are more than 65,536 shards; seats are not strictly ascending by `from`; `start` goes down from one seat of a shard to the next, or is not 0 in the settlement; a seat is empty or names a voter twice; `markets` is not strictly ascending by market; a market or the move names a shard the table does not have |
| Move | `markets` is empty or not strictly ascending; `from` equals `to`; `gone_from` is 0; a moving market is not listed under `to` |
| `signers` | wrong number of bytes for the number of voters; a bit beyond the last voter |

The order of voters in a list is free: it fixes their bits in a certificate.

These are rules of form. Whether a round may be decided (the height is the
next one, the certificate has enough signers, the reservation is covered,
the command is allowed now) is checked by the node against its state.

## Batch header

What the validators sign and post to L1 for one batch.

```solidity
struct TokenAmount {
    address token;
    uint128 amount;           // in the smallest unit of the token
}

struct BatchHeader {
    uint64 batchId;           // batches are numbered without gaps
    uint64 epoch;             // epoch of the validator set that signs
    uint32 engineVersion;     // version of the rules the batch was executed with
    uint64 round;             // last settlement round the batch contains
    bytes32 prevStateRoot;    // stateRoot of the previous batch
    bytes32 stateRoot;
    bytes32 accountsRoot;     // balances, positions: what every shard shares
    bytes32[] shardRoots;     // order books of each shard; position = shard number
    bytes32 dataRoot;         // the data the batch can be rebuilt from
    bytes32 eventsRoot;
    bytes32 withdrawalsRoot;
    bytes32 pricesRoot;       // mark price of every market after the batch
    uint64 depositCount;      // L1 deposits processed up to and including this batch
    bytes32 depositQueueHash; // hash of the L1 deposit queue at depositCount
    uint64 forcedCount;       // L1 forced requests applied up to and including this batch
    bytes32 forcedQueueHash;  // hash of the L1 forced queue at forcedCount
    TokenAmount[] totalLiabilities;
}
```

The roots are those after round `round` is applied. A shard root covers the
order books after the shard's last settled micro-batch: what a shard has
matched and the settlement has not applied is not in any root.

```
hash          = keccak256(abi.encode(header))
stateRoot     = keccak256(abi.encode(accountsRoot, shardRoots))
signingDigest = keccak256(abi.encode(keccak256("GothamDEX BatchHeader v0"), chainId, inbox, hash))
```

### The two L1 queues

Deposits (in the Vault) and forced requests (in the ForcedQueue) are each a
queue on L1. Items are numbered from 0; the hash of an empty queue is zero,
and each item extends the hash of the queue before it. The engine applies
both queues in order, and the header names how many items of each it has
applied and the hash of the queue at that count. The L1 contract compares
with its own hash, so an item cannot be skipped or changed.

```
depositQueueHash[n+1] = keccak256(abi.encode(depositQueueHash[n], index, account, token, amount))
forcedQueueHash[n+1]  = keccak256(abi.encode(forcedQueueHash[n], index, kind, account, token, amount, market, qty, limitPrice))
```

Every value is one 32-byte word; `index` is `n`. `amount` of a deposit is
what the Vault received. The kinds of forced request are `0` cancel every
order, `1` withdraw `amount` of `token` to the account's own address, `2`
close up to `qty` lots of the position in `market` at a price no worse than
`limitPrice`, `3` cancel every order and withdraw every free balance. Fields
a kind does not use are zero.

A leaf of `withdrawalsRoot` is
`keccak256(abi.encode(index, account, to, token, amount))`, where `index`
counts every withdrawal since genesis.

### The other roots of a header

`withdrawalsRoot` and `pricesRoot` are Merkle roots in the form Solady's
`MerkleProofLib` verifies: a node is the keccak256 of its two children with
the smaller first, a node without a sibling moves up unchanged, and the
root of no leaves is zero. The leaves of `withdrawalsRoot` are the
withdrawals the batch granted, in order. The leaves of `pricesRoot` are the
markets that have a reference price, ascending by market:

```
priceLeaf = keccak256(abi.encode(keccak256("GothamDEX price leaf v0"),
    market, price, unit, fundingLong, fundingShort))
```

`price` is the oracle price of the round. `unit` is the value of one tick
times one lot of the market in the smallest unit of the settlement token.
`fundingLong` and `fundingShort` (`int256`) are the funding sums of the
market: what a lot held long has paid in funding since the market opened,
and what a lot held short has received, times 10^9. A position stores the
sum of its side it last paid at, so what it owes is
`size × (sum − stored sum) ÷ 10^9`, rounded up. With that a position can be
valued on L1 from the account leaf and this leaf alone.

`dataRoot` and `eventsRoot` are hash chains, each starting at zero when the
batch begins and taking one item for every step of the batch:

```
dataItem   = keccak256(abi.encode(keccak256("GothamDEX data item v0"),   inputHash,   messagesRoot))
eventsItem = keccak256(abi.encode(keccak256("GothamDEX events item v0"), resultsHash, fillsRoot))
dataRoot   = keccak256(dataRoot   ‖ dataItem)
eventsRoot = keccak256(eventsRoot ‖ eventsItem)
```

`inputHash` is the keccak256 of the input of the step. `resultsHash` is the
chain `keccak256(resultsHash ‖ result root)` over the micro-batches settled
in the step, from zero. `messagesRoot` and `fillsRoot` are Merkle roots in
the same form as `withdrawalsRoot`, over one leaf for each message of the
step in the order of its micro-batches, and one for each fill:

```
messageLeaf = keccak256(abi.encode(keccak256("GothamDEX message leaf v0"),
    step, shard, place, kind, accepted, auth, sigScheme, account, signer,
    nonce, market, isBuy, price, digest, signatureHash))
fillLeaf    = keccak256(abi.encode(keccak256("GothamDEX fill leaf v0"),
    step, shard, account, market, nonce, isBuy, price, qty))
```

`place` is the position of the message in its micro-batch and `kind` the
number of its type (0 order, 1 cancel, 2 cancel-all, 3 withdraw, 4 set
referrer, 5 set referral split, 6 stop, 7 LP deposit, 8 LP withdraw).
`accepted` says whether the engine took the message. `nonce` is zero for a
cancel-all; `market`, `isBuy` and `price` are those of an order or of a
stop (the limit price of the order it becomes) and zero otherwise. `digest` is the EIP-712 hash the
signer signs and `signatureHash` the keccak256 of the signature. In a fill
leaf, `account`, `market` and `nonce` name the order that was filled.

A leaf hashes sixteen or nine words, an item three and a link or a node of a
tree two, so none can stand for another. From these leaves the L1 contract
`FraudProofs` proves a header wrong without running the engine: an accepted
message whose signature does not verify, an order nonce accepted twice, or a
fill at a price beyond the limit of its order. A stop counts as an order
there: the order it becomes keeps its nonce and never has a looser limit.

Nonces from `2^63` up are kept for the orders the engine makes itself (a
forced reduce, a liquidation, the ladder of the LP vault), and a signed
order or stop that uses one is rejected. A fill of an
engine order therefore never shares its nonce with a signed order.

`totalLiabilities` holds, for the settlement token, the sum over
accounts of the balance plus the profit and loss of open positions at the
reference prices where that is above zero, and for every other token the
sum of the balances above zero.

The LP vault is one of those accounts, at the address whose twenty bytes
are `GothamDEX LP vault` and two zero bytes; no key signs for it. Its leaf
counts every share of the vault in `lp_shares`, and the leaf of an account
that holds shares counts its own there, after the positions. What the vault
holds is owed to those accounts in proportion, so it is counted once, with
the vault. On L1 the escape hatch reads the leaf of the vault once
(`openVault`) and then pays each account its part with the rest of its
exit.

The contract stores `hash`. The validators sign `signingDigest`: the chain
and the contract are part of it, so a signature for one deployment is not
valid for another.

`stateRoot` is hashed from the ABI encoding and not from the roots side by
side: the number of shards is then part of what is hashed, and the hashed
bytes are never the 64 bytes that a node of a Merkle tree hashes.

A header is rejected, whatever its signatures, if:

- `stateRoot` is not the hash of `accountsRoot` and `shardRoots`;
- `shardRoots` is empty;
- `totalLiabilities` is not strictly ascending by token address, or lists an
  amount of 0.

The Solidity side is `src/libraries/BatchHeaderLib.sol` in the `contracts`
repository.

## Vectors

`crates/types/vectors/batch.json` holds micro-batches, statements,
certificates, commands, tables, rounds and headers with their bytes, ids and
hashes. It is produced by `tools/vectors/batch.ts`, which encodes the
objects by hand and the header with viem, without the Rust code. The Rust
tests (`crates/types/tests/batch_vectors.rs`) and the Foundry test of the
header (`test/BatchHeader.t.sol` in `contracts`, on a copy of the file) must
arrive at the same bytes and hashes.

The messages in the micro-batches are signed with the test keys of the
EIP-712 vectors. The BLS signatures are placeholders, not valid signatures:
the vectors fix the bytes, not the signature scheme.

```
cd tools/vectors && pnpm install --frozen-lockfile && pnpm generate
cargo test -p gothamdex-types
cp crates/types/vectors/batch.json ../contracts/test/vectors/batch.json
cd ../contracts && forge test --match-contract BatchHeaderTest
```

## Not in version 0

Each of these is added with the task that builds it.

- **Inputs that are not user messages:** oracle prices, deposits and forced
  actions from L1, funding. Where they enter (a micro-batch or a round) is
  not decided.
- **What matching produces:** the leaves under `result_root`, `eventsRoot`,
  `withdrawalsRoot` and `pricesRoot`, and the state leaves under
  `accountsRoot` and `shardRoots`.
- **The data of a batch** under `dataRoot`.
- **Limits:** the largest micro-batch and round, the largest number of
  shards and voters. Until they are set, a node bounds what it reads by the
  size limit of its network messages.
- **The rule for `time_ms`:** how far a proposer's time may be from a
  voter's clock, and that it never goes back.
- **How many signers a certificate needs,** and where a voter's BLS key
  for a given height is read from.
- **How commands change the table,** and when old seats are dropped from it.
