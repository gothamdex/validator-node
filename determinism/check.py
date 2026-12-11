#!/usr/bin/env python3
"""Checks that the determinism rules are in force.

1. Every deterministic crate carries the canonical lint tables and Clippy
   configuration from this directory, byte for byte.
2. The crates that must build without the standard library declare `no_std`.
3. Clippy rejects every fixture module with the lint named on its first line.

Run from anywhere: `python3 determinism/check.py`. Standard library only.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
FIXTURES = HERE / "fixtures"

# Crates whose results must be bit-identical on every machine.
DETERMINISTIC = ["crates/types", "crates/engine", "crates/state"]
# Crates that must also build without the standard library (zkVM guest).
NO_STD = ["crates/types", "crates/engine"]

errors: list[str] = []


def lint_tables(manifest: Path) -> str:
    text = manifest.read_text()
    start = text.find("[lints")
    return text[start:] if start >= 0 else ""


def check_config() -> None:
    lints = (HERE / "lints.toml").read_text()
    clippy = (HERE / "clippy.toml").read_text()
    for crate in [*DETERMINISTIC, "determinism/fixtures"]:
        base = ROOT / crate
        if lint_tables(base / "Cargo.toml") != lints:
            errors.append(
                f"{crate}/Cargo.toml: the [lints] tables must be the last section "
                "and equal determinism/lints.toml"
            )
        conf = base / "clippy.toml"
        if not conf.is_file() or conf.read_text() != clippy:
            errors.append(f"{crate}/clippy.toml: must equal determinism/clippy.toml")


def check_no_std() -> None:
    for crate in NO_STD:
        lib = ROOT / crate / "src" / "lib.rs"
        if "#![no_std]" not in lib.read_text().splitlines():
            errors.append(f"{crate}/src/lib.rs: missing #![no_std]")


def expected_lints() -> dict[str, str]:
    expected = {}
    for path in sorted((FIXTURES / "src").glob("*.rs")):
        if path.name == "lib.rs":
            continue
        first = path.read_text().splitlines()[0]
        prefix = "//! expect: "
        if not first.startswith(prefix):
            errors.append(f"{path.relative_to(ROOT)}: first line must be '{prefix}<lint>'")
            continue
        expected[f"src/{path.name}"] = first[len(prefix):].strip()
    return expected


def check_fixtures() -> None:
    expected = expected_lints()
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(ROOT / "target" / "determinism-fixtures")
    # Lint levels come from the manifest; a global `-D warnings` would only add noise.
    env.pop("RUSTFLAGS", None)
    run = subprocess.run(
        ["cargo", "clippy", "--quiet", "--message-format=json"],
        cwd=FIXTURES,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    fired: dict[str, set[str]] = {}
    for line in run.stdout.splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        message = record.get("message") or {}
        code = (message.get("code") or {}).get("code")
        if record.get("reason") != "compiler-message" or message.get("level") != "error" or not code:
            continue
        for span in message.get("spans", []):
            fired.setdefault(span["file_name"], set()).add(code)
    if not fired:
        errors.append("fixtures: Clippy reported nothing\n" + run.stderr[-2000:])
        return
    for file, lint in expected.items():
        got = fired.get(file, set())
        if lint not in got:
            errors.append(f"fixtures/{file}: expected {lint}, Clippy reported {sorted(got) or 'nothing'}")
    print(f"fixtures: {len(expected)} violations checked")


def main() -> int:
    check_config()
    check_no_std()
    check_fixtures()
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        return 1
    print("determinism rules: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
