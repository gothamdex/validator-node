# validator-node

> **Under active development.** Not ready to run. Not audited. Do not use with real funds.

Validator node for GothamDEX, a perpetual and spot exchange that matches orders
off-chain and settles on Ethereum L1.

Orders are signed by user wallets (EIP-712). A committee of validators agrees on
the order of each micro-batch, every validator runs the same deterministic
engine, and a batch header with the new state root is posted to Ethereum every
block. Anyone can re-run the engine from batch data and challenge an incorrect
root on L1.

## Workspace

| Crate | Purpose |
| --- | --- |
| `crates/types` | Shared types, EIP-712 messages, test vectors |
| `crates/engine` | Deterministic state transition function |
| `crates/state` | Account index, Merkle tree, persistence |
| `crates/consensus` | BLS keys and the committee's certificates |
| `crates/bft` | The committee's consensus instances on Malachite: types, keys, peers, storage of decisions |
| `crates/wire` | JSON forms of the requests taken over HTTP, shared with the access node |
| `crates/verifier` | Replay of the exchange from batch data; `verifier` binary that checks every batch posted to L1 |
| `crates/node` | `validator-node` binary |
| `spec/` | Public format specifications |

## Status

Under active development: the team is still updating this repository, and
setup and build instructions will be added once it is ready. Not audited. Do
not use with real funds.

## License

Apache-2.0
