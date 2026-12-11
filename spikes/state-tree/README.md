# Spike: state tree (M0-ENG-03)

Runs three Merkle tree libraries on the same workload with keccak-256, to choose
the tree that holds account state. The result and the reasoning are in
[spec/decisions/0002-state-tree.md](../../spec/decisions/0002-state-tree.md).

This is measurement code. Nothing here is used by the node.

## What is measured

| Name | Library | Store |
|---|---|---|
| `jmt-rocksdb` | `jmt` 0.12 | RocksDB, synced write per commit |
| `jmt-mem` | `jmt` 0.12 | hash map |
| `nomt` | `nomt` 1.0 | its own files on disk |
| `smt-mem` | `sparse-merkle-tree` 0.6 (Nervos) | the crate's in-memory store |

For each one: time to fill the tree, time to commit a checkpoint that changes
100 to 50,000 accounts, time and size of a proof, time and number of keccak
calls to check it, size of one proof for 1,000 accounts, bytes stored, and peak
memory. `witness` adds the check a dispute proof needs, from the old root to
the new one, for `nomt` and `jmt`.

Accounts are keyed by `keccak256(address)`. The leaf is 128 bytes of filler;
the real account layout belongs to M1-ENG-02.

## Run

```sh
cargo build --release

# One candidate, 10,000 accounts (the default).
./target/release/spike-state-tree jmt-rocksdb

# Arguments: candidate, accounts, data directory, file for contract test vectors.
./target/release/spike-state-tree nomt 1000000 target/bench-data \
    ../../../contracts/test/vectors/state_proof_nomt.json

# Same accounts written in one commit and in many shuffled commits: same root.
./target/release/spike-state-tree determinism

# Accounts in nomt and the batch log in RocksDB, with nothing keeping the two
# in step: kill the node 40 times at random moments, restart it each time,
# then read every account back and compare the root with a fresh database.
# The last argument is the workload: overwrite, or churn (deletes, values that
# change size, key ranges that empty).
./target/release/spike-state-tree crash-test target/bench-data 40 churn

# Start the node on a log and a nomt directory of different age, or with one
# of them missing. It has to replay when it can and refuse when it cannot.
./target/release/spike-state-tree mismatch-test

# How nomt grows over 800 checkpoints, and a RocksDB log grown to 8 GiB:
# append and read times at each size, and nomt checkpoints next to it.
./target/release/spike-state-tree nomt-growth
./target/release/spike-state-tree log-growth target/bench-data 8

# What a dispute proof checks: each library proves a batch of 100 to 5,000
# changed accounts, and its verifier takes the old root to the new one. Prints
# keccak calls, proof bytes and what recording the proof costs a commit.
./target/release/spike-state-tree witness 10000

# Does the proof verifier build without std, as a zkVM guest would need?
for lib in jmt nomt smt; do
    cargo build -p spike-state-tree-verify-nostd --features $lib \
        --target riscv32imac-unknown-none-elf
done
```

Each candidate runs in its own process so that the peak memory it reports is its
own. Data goes to `target/bench-data` and is cleared at the start of a run.

Two environment variables change a run:

| Variable | Effect |
|---|---|
| `NOMT_COMMIT_WORKERS=n` | Threads a `nomt` commit uses. Default 4 |
| `JMT_KEEP_VERSIONS=1` | `jmt` keeps every version instead of only the newest, to show what old roots cost in storage |

One million accounts needs about 1 GiB of free memory for the disk-backed
candidates, and more for the in-memory ones. Run one candidate at a time.

The first build compiles RocksDB from source, which takes several minutes. If
the binding generator cannot find `stdbool.h`, point it at the compiler's
headers:

```sh
BINDGEN_EXTRA_CLANG_ARGS="-I$(dirname "$(find /usr/lib/gcc -name stdbool.h | head -1)")" \
    cargo build --release
```

## Contract side

`contracts/test/spike/StateProof.t.sol` checks proofs written by this program
with a Solidity verifier for each path-proof format, and reports the gas:

```sh
forge test --match-path test/spike/StateProof.t.sol --gas-report
```
