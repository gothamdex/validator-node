# 0001. Consensus library: Malachite

- Status: accepted for devnet; to be confirmed on a multi-region devnet (M2)
- Date: 2026-12-09
- Task: M0-NODE-01

## Context

The committee orders micro-batches with a BFT protocol. Project rule: we do
not write consensus ourselves. Two libraries were candidates:

- **Malachite** (`circlefin/malachite`, v0.9.0): Tendermint in Rust.
- **Commonware simplex** (`commonwarexyz/monorepo`, v2026.11.0): Simplex.

The spike had to answer three questions: does a 4-node committee decide well
inside a 200 ms micro-batch, can the committee certificate be a BLS12-381
aggregate that the EVM verifies through EIP-2537, and can a node refuse
peers that are not in the validator registry.

## Measurements

Machine: Intel(R) Core(TM) i5-10210U CPU @ 1.60GHz, 8 threads. All four nodes ran on this one machine over
loopback, so **network delay is zero**: these numbers are the cost of the
library itself, not what a deployed committee will see.

### Malachite, 4 validators

Malachite's own test application (`arc-malachitebft-test-app`), unmodified,
release build, gossipsub over TCP, Ed25519 votes, one-thread runtime.

| Run | Result |
| --- | --- |
| Target height time 200 ms, 60 s | 293 heights, one every 205 ms. Every height decided in round 0 |
| Time from start of height to decision | mean 52 ms; 99th percentile below 113 ms (histogram bucket) |
| Of which: propose / prevote / precommit | mean 29 / 16 / 6 ms |
| Target height time 1 ms (as fast as possible), 30 s | 2415 heights, one every 12.4 ms |

The 200 ms pacing is a built-in parameter (`target_time` in the height
parameters), not something the application has to implement.

### Peer restriction

Five validators were configured. Nodes 0 to 3 did not list node 4 and ran
with `persistent_peers_only = true`. Nodes 0 to 3 logged "Rejecting
connection from non-persistent peer" and kept 3 peers each. Node 4 had 0
peers and stayed at height 1. The network kept deciding, more slowly because
a fifth of the voting power was absent: rounds proposed by node 4 timed out.

Note: the `--persistent-peers-only` flag of the test application's `start`
command had no effect. The setting works when written in the configuration
file.

### BLS12-381 certificate

`spikes/bls-cert` signs a 32-byte message with `blst` for 3 of 4 validators
and aggregates the signatures. A Foundry test in the `contracts` repository
(`test/spike/BlsCert.t.sol`) verifies the certificate with Solady's `BLS`
library on the Prague EVM.

- Scheme: public keys in G1, signatures in G2, hash-to-curve
  `BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_NUL_`. `blst` and Solady agree on
  it without any custom code.
- Rust: 0.42 ms to sign, 1.3 to 1.9 ms to verify the aggregate.
- EVM: about 199,000 gas to verify a 3-of-4 certificate, including reading
  three public keys from storage. The test also rejects another message,
  another signer set and an empty signer set.

### Commonware simplex

Not measured. Its runnable example (`examples/log`) is an interactive
terminal demo; it ran with 4 participants and finalized views, but its
output cannot be turned into a trustworthy latency figure. What the code
review found:

- It ships BLS12-381 multisig and threshold schemes for consensus votes, and
  Solidity verifiers for its certificates (`sol/`, marked alpha).
- It ships post-quantum vote schemes (FN-DSA, ML-DSA).
- Its p2p layer only accepts peers with known keys.
- Versions are now date-based (2026.11.0), no longer 0.0.x.

## Decision

Use **Malachite**.

- It decides in a quarter of the 200 ms budget on one machine, with 12 ms
  per height when unthrottled, so the library is not the bottleneck.
- Pacing, WAL, sync and peer restriction exist and worked in the spike.
- Tendermint has the longest track record of the two protocol families.

The L1 certificate is a BLS aggregate produced next to consensus, not by
replacing Malachite's vote signatures: validators sign the batch header with
BLS and the signatures are aggregated. Malachite's vote extensions are the
intended carrier, so that no extra network round is needed. This is not yet
tested.

## Open points

1. **Wide-area latency is untested.** Tendermint needs three message delays
   to decide. With validators 50 to 100 ms apart this is 150 to 300 ms, so
   a 200 ms cadence may not hold across regions. Measure on the first
   multi-region devnet (M2-NODE-04). If it does not hold, the options are
   closer validators, a longer micro-batch, or Commonware simplex, whose
   blocks follow each other after two message delays.
2. **Vote extensions as BLS carrier** must be proven in M2 before the
   certificate format is frozen.
3. **Rogue-key attacks.** Aggregating public keys is only safe if each
   validator proves possession of its key at registration. The registry
   contract must require it. The spike does not.
4. **libp2p.** Malachite's network layer is rust-libp2p, which the
   architecture document had excluded. Peer restriction covers the stated
   concern; the document is updated to match.
5. **Gas.** The certificate costs about 200,000 gas per batch at 3 signers.
   Key aggregation grows by one G1 addition (a few hundred gas plus a
   storage read) per signer; the pairing cost is constant.

## Reproduce

```sh
# Malachite: 4 validators, 200 ms target
git clone https://github.com/circlefin/malachite && cd malachite/code
cargo build --release -p arc-malachitebft-test-app
B=target/release/malachitebft-test-app
$B testnet --nodes 4 --home /tmp/mnet
for n in 0 1 2 3; do
  MALACHITE__TEST__TARGET_TIME=200ms MALACHITE__LOGGING__LOG_LEVEL=info \
    $B start --validator --home /tmp/mnet/$n &
done
curl -s http://127.0.0.1:29000/metrics | grep malachitebft_core_consensus_time_per_block

# BLS certificate
cd validator-node/spikes/bls-cert
cargo run --release > ../../../contracts/test/vectors/bls_cert.json
cd ../../../contracts && forge test --match-contract BlsCertSpike --gas-report
```
