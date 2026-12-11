# 0002. State tree: `nomt` with keccak-256

- Status: accepted on 2026-12-09 for M1 and the testnet. Before the state
  format is frozen for mainnet it must pass the gate in "Open points", or `jmt`
  is used instead
- Date: 2026-12-09
- Task: M0-ENG-03

## Context

All account state is committed to one Merkle root. The root is used in three
places, and each asks something different of the tree:

- **Validators** recompute it at every checkpoint, about once a second, for
  the accounts that changed.
- **The Vault contract** checks a Merkle proof against the root that L1 holds
  when a user withdraws or exits. That root is older than the newest state.
- **The ZK prover**, later, checks the proofs of every account a batch touched.

The hash is keccak-256, because the contract pays for every hash. Project rule:
we do not write a Merkle tree ourselves. Three libraries were candidates:

- **`jmt`** 0.12.0 (`penumbra-zone/jmt`): Jellyfish Merkle tree, a 256-level
  sparse Merkle tree stored as 16-way nodes, with a version per commit.
- **`nomt`** 1.0.5 (`thrumdev/nomt`): a binary Merkle trie with its own store on
  disk.
- **`sparse-merkle-tree`** 0.6.1 (`nervosnetwork/sparse-merkle-tree`): a
  256-level sparse Merkle tree.

Changing the tree later changes the state format: a hard fork, a new contract
verifier and a new prover.

The architecture document assumed one store, RocksDB, with the state, the root
and the log cut of a checkpoint in a single write. `nomt` does not fit that
assumption, so the assumption itself was tested (see "Two stores").

## Measurements

Code: [spikes/state-tree](../../spikes/state-tree). Machine: Intel(R) Core(TM)
i5-10210U CPU @ 1.60GHz, 4 cores and 8 threads, 7 GiB of memory, NVMe disk.
Keccak is the portable implementation of the `sha3` crate for every candidate,
so the numbers compare the trees, not the hash.

Accounts are keyed by `keccak256(address)`. The leaf is 128 bytes of filler.
A checkpoint changes that many randomly chosen accounts in one commit; the
figure is the median of five. `jmt` on RocksDB and `nomt` sync to disk on every
commit. The other two columns keep everything in memory, which shows the cost
of the tree without a store; for them "stored" is the size of the keys and
values a store would hold.

Settings: `jmt` keeps only the newest version, deleting replaced nodes in the
same write. RocksDB has bloom filters and a 256 MiB block cache per column
family. `nomt` has its default caches (256 MiB of pages, 256 MiB of leaves),
four commit workers unless stated, and a hash table of 0.7 buckets per account.
io_uring was available to `nomt`.

### 10,000 accounts

| | `jmt`, RocksDB | `jmt`, memory | `nomt` | Nervos, memory |
| --- | --- | --- | --- | --- |
| Fill, per account | 7.1 µs | 5.6 µs | 4.9 µs | 13.2 µs |
| Checkpoint of 100 accounts | 4.3 ms | 1.9 ms | 5.8 ms | 1.5 ms |
| Checkpoint of 1,000 accounts | 19.0 ms | 11.7 ms | 14.1 ms | 14.8 ms |
| Checkpoint of 5,000 accounts | 70.0 ms | 50.4 ms | 33.6 ms | 72.5 ms |
| Create one proof | 39.7 µs | 33.3 µs | 11.1 µs | 14.6 µs |
| Proof in the library's encoding, mean (range) | 954 B (784–1,177) | same | 530 B (416–992) | 519 B (366–733) |
| Sibling hashes on the path, mean (range) | 14.6 (11–29) | same | 14.6 (11–29) | not a plain path |
| Check one proof | 15.0 µs | 15.3 µs | 7.8 µs | 16.0 µs |
| Keccak calls to check one proof | 30.2 | 30.2 | 16.6 | 19.8 |
| One proof for 1,000 accounts, per account | not offered | not offered | 185 B | 154 B |
| Stored | 8 MiB | 3 MiB | 4 MiB | 2 MiB |
| Peak memory | 73 MiB | 78 MiB | 60 MiB | 23 MiB |

### Threads

`jmt` updates the tree on one thread. `nomt` spreads a commit over a set number
of workers. Checkpoint time on 10,000 accounts, median of five runs of the
benchmark:

| Checkpoint of | `jmt`, RocksDB | `nomt`, 1 worker | `nomt`, 2 workers | `nomt`, 4 workers |
| --- | --- | --- | --- | --- |
| 100 accounts | 4.2 ms | 6.9 ms | 7.0 ms | 6.9 ms |
| 1,000 accounts | 19.7 ms | 23.4 ms | 15.7 ms | 14.4 ms |
| 5,000 accounts | 69.5 ms | 63.8 ms | 38.3 ms | 34.0 ms |

On one thread the two are level. `nomt` gains from more workers on large
checkpoints, 1.9 times with four, and nothing on small ones, where a fixed cost
per commit dominates. Eight workers on this four-core machine were slower than
four in the one run tried.

### 100,000 accounts

The same comparison on a larger tree: median of three runs of the benchmark,
each of which takes the median of five checkpoints.

| | `jmt`, RocksDB | `nomt`, 1 worker | `nomt`, 2 workers | `nomt`, 4 workers |
| --- | --- | --- | --- | --- |
| Fill | 1.1 s | 0.9 s | 0.7 s | 0.6 s |
| Checkpoint of 100 accounts | 6.3 ms | 8.2 ms | 8.8 ms | 8.4 ms |
| Checkpoint of 1,000 accounts | 36 ms | 37 ms | 28 ms | 26 ms |
| Checkpoint of 5,000 accounts | 135 ms | 141 ms | 100 ms | 81 ms |
| Checkpoint of 10,000 accounts | 224 ms | 225 ms | 159 ms | 125 ms |
| Checkpoint of 50,000 accounts | 860 ms | 594 ms | 415 ms | 336 ms |
| Create one proof | 72 µs | 13 µs | 15 µs | 18 µs |
| Check one proof | 23 µs | 13 µs | 15 µs | 18 µs |
| Keccak calls to check one proof | 36.9 | 19.9 | 19.9 | 19.9 |
| Sibling hashes on the path, mean | 17.9 | 17.9 | 17.9 | 17.9 |
| Stored | 35 MiB | 56 MiB | 56 MiB | 56 MiB |
| Peak memory | 515 MiB | 383 MiB | 403 MiB | 434 MiB |

Up to 10,000 changed accounts the two are level on one thread. With four
workers `nomt` is 1.8 times faster at 10,000 and 2.6 times at 50,000. At 100
accounts `jmt` is faster.

### 1,000,000 accounts

The task asked for one million accounts. Three of the four runs completed. The
machine was short of memory and swapping throughout, so read these as rough
figures and as ratios between candidates. The fourth run, `jmt` in memory, was
stopped when the machine ran out of memory. It is not repeated here.

| | `jmt`, RocksDB | `nomt` | Nervos, memory |
| --- | --- | --- | --- |
| Fill | 24.4 s | 12.1 s | 25.7 s |
| Checkpoint of 1,000 accounts | 74 ms | 42 ms | 46 ms |
| Checkpoint of 10,000 accounts | 545 ms | 255 ms | 328 ms |
| Checkpoint of 50,000 accounts | 1,957 ms | 1,039 ms | 1,228 ms |
| Create one proof | 164 µs | 88 µs | 27 µs |
| Proof in the library's encoding, mean (range) | 1,385 B (1,174–1,568) | 743 B (608–1,024) | 736 B (597–962) |
| Sibling hashes on the path, mean (range) | 21.2 (17–30) | 21.2 (17–30) | not a plain path |
| Keccak calls to check one proof | 43.4 | 23.2 | 26.3 |
| One proof for 1,000 accounts, per account | not offered | 396 B | 380 B |
| Stored | 307 MiB | 371 MiB | 243 MiB (estimate) |
| Peak memory | 993 MiB | 1,010 MiB | 646 MiB |

`jmt` in memory reached the 10,000-account checkpoint before it was stopped:
341 ms, against 545 ms on RocksDB.

### On the EVM

`jmt` and `nomt` both prove an account with a path of sibling hashes, and for
the same keys the paths have the same length. A Solidity verifier for each
format was run against proofs written by the libraries from the
one-million-account trees (`test/spike/StateProof.t.sol` in the `contracts`
repository).

| | `jmt` format | `nomt` format |
| --- | --- | --- |
| Gas to check a proof with 21 siblings | 11,508 | 11,239 |
| Calldata for that proof | 836 bytes, at most 13,376 gas | the same |

Both verifiers reject another value, another account, another root, a changed
sibling and a shortened path. The Nervos proof is a small program for a stack
machine, not a path. A contract would need an interpreter for it, which was not
written.

### Without `std`

Each library's proof check was built for `riscv32imac-unknown-none-elf`, the
target CI already uses to keep the engine free of `std`.

| Library | Builds |
| --- | --- |
| `nomt-core` | yes |
| `jmt` | no. With default features off it still turns on `std` in `borsh`, `anyhow`, `hex` and `num-traits` |
| `sparse-merkle-tree` | no. It always builds `blake2b-rs`, which is C code, even when another hash is used |

For `jmt` this narrows the choice of zkVM less than it may seem. A guest that
uses `jmt` has to be built with `std`. SP1 documents `std` for guests, and
RISC Zero's Rust target has `std` support, which the Rust project lists as
experimental. The two prover networks the architecture document names run
those two zkVMs. Sovereign SDK's `stable` branch, which uses `jmt`, has a RISC
Zero adapter. Building `jmt` for either target was not tried here.

### Checking a batch against the old root

A dispute proof has to show that a batch of account changes turns one root
into the next. That check is the part of a zkVM guest the tree decides. Each
library proved a batch while committing it, and its own verifier then checked
the proof the way a guest would: every account held the value the engine read,
and writing the new values gives the new root. This ran on the host, with
keccak calls counted. Nothing ran inside a zkVM.

| Name | Proof | Checked with |
| --- | --- | --- |
| `nomt` paths | The witness a commit records: one path proof per part of the tree it touched | `verify_update` |
| `nomt` multi-proof | The same paths folded into one proof, which carries a hash shared by several paths once | `verify_multi_proof_update` |
| `jmt` | `put_value_set_with_proof`: one path per account, each against the root the accounts before it left | `UpdateMerkleProof::verify_update` |

100,000 accounts, one run, four commit threads for `nomt`. The counts include
two value hashes per account, for the old and the new value. A value is 128
bytes and a tree node hashes 64 to 80 bytes, so each call is one keccak
permutation.

| Accounts changed | 100 | 1,000 | 5,000 |
| --- | --- | --- | --- |
| Keccak calls per account, `nomt` paths | 33.8 | 30.2 | 27.7 |
| Keccak calls per account, `nomt` multi-proof | 27.2 | 20.4 | 15.6 |
| Keccak calls per account, `jmt` | 74.2 | 74.1 | 73.8 |
| Proof bytes per account, `nomt` paths | 650 | 647 | 643 |
| Proof bytes per account, `nomt` multi-proof | 412 | 303 | 226 |
| Proof bytes per account, `jmt` | 1,170 | 1,175 | 1,172 |
| Check on the host, `nomt` paths | 2.0 ms | 28 ms | 85 ms |
| Check on the host, `nomt` multi-proof | 1.6 ms | 12 ms | 46 ms |
| Check on the host, `jmt` | 4.4 ms | 41 ms | 201 ms |

The larger the batch, the more hashes its paths share. `jmt` has no proof that
shares them, so it stays at 74 calls per account whatever the batch size. On
10,000 accounts the calls per account were 26.8, 23.5 and 21.0 for `nomt`
paths, 20.2, 13.7 and 8.8 for the multi-proof, and 60.6, 60.6 and 60.4 for
`jmt`.

The update check of `nomt-core`, in both forms, builds for
`riscv32imac-unknown-none-elf` without `std`.

What recording the proof costs the node while it commits (median of three,
same tree):

| Accounts changed | 100 | 1,000 | 5,000 |
| --- | --- | --- | --- |
| `nomt`, reading each account and then writing it | 9.9 ms | 24.5 ms | 75.0 ms |
| `nomt`, the same with the witness recorded | 7.7 ms | 22.3 ms | 74.9 ms |
| `jmt`, batch commit | 6.0 ms | 33.5 ms | 122 ms |
| `jmt`, commit with proof | 12.2 ms | 95.7 ms | 455 ms |

Recording the witness in `nomt` made no difference these runs can show. The
proving entry point of `jmt` inserts key by key and took two to four times as
long as its batch commit.

`nomt` holds only the latest state. The proof of a batch is therefore either
recorded when the batch is committed, or made later by replaying the batch on a
copy of the state before it. The database kept at the root L1 holds (open
point 5) commits once per L1 batch and is the natural place to record it. That
was not built here.

**A defect in `nomt` 1.0.5 showed up.** Besides the path proofs, the witness
lists which path each key belongs to. With more than one commit thread that
list was wrong. On 10,000 accounts with two threads, 2,000 of the 3,000 keys in
the 1,000-account batches were listed under a path that does not lead to them;
with one thread, none. The count changes from run to run. The code fills the
list in the order the commit threads finish. The path proofs themselves were
correct: the check here matches each key to the path that is a prefix of it,
which a guest has to do anyway because it cannot trust that list, and every
batch then checked. Upstream found the same defect with a fuzz target and fixed
it in pull request 965, merged on 29 October 2026. 1.0.5, of 8 July 2026, is
the latest release and does not have the fix. See "Defects fixed upstream
after `nomt` 1.0.5".

### Same root for the same state

For every candidate, 20,000 accounts written in one commit and the same
accounts written in many commits, in shuffled order and with older values
first, gave the same root.

### Two stores

`nomt` cannot join a RocksDB write. The question was whether accounts can live
in `nomt` and the batch log in RocksDB with nothing that keeps the two in step.

Each store holds different things. The log holds every ordered batch and, for
each checkpoint, the root it leads to. `nomt` holds the accounts. A checkpoint
is three separate writes: the batch to the log, the root to the log, then the
`nomt` commit. Old log entries are cut later. On start, the node looks up the
root `nomt` is at in the log and replays the batches after it. The engine is
deterministic, so the replay reaches the same state.

The test kills the node with SIGKILL 40 times at random moments while it
commits checkpoints, restarting it each time. At the end it reads every
account back and compares it with what the checkpoints should have left, and
compares the root with a fresh database that receives that state in one
commit. A matching root alone would not be enough: `nomt` keeps values and
tree nodes in different files.

Two workloads, each picking 500 of 10,000 accounts per checkpoint:

- **Overwrite**: every picked account gets a new value of the same size.
- **Churn**: three in ten picked accounts are deleted, the others get a value
  of 40 to 3,000 bytes (above 1,332 bytes `nomt` stores a value outside its
  leaf), and every tenth checkpoint removes all accounts under one key prefix
  and restores them five checkpoints later. This makes leaves split and merge
  and pages empty.

| | Overwrite, 1.0.5 | Churn, 1.0.5 | Overwrite, `master` | Churn, `master` |
| --- | --- | --- | --- | --- |
| Restarts that found `nomt` behind the log and replayed | 34 of 40 | 33 of 40 | 36 of 40 | 29 of 40 |
| Most batches replayed in one restart | 1 | 1 | 1 | 1 |
| Checkpoints committed in total | 796 | 497 | 848 | 274 |
| Accounts left at the end | 10,000 | 6,942 | 10,000 | 7,044 |
| Accounts that read back wrong | 0 | 0 | 0 | 0 |
| Root against the fresh database | the same | the same | the same | the same |

`nomt` was never found at a root the log did not know, and never ahead of the
log. This covers a killed process. It does not cover a power cut. Churn did
not bring out the defects of "Defects fixed upstream after `nomt` 1.0.5" in
1.0.5 either; they need rarer conditions than 40 kills reach.

### Two stores that do not belong together

The node was started on a log and a `nomt` directory taken at different
checkpoints, or with one of them missing, as after a restore from backups of
different age. The log keeps five checkpoints.

| What is wrong | What the node did |
| --- | --- |
| Nothing | Started |
| `nomt` two checkpoints older, the log still has them | Replayed two checkpoints and reached the same root |
| `nomt` older than what the log kept | Refused to start: needs a snapshot |
| `nomt` lost | Refused to start: needs a snapshot |
| Log older than `nomt` | Refused to start: the log does not know the root |
| Log lost | Refused to start: the log does not know the root |

The two refusals come from two checks at start-up: the root `nomt` is at must
be in the log, and every batch between that root and the end of the log must
still be there. M1-NODE-01 needs both.

### How the stores grow

`nomt`, 10,000 accounts of 128 bytes, page table of 16,000 pages:

| | Value files | Page table in use | Checkpoint of 500 |
| --- | --- | --- | --- |
| Accounts written | 2.1 MiB | 65 pages | |
| After 100 checkpoints of 500 overwrites | 3.4 MiB | 65 pages | 14.2 ms |
| After 500 checkpoints | 3.4 MiB | 65 pages | 15.0 ms |
| After adding 10,000 accounts | 5.9 MiB | 65 pages | |
| After 300 more checkpoints | 6.0 MiB | 65 pages | 19.2 ms |
| After deleting 10,000 accounts | 6.0 MiB | 65 pages | |

`nomt` grows with the number of accounts and the size of their values, not
with time. Overwriting settles at about 1.6 times the first size and stays
there. Space freed by deleted accounts is reused but not given back to the
file system. The page table file is allocated in full when the database is
created, 63 MiB here, and does not grow or shrink. The earlier runs stored 56
MiB for 100,000 accounts and 371 MiB for one million.

The log in RocksDB only appends, so it is what grows with time. It was grown
to 8.5 GiB with 64 KiB batches. At each size: a synced append of a 16 KiB
micro-batch, the same append to a plain file as a control, a read of a random
old batch, and a `nomt` checkpoint of 500 accounts, with the log idle and with
another thread writing the log as fast as it would go.

| Log size | Synced append, median | Plain file, median | Read of an old batch, median | `nomt` checkpoint, log idle | `nomt` checkpoint, log written at full speed |
| --- | --- | --- | --- | --- | --- |
| 0.3 GiB | 4.5 ms | 4.6 ms | 0.01 ms | 11.3 ms | 17.0 ms |
| 1.5 GiB | 0.9 ms | 0.9 ms | 0.35 ms | 14.8 ms | 22.8 ms |
| 2.4 GiB | 4.5 ms | 4.4 ms | 0.32 ms | 26.6 ms | 51.5 ms |
| 4.5 GiB | 4.4 ms | 4.3 ms | 0.39 ms | 27.9 ms | 51.2 ms |
| 8.5 GiB | 4.6 ms | 4.6 ms | 0.30 ms | 24.0 ms | 49.0 ms |

- **An append costs what a sync of the disk costs, at every size.** The
  append to RocksDB and the append to a plain file took the same time in every
  row. This laptop's disk has two speeds, 0.9 ms and 4.5 ms per sync, and
  moves between them on its own. The log's size is not what moves it.
- **`nomt` follows the disk too.** Its checkpoint took 11 to 28 ms next to an
  idle log, in step with the disk, and 14 to 16 ms in the run with no RocksDB
  at all.
- **A writer that saturates the disk slows `nomt` by 1.5 to 2 times.** The
  full-speed writer moved 260 to 770 MiB a second. A real log writes less than
  that by orders of magnitude, so this is the ceiling of the effect, and the
  reason to give the two stores separate disks if it ever shows.
- **Cutting old data is cheap.** Dropping the older half of the 8.6 GiB log
  took 7.5 ms and gave 4.1 GiB back at once, because whole files are dropped.

Not measured: a log of hundreds of GiB or more. The keys only ever increase,
which is the case where RocksDB moves files down its levels without rewriting
them; after loading several GiB there was at most 0.1 s of background work
left.

### `nomt` at the `master` commit that M1 pins

The spike builds unchanged against commit `85a29344` of 1 December 2026, which
contains pull requests 965 and 997.

| | Result on `master` |
| --- | --- |
| Root of the determinism test | The same as on 1.0.5: the state format did not change |
| Witness key list, four commit threads | 0 keys misplaced of 300, 3,000 and 15,000 |
| Keccak calls of the batch check | The same as on 1.0.5 |
| Crash tests, overwrite and churn | Passed, see "Two stores" |
| Stores that do not belong together | All six cases as on 1.0.5 |
| Time per checkpoint, log writes included | 16.4 ms against 13.4 ms on 1.0.5 for overwrite, 26.2 against 24.2 for churn; a second round gave 38.2 against 38.8 and 41.1 against 35.3. No difference this disk can show |

### Where io_uring is refused

With the `io_uring_setup` system call refused, as a seccomp filter does,
`nomt` 1.0.5 and `master` both panic when the database is opened. On Linux it
has no other way to do I/O; its thread-pool backend is built only for other
systems. `nomt::check_iou_permissions()` reports the refusal, so the node can
stop with a clear message instead.

Docker's default seccomp profile blocks the io_uring calls. A validator in a
container needs a profile that allows `io_uring_setup`, `io_uring_enter` and
`io_uring_register`. That includes the devnet.

### What old versions cost in `jmt`

`jmt` can keep every version, which gives proofs against an older root. With
pruning off, 15 checkpoints that changed 30,500 accounts in total grew the
stored keys and values from 3 MiB to 11 MiB (8 MiB to 14 MiB of RocksDB
files): roughly 0.3 KB per changed account for each checkpoint kept, on a
10,000-account tree. Deeper trees share fewer nodes, so expect more at scale.

## Comparison

| | `jmt` | `nomt` | Nervos |
| --- | --- | --- | --- |
| Store | Any key-value store, through two traits | Its own files: a hash table of 4 KiB pages, sized up front, and a B-tree. Uses io_uring on Linux | Any key-value store, through two traits |
| Older roots | Every version is kept until pruned, at the storage cost above; a proof can be made for any kept version | Latest state only, with a bounded rollback | Latest state only |
| Updating many accounts | One batch call, one thread | One batch call, several threads | A loop of single updates |
| Proof for a contract | A path, but the crate keeps the siblings private and as whole nodes; their hashes have to be derived from the encoded proof | A path of hashes, public | A program |
| One proof for many accounts | One path per account, also for the check of old root to new root | Shared siblings, and a check of old root to new root | Yes |
| State sync | Has a restore module with range proofs (not exercised here) | None | None |
| Latest release | 0.12.0, October 2025 | 1.0.5, July 2026 | 0.6.1, November 2022 |
| Last push to the repository | January 2026 | December 2026 | November 2026 |
| Stars on GitHub | 66 | 330 | 59 |
| Downloads on crates.io | 643,000 | 251,000 | 364,000 |
| Published crates that depend on it | `cnidarium` and `penumbra-sdk-app` (Penumbra), `tari_core` (Tari), `sov-db` and `sov-state` (Sovereign SDK) | `zidecar`. Its README says development is funded by Sovereign Labs | `ckb-sdk` (Nervos), `hyli-contract-sdk` |
| Repositories on GitHub that depend on it | 146, among them Penumbra, Tari, Citrea and Quilibrium | 7 | 445 |
| Sovereign SDK, the one project that has used both | `stable` and `main` branches: `jmt` 0.8.0 | `dev` and `nightly` branches: `nomt` 1.0.5 | |
| Running in production | Yes: Penumbra, Tari | None that could be confirmed | Not checked |

No audited Solidity library checks any of the three formats. OpenZeppelin's
`MerkleProof` and Solady's `MerkleProofLib` hash each pair in sorted order,
which none of these trees do. Whichever tree is chosen, the Vault needs its own
verifier, about twenty lines for a path proof.

### Defects fixed upstream after `nomt` 1.0.5

Looked up on 9 December 2026. Every measurement in this record used 1.0.5, the
latest release.

| Pull request | Merged | What it fixes |
| --- | --- | --- |
| 965 | 29 October 2026 | The witness key list with several commit threads. Reproduced here |
| 997, "audit high fixes" | 30 November 2026 | Four defects it marks Critical and five it marks High, from an audit of `master` on 23 November 2026 |

Of these ten fixes, the lines removed are still in the 1.0.5 source in full
for eight and in part for one; the tenth only adds code. That is a comparison
of text. Only the first defect was reproduced here.

Three of the audit fixes concern a node set up as proposed, by the pull
request's own description:

- **Wrong root after a crash.** A crash between two steps of a commit could
  leave an old tree node in place: after reopening, the root was wrong while
  every value was right. The start-up check of "Two stores" would stop such a
  node, because the log does not know that root.
- **Keys that read as absent.** With two or more commit threads, when leaves
  of the value store merge, keys the commit had not touched could read as
  absent afterwards.
- **Damaged branch nodes** in the value store when a node is rebuilt with
  another key prefix.

The others need rollback (off here), values large enough to overflow a page,
or concern error handling and thread use.

The tests in this record overwrite values of one fixed size and never delete,
so they do not reach merging leaves or pages that empty. Passing them says
nothing about these defects.

### Considered and not measured: Merkle-Patricia trie

Ethereum's own trie is the one option where both sides exist as libraries:
`alloy-trie` in Rust and `TrieProof.sol` in OpenZeppelin Contracts 5.7.0. It
was not measured. `alloy-trie` computes a root from all leaves in sorted order
and does not keep a tree that can be updated in place, so a checkpoint would
walk every account. Its 16-way nodes also make proofs several times larger than
a binary path.

## Decision

Use **`nomt`** with keccak-256. An account's key is `keccak256(address)`.
Accounts and the tree live in `nomt`. The batch log and everything else stay
in RocksDB.

Not on 1.0.5. M1 builds on a release that contains upstream pull requests 965
and 997. Until one exists, it pins `master` at commit `85a29344`, the one
tested under "`nomt` at the `master` commit that M1 pins".

- **On L1 the two path formats cost the same.** Same path length, 11.5 and
  11.2 thousand gas. Contract cost does not separate `jmt` from `nomt`.
- **The proof format is what cannot be changed later, and `nomt`'s is the
  better one to be bound to.** The library hands out the sibling hashes a
  contract needs. Checking a proof takes about half the keccak calls. There is
  one proof for many accounts, with a check from old root to new root, which is
  what a prover of a batch needs: 16 to 27 keccak calls per changed account
  against 74 for `jmt`, on 100,000 accounts. The checking code builds without
  `std`, so any RISC-V zkVM can run it; `jmt` needs one that offers `std`,
  which SP1 and RISC Zero do. With `jmt` the contract proof would depend on
  the layout of a private field of the crate.
- **`nomt` uses the cores a validator has.** The two are level on one thread
  up to 10,000 changed accounts. With four workers on 100,000 accounts, `nomt`
  was 1.8 times faster at 10,000 changed accounts and 2.6 times at 50,000,
  where `jmt` took 860 ms of the one-second interval.
- **A second store did not turn out to be a problem.** Accounts in `nomt` and
  the log in RocksDB recovered from 40 kills with no coordination between them.
  The replay it relies on is needed for a cold start anyway.
- **`nomt` is actively maintained.** `jmt` has been quiet since January 2026.
- The Nervos tree is not used: no release since 2022, C code in every build,
  and a proof format that needs an interpreter in the contract.

What this choice costs:

- **Two storage engines to run.** `nomt`'s page table is sized up front, and
  on Linux it runs only where io_uring is allowed.
- **No older roots.** A node that serves exit proofs keeps a second `nomt`
  database at the root L1 holds and moves it forward when L1 accepts a batch.
  This was not built or tested here. `jmt` would do it with kept versions.
- **No state sync helper.** A new node receives the accounts as a snapshot and
  rebuilds the tree. Filling one million accounts took 12 seconds here.
- **Far fewer users than `jmt`**, and no production deployment that could be
  confirmed. `nomt` is also a storage engine, which is where an immature
  library does the most damage. What limits the damage here is that a node's
  database can always be rebuilt from the log.
- **The latest release has known defects in the storage engine**, listed under
  "Defects fixed upstream after `nomt` 1.0.5". They are fixed on `master`, by
  an audit and by fuzzing, which is the work a young storage engine needs. It
  also means that work was still finding data-loss defects in November 2026.
- **It departed from the architecture document**, which wrote state, root and
  log cut together. Its storage section was rewritten on 9 December 2026 as
  separate writes and a replay.

`jmt` is the fallback. The contract verifier has the same shape for both, so a
switch changes two hash rules in the contract, but it is still a new state
format.

## Open points

1. **Gate before mainnet.** `nomt` stays only if, by the time the format is
   frozen, it runs in production somewhere we can point to (Sovereign SDK's
   stable branch would count), a release contains the audit fixes, and points
   2 and 3 below have passed. Otherwise switch to `jmt` while the testnet can
   still be reset.
2. **Repeat one million and ten million accounts on validator hardware**, with
   one to sixteen workers. The run here was short of memory and one
   configuration did not finish. M1-ENG-02.
3. **Power cut.** The crash test kills the process, which leaves the operating
   system to finish the writes. Test with a machine that loses power, or with a
   fault-injecting file system, using the churn workload.
4. **io_uring is a requirement.** `nomt` does not start without it. The
   deployment has to allow it in containers, and the node has to check for it
   at start-up. M0-OPS-02.
5. **The database at the L1 root** for exit proofs: design and test it with the
   access node.
6. **Measure the batch proof in a zkVM** before the format is frozen for
   mainnet. The plan names SP1; that choice is open. The counts under
   "Checking a batch against the old root" cover the tree only. The guest also
   checks signatures and runs the engine, and those were not measured.
7. **Table size.** Choose the bucket count for the expected number of accounts
   and write down how to grow it.
8. **The Vault verifier is our code.** It is small, but it guards withdrawals
   and belongs in the contract audit.
9. **Account index.** The architecture document maps each account to a tree
   index. The tree key is the hash of the address, so the tree does not need
   the index. M1-ENG-02 decides whether anything else does.
10. **The witness key list of `nomt` 1.0.5.** Do not read it; match keys to
    paths by prefix. Run `witness` again on the release that contains pull
    request 965.
11. **Damaged files.** Change bytes in the files of `nomt` and of the log and
    see whether each notices. Not done.
12. **A full disk** under either store. Not done.
13. **A log of hundreds of GiB, and the two stores on separate disks**, on
    validator hardware. Not measured.

## Reproduce

```sh
cd validator-node/spikes/state-tree
cargo build --release

# 10,000 accounts, each candidate in its own process
for c in jmt-rocksdb jmt-mem nomt smt-mem; do ./target/release/spike-state-tree $c; done

# nomt with 1, 2 and 4 commit workers
for w in 1 2 4; do NOMT_COMMIT_WORKERS=$w ./target/release/spike-state-tree nomt; done

# Same state, different commits, same root
./target/release/spike-state-tree determinism

# 100,000 accounts (about 0.5 GiB of memory per run)
./target/release/spike-state-tree jmt-rocksdb 100000
for w in 1 2 4; do NOMT_COMMIT_WORKERS=$w ./target/release/spike-state-tree nomt 100000; done

# Accounts in nomt, log in RocksDB, 40 kills, with each workload
./target/release/spike-state-tree crash-test target/bench-data 40 overwrite
./target/release/spike-state-tree crash-test target/bench-data 40 churn

# The node started on stores of different age, or with one missing
./target/release/spike-state-tree mismatch-test

# Size of nomt over 800 checkpoints; a RocksDB log grown to 8 GiB
./target/release/spike-state-tree nomt-growth
./target/release/spike-state-tree log-growth target/bench-data 8

# nomt with io_uring refused
systemd-run --user --wait --pipe -p SystemCallFilter=~io_uring_setup \
  -p SystemCallErrorNumber=EPERM -p WorkingDirectory=$PWD \
  $PWD/target/release/spike-state-tree nomt

# The same tests on nomt master: in Cargo.toml replace the nomt version with
#   git = "https://github.com/thrumdev/nomt", rev = "85a29344fe79580c95e53ae4cae305cf28a349db"

# A batch checked from old root to new root, as a zkVM guest would.
# The second line shows the witness key list with one and two commit threads.
./target/release/spike-state-tree witness 100000
for w in 1 2; do NOMT_COMMIT_WORKERS=$w ./target/release/spike-state-tree witness; done

# Storage with every jmt version kept
JMT_KEEP_VERSIONS=1 ./target/release/spike-state-tree jmt-rocksdb

# Proof check without std
for lib in jmt nomt smt; do
  cargo build -p spike-state-tree-verify-nostd --features $lib \
    --target riscv32imac-unknown-none-elf
done

# One million accounts, and proofs for the contract test.
# Needs about 1 GiB of free memory per run; run one at a time.
V=../../../contracts/test/vectors
./target/release/spike-state-tree jmt-rocksdb 1000000 target/bench-data $V/state_proof_jmt.json
./target/release/spike-state-tree nomt 1000000 target/bench-data $V/state_proof_nomt.json

cd ../../../contracts && forge test --match-path test/spike/StateProof.t.sol --gas-report
```
