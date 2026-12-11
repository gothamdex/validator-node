// Generates crates/types/vectors/eip712.json: EIP-712 messages signed with
// viem. The Rust tests in crates/types check that they hash and verify to the
// same values. Run with `pnpm generate`; the output is deterministic.

import { writeFileSync } from "node:fs";
import { hashDomain, hashStruct, hashTypedData, keccak256, toHex } from "viem";
import { privateKeyToAccount } from "viem/accounts";

import { types } from "./eip712-types.ts";

type PrimaryType = keyof typeof types;

const eip712Domain = [
  { name: "name", type: "string" },
  { name: "version", type: "string" },
  { name: "chainId", type: "uint256" },
  { name: "verifyingContract", type: "address" },
] as const;

// Test keys derived from public labels. They hold no funds and must never be
// used outside these vectors.
const alice = privateKeyToAccount(keccak256(toHex("gothamdex test vector key: alice")));
const bob = privateKeyToAccount(keccak256(toHex("gothamdex test vector key: bob")));

// Placeholder contract addresses: the Vault is not deployed yet.
const sepolia = {
  name: "GothamDEX",
  version: "1",
  chainId: 11155111,
  verifyingContract: "0x00000000000000000000000000000000000d0e0f",
} as const;
const mainnet = { ...sepolia, chainId: 1, verifyingContract: "0x1111111111111111111111111111111111111111" } as const;

const U32_MAX = 2 ** 32 - 1;
const U64_MAX = 2n ** 64n - 1n;
const U128_MAX = 2n ** 128n - 1n;
const USDC = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";

type Case = {
  name: string;
  domain: typeof sepolia | typeof mainnet;
  signer: typeof alice;
  primaryType: PrimaryType;
  message: Record<string, string | number | bigint | boolean>;
};

const who = (a: typeof alice) => ({ account: a.address, signer: a.address });

const cases: Case[] = [
  {
    name: "order: post-only buy",
    domain: sepolia,
    signer: alice,
    primaryType: "Order",
    message: { ...who(alice), market: 3, isBuy: true, price: 345012n, qty: 1500n, flags: 1, nonce: 1n, epoch: 0, deadline: 1800000000n },
  },
  {
    name: "order: reduce-only IOC sell",
    domain: sepolia,
    signer: bob,
    primaryType: "Order",
    message: { ...who(bob), market: 0, isBuy: false, price: 1n, qty: 1n, flags: 6, nonce: 1765238400000n, epoch: 7, deadline: 1765242000n },
  },
  {
    name: "order: every field at its maximum",
    domain: sepolia,
    signer: alice,
    primaryType: "Order",
    message: { ...who(alice), market: U32_MAX, isBuy: true, price: U64_MAX, qty: U64_MAX, flags: 255, nonce: U64_MAX, epoch: U32_MAX, deadline: U64_MAX },
  },
  {
    name: "order: every field zero",
    domain: sepolia,
    signer: alice,
    primaryType: "Order",
    message: { ...who(alice), market: 0, isBuy: false, price: 0n, qty: 0n, flags: 0, nonce: 0n, epoch: 0, deadline: 0n },
  },
  {
    name: "order: same message on another chain and contract",
    domain: mainnet,
    signer: alice,
    primaryType: "Order",
    message: { ...who(alice), market: 3, isBuy: true, price: 345012n, qty: 1500n, flags: 1, nonce: 1n, epoch: 0, deadline: 1800000000n },
  },
  {
    name: "cancel",
    domain: sepolia,
    signer: alice,
    primaryType: "Cancel",
    message: { ...who(alice), nonce: 1n },
  },
  {
    name: "cancel all",
    domain: sepolia,
    signer: bob,
    primaryType: "CancelAll",
    message: { ...who(bob), newEpoch: 8, deadline: 1765242000n },
  },
  {
    name: "withdraw: 250 USDC to self",
    domain: sepolia,
    signer: alice,
    primaryType: "Withdraw",
    message: { ...who(alice), token: USDC, amount: 250000000n, to: alice.address, nonce: 2n, deadline: 1800000000n },
  },
  {
    name: "withdraw: maximum amount to another address",
    domain: sepolia,
    signer: bob,
    primaryType: "Withdraw",
    message: { ...who(bob), token: USDC, amount: U128_MAX, to: alice.address, nonce: U64_MAX, deadline: U64_MAX },
  },
  {
    name: "set referrer",
    domain: sepolia,
    signer: bob,
    primaryType: "SetReferrer",
    message: { ...who(bob), referrer: alice.address, nonce: 3n, deadline: 1800000000n },
  },
  {
    name: "set referral split: two thirds to the referrer",
    domain: sepolia,
    signer: alice,
    primaryType: "SetReferralSplit",
    message: { ...who(alice), referrerShareBps: 6667, nonce: 4n, deadline: 1800000000n },
  },
  {
    name: "set referral split: everything to the referee",
    domain: sepolia,
    signer: alice,
    primaryType: "SetReferralSplit",
    message: { ...who(alice), referrerShareBps: 0, nonce: 5n, deadline: 1800000000n },
  },
  {
    name: "stop: reduce-only IOC sell when the mark price falls",
    domain: sepolia,
    signer: alice,
    primaryType: "Stop",
    message: { ...who(alice), market: 3, isBuy: false, triggerPrice: 330000n, triggerAbove: false, price: 326700n, qty: 1500n, flags: 6, nonce: 6n, epoch: 0, deadline: 1800000000n },
  },
  {
    name: "stop: every field at its maximum",
    domain: sepolia,
    signer: bob,
    primaryType: "Stop",
    message: { ...who(bob), market: U32_MAX, isBuy: true, triggerPrice: U64_MAX, triggerAbove: true, price: U64_MAX, qty: U64_MAX, flags: 255, nonce: U64_MAX, epoch: U32_MAX, deadline: U64_MAX },
  },
  {
    name: "lp deposit: 1000 USDC",
    domain: sepolia,
    signer: alice,
    primaryType: "LpDeposit",
    message: { ...who(alice), amount: 1000000000n, nonce: 7n, deadline: 1800000000n },
  },
  {
    name: "lp withdraw: maximum shares",
    domain: sepolia,
    signer: bob,
    primaryType: "LpWithdraw",
    message: { ...who(bob), shares: U128_MAX, nonce: 8n, deadline: 1800000000n },
  },
];

// Integers are written as decimal strings so that no reader loses precision.
const plain = (message: Case["message"]) =>
  Object.fromEntries(
    Object.entries(message).map(([k, v]) => [k, typeof v === "bigint" || typeof v === "number" ? String(v) : v]),
  );

const vectors = [];
for (const c of cases) {
  const typed = { domain: c.domain, types, primaryType: c.primaryType, message: c.message } as Parameters<typeof hashTypedData>[0];
  vectors.push({
    name: c.name,
    domain: c.domain,
    domainSeparator: hashDomain({ domain: c.domain, types: { EIP712Domain: eip712Domain } }),
    primaryType: c.primaryType,
    message: plain(c.message),
    structHash: hashStruct({ data: c.message, primaryType: c.primaryType, types }),
    signingHash: hashTypedData(typed),
    signer: c.signer.address,
    signature: await c.signer.signTypedData(typed),
  });
}

const out = {
  description:
    "EIP-712 messages signed with viem. Integers are decimal strings. Signatures are r ‖ s ‖ v with v 27 or 28. Generated by tools/vectors/eip712.ts; do not edit.",
  types,
  vectors,
};
const path = new URL("../../crates/types/vectors/eip712.json", import.meta.url);
writeFileSync(path, `${JSON.stringify(out, null, 2)}\n`);
console.log(`wrote ${vectors.length} vectors`);
