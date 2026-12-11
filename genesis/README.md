# Genesis files

A network starts from one genesis file: chain, contracts, tokens, markets,
and which shard matches which market. Every node of a network uses the same
file, byte for byte; a node refuses to continue a state made from another.

`devnet.json` is for a local development network on an Anvil chain, without
an oracle: prices are the fixed `devPrice` of each market. The Vault and
inbox addresses in it are placeholders, and the token addresses are those
the mock deployment of the `contracts` repository gives on a fresh Anvil
chain.

Units in `devnet.json`:

| Market | One tick | One lot | `unit` |
| --- | --- | --- | --- |
| BTC-PERP | 1 USD | 0.0001 BTC | 100 |
| ETH-PERP | 0.1 USD | 0.001 ETH | 100 |
| USDT/USDC | 0.0001 USDC | 1 USDT | 100 |

The value of an order in the smallest unit of the settlement token (1e-6
USD) is `price in ticks × quantity in lots × unit`. `bandBps` is chosen so
that every price inside the band fits in the window of prices a book holds.

`USDT/USDC` is a spot market: USDT against the settlement token, with a
taker fee of 0.002 % (`takerFeePpm` 20) and no maker fee. Its margin fields
must still pass the checks of every market, and are not used.

The other fields of a market:

| Field | Meaning |
| --- | --- |
| `initialMarginBps` | Initial margin: the inverse of the highest leverage |
| `tiers` | Higher initial margin for the part of an exposure above each `above` (smallest unit of the settlement token), ascending; may be left out |
| `maintenanceMarginBps` | Positions are liquidated below this share of their value; lower than `initialMarginBps` |
| `markBandBps` | The mark price stays this close to the oracle price; left out: `bandBps` |
| `openInterestCap` | Most lots held long in the market; 0 or left out: no limit |
| `impactNotional` | Order value at which the funding premium is sampled |
| `grid` | The ladder of orders the LP vault keeps in the market; left out: the vault stays out of the market and takes no position over there |
| `spot` | Set for a spot market: `base`, the id of the token it trades against the settlement token, and `lot`, the smallest units of that token in one lot. Left out: the market is a perp. A spot market has no positions, no funding and no stops; an order is taken only when the account holds all of what it spends, and `grid` must be left out |

The fields of `grid`:

| Field | Meaning |
| --- | --- |
| `levels` | Orders on each side, at most 8 |
| `spreadBps` | Distance of the first level from the middle |
| `ratioPct` | Each level is this many hundredths as far as the one before, at least 100 |
| `weightBps` | Share of the vault's capital for the market that one level quotes; all levels of a side together at most the whole |
| `capBps` | The vault's capital for the market, as a share of its equity: the most its position there should be worth |
| `skewBps` | How far the middle moves against the vault's position when that is at the cap |
| `volFactorPct`, `volRefPpm` | The spread widens by `volFactorPct` hundredths for each `volRefPpm` millionths the oracle price has been moving per round; left out: it does not widen |

## The `fees` section

Who pays which fee and where the fees go. Every field may be left out, and
then has the value given here; `devnet.json` leaves the section out.

| Field | Left out | Meaning |
| --- | --- | --- |
| `tiers` | none | Lower fees by what an account traded in the last 14 days, a spot trade counted twice: a list of `volume` (smallest unit of the settlement token) and `discountBps`, both ascending; no tier takes off more than 4000 |
| `referralBps` | 1500 | Share of the taker fee of a referred account that goes to its referrer and back to it; at most 2000 |
| `makerRebateSharePpm` | 5000 | An account that made at least this share of all maker volume of the last 14 days, in millionths, pays no maker fee and gets the rebate; 0: no account does |
| `makerRebatePpm` | 50 | The rebate on a perp trade, in millionths of its value |
| `privateSaleBps`, `privateSaleCap` | 0, 0 | Share of the net fees for the buyers of the private sale, at most 1000, until they were paid the cap in all |
| `daoBps` | 200 | Share of the net fees for the DAO fund |
| `lpBpsFirst`, `lpBpsSecond`, `lpBpsAfter` | 4000, 2500, 1000 | Share of the LP vault of what is left after the two above: in the first 90 days from `mainnetMs`, in the next 90, and after that |
| `validatorsBps`, `validatorsBpsAfterTge` | 3000, 1500 | Share of the net fees for the validators, before and from `tgeMs` |
| `mainnetMs`, `tgeMs` | 0, 0 | Unix milliseconds; 0: not known yet, which counts as before both |
| `ordersPerFill`, `freeOrders`, `spamFee` | 0, 0, 0 | An account may place `ordersPerFill` orders in a day for each fill it had that day and `freeOrders` more; every order beyond costs `spamFee` of the settlement token. `ordersPerFill` 0: no limit |

The net fees are what fills, liquidations and orders that do not trade
paid, less rebates, referrals and the half of each liquidation fee that
goes to the LP vault. What no share above takes is counted for the buyback
fund.

## The `referrals` section

Referrals that accounts signed before the network started. Left out: none.

| Field | Meaning |
| --- | --- |
| `file` | A file next to the genesis file. Each line is one signed `SetReferrer` message in hex, encoded as it is sent to the exchange |
| `hash` | keccak256 of that file |
| `chainId`, `contract` | The EIP-712 domain the messages were signed for |

A line is skipped when it is not such a message or its account did not
sign it for that domain; when an account is in the list twice, its first
line counts. The deadline of a message is not looked at. The accounts of
the list are in the state from the first step on.

## The `l1` section

Without it, a node follows no L1 and seals no batch (as `devnet.json`).
With it, and a node started with the URL of an Ethereum node, deposits and
forced requests are read from L1 and batches are posted there:

| Field | Meaning |
| --- | --- |
| `validatorRegistry`, `forcedQueue` | The two contracts besides `vault` and `inbox` |
| `marketRegistry` | Left out: the markets are only those of this file. Named: markets listed or changed there are applied while the exchange runs |
| `deployBlock` | Block the contracts were deployed in: where reading starts |
| `confirmations` | A block is read once this many blocks are on top of it |
| `pollMs` | Pause between two looks at L1 |
