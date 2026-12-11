# Determinism rules

Every validator, every access node and the zkVM guest must compute the same
state root from the same batches, bit for bit. A single differing byte stops
the committee from signing, and makes a fraud proof impossible to judge.

The rules below apply to the crates that take part in the state transition:
`types`, `engine` and `state`. They do not apply to `consensus` and `node`,
which need clocks, networking and randomness.

## Rules

| Rule | Why | Enforced by |
| --- | --- | --- |
| No `f32` or `f64` | Floating-point results can differ between CPUs, compilers and math libraries | `disallowed_types`, `float_arithmetic`, `default_numeric_fallback` |
| No `HashMap` or `HashSet` | Iteration order is randomized per process. Use `BTreeMap` and `BTreeSet` | `disallowed_types`, `iter_over_hash_type` |
| Checked arithmetic only | Overflow must be an explicit error, never a silent wrap | `arithmetic_side_effects`, `as_conversions`, `overflow-checks = true` in release builds |
| Time comes from batch data | Local clocks differ between machines | `disallowed_types`, `disallowed_methods` |
| No environment access | The result must not depend on the host | `disallowed_methods` |
| No hidden panics | An input that panics would stop every validator at once | `unwrap_used`, `expect_used`, `indexing_slicing`, `panic`, `unimplemented` |
| `types` and `engine` are `no_std` | The compiler itself rejects clocks, files, network, threads and hash maps, in dependencies too | `#![no_std]`, CI build for `riscv32imac-unknown-none-elf` |

Rules that no lint can check, and that reviewers must watch for:

- Do not let `usize` or `isize` reach a hash, a serialized format or a
  consensus-relevant calculation. Their width differs between the 64-bit node
  and the 32-bit zkVM guest. Use fixed-width integers.
- Do not use parallelism where the order of completion can change the result.
- A dependency of a deterministic crate must follow the same rules. The lints
  only check code in this repository.

Lints are the first barrier, not the proof. The proof is the replay test:
the same batches produce the same state root on every machine and
architecture. CI runs the test suite on x86-64 and arm64 for that reason.

## Exceptions

An exception needs a reason in the code, and the reason is reviewed:

```rust
#[expect(clippy::arithmetic_side_effects, reason = "bounded by MAX_LEVELS, checked above")]
```

An `allow` or `expect` without a reason fails CI.

## How it is wired

- `determinism/lints.toml` and `determinism/clippy.toml` are the canonical
  rule set. Each deterministic crate carries a copy: the `[lints]` tables at
  the end of its `Cargo.toml`, and a `clippy.toml` next to it.
- `determinism/fixtures` is a crate that breaks each rule on purpose.
- `python3 determinism/check.py` fails if a crate's copy differs from the
  canonical rule set, if `types` or `engine` is not `no_std`, or if Clippy
  lets any fixture through.

To change a rule: edit the canonical file, copy it into the three crates and
the fixtures, add a fixture for the new rule, and run the check.

To add a deterministic crate: copy both files into it, and add it to
`DETERMINISTIC` in `determinism/check.py`.
