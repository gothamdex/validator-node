// Generates crates/types/vectors/batch.json: micro-batches, certificates,
// settlement rounds, tables and batch headers with their bytes and hashes
// (spec/batch.md). This file encodes them by hand and with viem, without
// the Rust code, so that the Rust tests check one implementation against
// another. Run with `pnpm generate`; the output is deterministic.

import { writeFileSync } from "node:fs";
import { concat, encodeAbiParameters, keccak256, toHex, type Hex } from "viem";
import { privateKeyToAccount } from "viem/accounts";

import { types } from "./eip712-types.ts";

const FORMAT_VERSION = 0;
const ZERO = `0x${"00".repeat(32)}` as Hex;

// ---- byte writer (borsh: little-endian integers, u32 list lengths) ----

class Writer {
  private parts: Uint8Array[] = [];
  private int(bytes: number, value: bigint) {
    const out = new Uint8Array(bytes);
    for (let i = 0; i < bytes; i++) out[i] = Number((value >> BigInt(8 * i)) & 0xffn);
    if (value < 0n || value >> BigInt(8 * bytes) !== 0n) throw new Error(`${value} does not fit ${bytes} bytes`);
    this.parts.push(out);
    return this;
  }
  u8 = (v: number) => this.int(1, BigInt(v));
  u16 = (v: number) => this.int(2, BigInt(v));
  u32 = (v: number) => this.int(4, BigInt(v));
  u64 = (v: bigint) => this.int(8, v);
  u128 = (v: bigint) => this.int(16, v);
  bool = (v: boolean) => this.u8(v ? 1 : 0);
  /** Bytes of a fixed length: written as they are. */
  fixed(hex: Hex, length: number) {
    const raw = Buffer.from(hex.slice(2), "hex");
    if (raw.length !== length) throw new Error(`${hex} is not ${length} bytes`);
    this.parts.push(raw);
    return this;
  }
  address = (v: Hex) => this.fixed(v, 20);
  hash = (v: Hex) => this.fixed(v, 32);
  /** Bytes of any length: a u32 length, then the bytes. */
  blob(hex: Hex) {
    const raw = Buffer.from(hex.slice(2), "hex");
    this.u32(raw.length);
    this.parts.push(raw);
    return this;
  }
  list<T>(items: readonly T[], write: (w: Writer, item: T) => void) {
    this.u32(items.length);
    for (const item of items) write(this, item);
    return this;
  }
  option<T>(value: T | null, write: (w: Writer, value: T) => void) {
    this.u8(value === null ? 0 : 1);
    if (value !== null) write(this, value);
    return this;
  }
  hex = (): Hex => `0x${Buffer.concat(this.parts).toString("hex")}`;
}

const encode = <T>(write: (w: Writer, value: T) => void, value: T): Hex => {
  const w = new Writer();
  write(w, value);
  return w.hex();
};

// ---- user messages ----

type Message = Record<string, string | number | bigint | boolean>;
type PrimaryType = keyof typeof types;
const ACTION_TAG: Record<PrimaryType, number> = {
  Order: 0,
  Cancel: 1,
  CancelAll: 2,
  Withdraw: 3,
  SetReferrer: 4,
  SetReferralSplit: 5,
};

// A message is written field by field in the order of its EIP-712 type.
const writeMessage = (w: Writer, kind: PrimaryType, message: Message) => {
  for (const field of types[kind]) {
    const value = message[field.name];
    switch (field.type) {
      case "address":
        w.address(value as Hex);
        break;
      case "bool":
        w.bool(value as boolean);
        break;
      case "uint8":
        w.u8(value as number);
        break;
      case "uint16":
        w.u16(value as number);
        break;
      case "uint32":
        w.u32(value as number);
        break;
      case "uint64":
        w.u64(value as bigint);
        break;
      case "uint128":
        w.u128(value as bigint);
        break;
      default:
        throw new Error(`no encoding for ${(field as { type: string }).type}`);
    }
  }
};

type SignedAction = { auth: number; sigScheme: number; kind: PrimaryType; message: Message; signature: Hex };
const writeSignedAction = (w: Writer, a: SignedAction) => {
  w.u8(a.auth).u8(a.sigScheme).u8(ACTION_TAG[a.kind]);
  writeMessage(w, a.kind, a.message);
  w.blob(a.signature);
};

// ---- objects of the shards and of the settlement ----

type MicroBatch = { shard: number; start: number; height: bigint; parent: Hex; timeMs: bigint; takesOver: boolean; actions: SignedAction[] };
const writeMicroBatch = (w: Writer, m: MicroBatch) =>
  w.u16(m.shard).u32(m.start).u64(m.height).hash(m.parent).u64(m.timeMs).bool(m.takesOver).list(m.actions, writeSignedAction);

type Ordered = { shard: number; start: number; height: bigint; microBatch: Hex };
const writeOrdered = (w: Writer, o: Ordered) => w.u16(o.shard).u32(o.start).u64(o.height).hash(o.microBatch);

type Executed = { shard: number; start: number; height: bigint; microBatch: Hex; round: bigint; resultRoot: Hex; bookRoot: Hex };
const writeExecuted = (w: Writer, e: Executed) =>
  w.u16(e.shard).u32(e.start).u64(e.height).hash(e.microBatch).u64(e.round).hash(e.resultRoot).hash(e.bookRoot);

type OrderingCert = { ordered: Ordered; signers: Hex; signature: Hex };
const writeOrderingCert = (w: Writer, c: OrderingCert) => {
  writeOrdered(w, c.ordered);
  w.blob(c.signers).fixed(c.signature, 96);
};

type FillCert = { executed: Executed; signers: Hex; signature: Hex };
const writeFillCert = (w: Writer, c: FillCert) => {
  writeExecuted(w, c.executed);
  w.blob(c.signers).fixed(c.signature, 96);
};

type Command =
  | { kind: "Split"; from: number; markets: number[] }
  | { kind: "Voters"; shard: number; voters: Hex[] }
  | { kind: "Reset"; shard: number; voters: Hex[] }
  | { kind: "SettlementVoters"; voters: Hex[] };
const writeAddress = (w: Writer, a: Hex) => w.address(a);
const writeMarket = (w: Writer, m: number) => w.u32(m);
const writeCommand = (w: Writer, c: Command) => {
  switch (c.kind) {
    case "Split":
      return w.u8(0).u16(c.from).list(c.markets, writeMarket);
    case "Voters":
      return w.u8(1).u16(c.shard).list(c.voters, writeAddress);
    case "Reset":
      return w.u8(2).u16(c.shard).list(c.voters, writeAddress);
    case "SettlementVoters":
      return w.u8(3).list(c.voters, writeAddress);
  }
};

type Round = {
  number: bigint;
  parent: Hex;
  timeMs: bigint;
  reserve: OrderingCert[];
  settle: FillCert[];
  command: Command | null;
  table: Hex;
};
const writeRound = (w: Writer, r: Round) =>
  w
    .u64(r.number)
    .hash(r.parent)
    .u64(r.timeMs)
    .list(r.reserve, writeOrderingCert)
    .list(r.settle, writeFillCert)
    .option(r.command, writeCommand)
    .hash(r.table);

type Seat = { from: bigint; start: number; voters: Hex[] };
const writeSeat = (w: Writer, s: Seat) => w.u64(s.from).u32(s.start).list(s.voters, writeAddress);
type MarketHome = { market: number; shard: number };
type Move = { markets: number[]; from: number; to: number; goneFrom: bigint };
type Table = { version: bigint; settlement: Seat[]; shards: Seat[][]; markets: MarketHome[]; moving: Move | null };
const writeTable = (w: Writer, t: Table) =>
  w
    .u64(t.version)
    .list(t.settlement, writeSeat)
    .list(t.shards, (w2, seats) => w2.list(seats, writeSeat))
    .list(t.markets, (w2, h) => w2.u32(h.market).u16(h.shard))
    .option(t.moving, (w2, m) => w2.list(m.markets, writeMarket).u16(m.from).u16(m.to).u64(m.goneFrom));

// ---- ids ----

const KIND = { MicroBatch: 1, Ordered: 2, Executed: 3, Round: 4, Table: 5 } as const;
type Deployment = { chainId: bigint; inbox: Hex };
const id = (d: Deployment, kind: keyof typeof KIND, encoded: Hex): Hex =>
  keccak256(
    concat([toHex("GothamDEX"), new Writer().u32(FORMAT_VERSION).u8(KIND[kind]).u64(d.chainId).address(d.inbox).hex(), encoded]),
  );

// ---- batch header ----

const headerType = [
  {
    type: "tuple",
    components: [
      { name: "batchId", type: "uint64" },
      { name: "epoch", type: "uint64" },
      { name: "engineVersion", type: "uint32" },
      { name: "round", type: "uint64" },
      { name: "prevStateRoot", type: "bytes32" },
      { name: "stateRoot", type: "bytes32" },
      { name: "accountsRoot", type: "bytes32" },
      { name: "shardRoots", type: "bytes32[]" },
      { name: "dataRoot", type: "bytes32" },
      { name: "eventsRoot", type: "bytes32" },
      { name: "withdrawalsRoot", type: "bytes32" },
      { name: "pricesRoot", type: "bytes32" },
      { name: "depositCount", type: "uint64" },
      { name: "depositQueueHash", type: "bytes32" },
      { name: "forcedCount", type: "uint64" },
      { name: "forcedQueueHash", type: "bytes32" },
      {
        name: "totalLiabilities",
        type: "tuple[]",
        components: [
          { name: "token", type: "address" },
          { name: "amount", type: "uint128" },
        ],
      },
    ],
  },
] as const;
const SIGNING_TAG = `GothamDEX BatchHeader v${FORMAT_VERSION}`;

// ---- sample data ----

// Test keys derived from public labels. They hold no funds and must never be
// used outside these vectors.
const key = (label: string) => privateKeyToAccount(keccak256(toHex(`gothamdex test vector key: ${label}`)));
const alice = key("alice");
const bob = key("bob");
const voters = ["validator 0", "validator 1", "validator 2", "validator 3"].map((l) => key(l).address as Hex);
const newVoters = ["validator 4", "validator 5", "validator 6", "validator 7"].map((l) => key(l).address as Hex);

// Placeholder addresses: the contracts are not deployed yet.
const vault = "0x00000000000000000000000000000000000d0e0f";
const deployment: Deployment = { chainId: 11155111n, inbox: "0x00000000000000000000000000000000001b0c0d" };
const userDomain = { name: "GothamDEX", version: "1", chainId: Number(deployment.chainId), verifyingContract: vault } as const;
const USDC = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
const USDT = "0xdAC17F958D2ee523a2206206994597C13D831ec7";

const who = (a: typeof alice) => ({ account: a.address, signer: a.address });
const sign = async (signer: typeof alice, kind: PrimaryType, message: Message): Promise<SignedAction> => ({
  auth: 0,
  sigScheme: 0,
  kind,
  message,
  signature: await signer.signTypedData({ domain: userDomain, types, primaryType: kind, message } as Parameters<
    typeof signer.signTypedData
  >[0]),
});

const actions = [
  await sign(alice, "Order", { ...who(alice), market: 3, isBuy: true, price: 345012n, qty: 1500n, flags: 1, nonce: 1n, epoch: 0, deadline: 1800000000n }),
  await sign(bob, "Order", { ...who(bob), market: 3, isBuy: false, price: 345012n, qty: 700n, flags: 4, nonce: 9n, epoch: 2, deadline: 1800000000n }),
  await sign(alice, "Cancel", { ...who(alice), nonce: 1n }),
  await sign(bob, "CancelAll", { ...who(bob), newEpoch: 3, deadline: 1800000000n }),
  await sign(alice, "Withdraw", { ...who(alice), token: USDC, amount: 2n ** 100n + 5n, to: bob.address, nonce: 2n, deadline: 1800000000n }),
  await sign(bob, "SetReferrer", { ...who(bob), referrer: alice.address, nonce: 10n, deadline: 1800000000n }),
  await sign(alice, "SetReferralSplit", { ...who(alice), referrerShareBps: 2500, nonce: 3n, deadline: 1800000000n }),
];

// The BLS signatures are placeholders, not points of the curve: these
// vectors fix the bytes, not the signature scheme.
const blsPlaceholder = (byte: string) => `0x${byte.repeat(96)}` as Hex;

const first: MicroBatch = { shard: 0, start: 0, height: 1n, parent: ZERO, timeMs: 1796860800000n, takesOver: false, actions };
const firstId = id(deployment, "MicroBatch", encode(writeMicroBatch, first));
const second: MicroBatch = { shard: 0, start: 0, height: 2n, parent: firstId, timeMs: 1796860800200n, takesOver: false, actions: [] };
const takeOver: MicroBatch = {
  shard: 1,
  start: 0,
  height: 1n,
  parent: ZERO,
  timeMs: 1796860805000n,
  takesOver: true,
  actions: [actions[1]],
};

// The shard was reset after height 1: height 2 is decided again, with a new count.
const afterReset: MicroBatch = { ...second, start: 1, timeMs: 1796860809000n };

const ordered: Ordered = { shard: 0, start: 0, height: 1n, microBatch: firstId };
const executed: Executed = {
  shard: 0,
  start: 0,
  height: 1n,
  microBatch: firstId,
  round: 2n,
  resultRoot: keccak256(toHex("result of the first micro-batch")),
  bookRoot: keccak256(toHex("books of shard 0 after height 1")),
};
// 3 of 4 voters: voters 0, 1 and 2.
const orderingCert: OrderingCert = { ordered, signers: "0x07", signature: blsPlaceholder("b1") };
// 11 of 16 voters: two bytes, the first voter in the lowest bit of the first.
const fillCert16: FillCert = { executed: { ...executed, shard: 1 }, signers: "0xff07", signature: blsPlaceholder("b2") };
const fillCert: FillCert = { executed, signers: "0x0e", signature: blsPlaceholder("b3") };

const commands: Command[] = [
  { kind: "Split", from: 0, markets: [2, 3] },
  { kind: "Voters", shard: 1, voters: [voters[0], voters[1], voters[2], newVoters[0]] },
  { kind: "Reset", shard: 0, voters: newVoters },
  { kind: "SettlementVoters", voters: [...voters, ...newVoters] },
];

const oneShard: Table = {
  version: 0n,
  settlement: [{ from: 1n, start: 0, voters }],
  shards: [[{ from: 1n, start: 0, voters }]],
  markets: [
    { market: 1, shard: 0 },
    { market: 2, shard: 0 },
    { market: 3, shard: 0 },
  ],
  moving: null,
};
const splitting: Table = {
  version: 2n,
  settlement: [{ from: 1n, start: 0, voters }],
  shards: [
    [
      { from: 1n, start: 0, voters },
      // After a reset: the count of resets goes up with the new voters.
      { from: 40n, start: 1, voters: [voters[0], voters[1], voters[2], newVoters[0]] },
    ],
    [{ from: 1n, start: 0, voters }],
  ],
  markets: [
    { market: 1, shard: 0 },
    { market: 2, shard: 1 },
    { market: 3, shard: 1 },
  ],
  moving: { markets: [2, 3], from: 0, to: 1, goneFrom: 18n },
};
const tableId = (t: Table) => id(deployment, "Table", encode(writeTable, t));

const roundOne: Round = { number: 1n, parent: ZERO, timeMs: 1796860800100n, reserve: [orderingCert], settle: [], command: null, table: tableId(oneShard) };
const roundOneId = id(deployment, "Round", encode(writeRound, roundOne));
const roundTwo: Round = {
  number: 2n,
  parent: roundOneId,
  timeMs: 1796860800200n,
  reserve: [],
  settle: [fillCert, fillCert16],
  command: commands[0],
  table: tableId(splitting),
};

const root = (label: string) => keccak256(toHex(label));
const stateRoot = (accountsRoot: Hex, shardRoots: Hex[]) =>
  keccak256(encodeAbiParameters([{ type: "bytes32" }, { type: "bytes32[]" }], [accountsRoot, shardRoots]));
const header = (h: {
  batchId: bigint;
  epoch: bigint;
  engineVersion: number;
  round: bigint;
  prevStateRoot: Hex;
  shards: number;
  depositCount: bigint;
  forcedCount: bigint;
  totalLiabilities: { token: Hex; amount: bigint }[];
}) => {
  const accountsRoot = root(`accounts after batch ${h.batchId}`);
  const shardRoots = Array.from({ length: h.shards }, (_, i) => root(`books of shard ${i} after batch ${h.batchId}`));
  return {
    batchId: h.batchId,
    epoch: h.epoch,
    engineVersion: h.engineVersion,
    round: h.round,
    prevStateRoot: h.prevStateRoot,
    stateRoot: stateRoot(accountsRoot, shardRoots),
    accountsRoot,
    shardRoots,
    dataRoot: root(`data of batch ${h.batchId}`),
    eventsRoot: root(`events of batch ${h.batchId}`),
    withdrawalsRoot: root(`withdrawals of batch ${h.batchId}`),
    pricesRoot: root(`prices after batch ${h.batchId}`),
    depositCount: h.depositCount,
    depositQueueHash: root(`deposit queue at ${h.depositCount}`),
    forcedCount: h.forcedCount,
    forcedQueueHash: root(`forced queue at ${h.forcedCount}`),
    totalLiabilities: h.totalLiabilities,
  };
};
const headerOne = header({ batchId: 1n, epoch: 0n, engineVersion: 1, round: 55n, prevStateRoot: root("genesis state"), shards: 1, depositCount: 0n, forcedCount: 0n, totalLiabilities: [] });
const headerTwo = header({
  batchId: 2n ** 64n - 1n,
  epoch: 12n,
  engineVersion: 2 ** 32 - 1,
  round: 2n ** 40n,
  prevStateRoot: headerOne.stateRoot,
  shards: 3,
  depositCount: 4021n,
  forcedCount: 17n,
  // In ascending order of address.
  totalLiabilities: [
    { token: USDC, amount: 123456789012345n },
    { token: USDT, amount: 2n ** 128n - 1n },
  ],
});

// ---- output ----

/** Integers as decimal strings, like the other vector files. */
const plain = (value: unknown): unknown => {
  if (typeof value === "bigint" || typeof value === "number") return value.toString();
  if (Array.isArray(value)) return value.map(plain);
  if (value !== null && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, plain(v)]));
  return value;
};

const withId = <T>(name: string, kind: keyof typeof KIND, write: (w: Writer, v: T) => void, value: T) => {
  const encoded = encode(write, value);
  return { name, value: plain(value), encoded, id: id(deployment, kind, encoded) };
};
const bytesOnly = <T>(name: string, write: (w: Writer, v: T) => void, value: T) => ({ name, value: plain(value), encoded: encode(write, value) });

const headerVector = (name: string, h: ReturnType<typeof header>) => {
  const encoded = encodeAbiParameters(headerType, [h]);
  const hash = keccak256(encoded);
  return {
    name,
    header: plain(h),
    // The liabilities again as two lists, which Foundry reads more easily.
    liabilityTokens: h.totalLiabilities.map((l) => l.token),
    liabilityAmounts: h.totalLiabilities.map((l) => l.amount.toString()),
    encoded,
    hash,
    signingDigest: keccak256(
      encodeAbiParameters(
        [{ type: "bytes32" }, { type: "uint256" }, { type: "address" }, { type: "bytes32" }],
        [keccak256(toHex(SIGNING_TAG)), deployment.chainId, deployment.inbox, hash],
      ),
    ),
  };
};

const out = {
  description:
    "Micro-batches, certificates, settlement rounds, tables and batch headers with their bytes and hashes (spec/batch.md). Integers are decimal strings. The BLS signatures are placeholders, not valid signatures. Generated by tools/vectors/batch.ts; do not edit by hand.",
  formatVersion: FORMAT_VERSION.toString(),
  deployment: plain(deployment),
  userDomain: plain(userDomain),
  microBatches: [
    withId("first micro-batch of shard 0, one message of every kind", "MicroBatch", writeMicroBatch, first),
    withId("empty micro-batch with a parent", "MicroBatch", writeMicroBatch, second),
    withId("the same height after a reset of the shard", "MicroBatch", writeMicroBatch, afterReset),
    withId("first micro-batch of a new shard, taking its markets over", "MicroBatch", writeMicroBatch, takeOver),
  ],
  ordered: [withId("order of the first micro-batch", "Ordered", writeOrdered, ordered)],
  executed: [withId("result of the first micro-batch", "Executed", writeExecuted, executed)],
  orderingCerts: [bytesOnly("3 of 4 voters", writeOrderingCert, orderingCert)],
  fillCerts: [bytesOnly("3 of 4 voters", writeFillCert, fillCert), bytesOnly("11 of 16 voters", writeFillCert, fillCert16)],
  commands: commands.map((c) => bytesOnly(c.kind, writeCommand, c)),
  tables: [withId("one shard", "Table", writeTable, oneShard), withId("two shards, a move under way", "Table", writeTable, splitting)],
  rounds: [
    withId("first round, reserves for one micro-batch", "Round", writeRound, roundOne),
    withId("round that settles two shards and splits a shard", "Round", writeRound, roundTwo),
  ],
  headerSigningTag: SIGNING_TAG,
  headers: [headerVector("one shard, no liabilities", headerOne), headerVector("three shards, two tokens, largest numbers", headerTwo)],
};

const path = new URL("../../crates/types/vectors/batch.json", import.meta.url);
writeFileSync(path, `${JSON.stringify(out, null, 2)}\n`);
console.log(`wrote ${path.pathname}`);
