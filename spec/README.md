# Specifications

Public specifications of the formats that third parties need in order to
rebuild state and verify batches independently:

- EIP-712 message types: [eip712.md](eip712.md)
- micro-batches, certificates, settlement rounds, the table and the batch
  header: [batch.md](batch.md)
- Merkle leaves for accounts, withdrawals and events

How the validators agree among themselves (the committee file, what each
consensus instance decides and what a voter checks) is in
[consensus.md](consensus.md).

Each specification is added together with its test vectors in `crates/types`.

The rules that keep the state transition identical on every machine are in
[determinism.md](determinism.md).
