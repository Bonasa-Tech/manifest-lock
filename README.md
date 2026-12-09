# Manifest Lock

Permanently locked liquidity on Manifest. A lock owns a Manifest seat through a
PDA, deposits tokens into it, and places them as `Reverse` orders. Nothing can
ever withdraw or cancel them, with one exception that can't touch anyone's
exit: `Sweep` pays out floor bids that the whole circulating supply could
never sell into (see below). Nobody else can sign for the PDA.

Launchbook uses it for every launch (for memecoins, 99% of supply as 100 asks),
but the program itself is general. A lock can hold any token pair Manifest
trades, classic SPL Token or Token-2022 on either side (so tokenized stocks or
stables like PYUSD can be the quote), any share of supply, up to 128 levels of any size, asks and/or bids (a locked
quote "floor"), with a reverse spread from 0.1% to 10%. A market can carry any
number of locks.

Program id: `mLCzffjGP4UsUKEhfHND16dZUdJLwZv3LWAR55SwU6D` (mainnet, upgradeable:
see [Security](#security)).

## The guarantee

The vault PDA `["vault", lock]` is the Manifest trader. The program signs for
it only in these places, all with Manifest's or the token program's own
instruction builders (`src/processor.rs`):

| Instruction | Where | Effect |
|---|---|---|
| `ClaimSeat` | `Fund` | the vault takes its seat |
| `Deposit` | `Fund` | tokens move **into** the seat |
| `BatchUpdate`, no cancels | `PlaceLevels` | stored levels are placed |
| `BatchUpdate`, cancels + at most one re-placed bid | `Sweep` | surplus bids are cancelled; the bid where cover runs out is trimmed |
| `Withdraw` (quote) | `Sweep` | idle quote moves to the vault's quote account |
| `TransferChecked` ×2 (quote) | `Sweep` | half to the creator, half to the fee wallet |

There is no other withdrawal or cancel, no close and no authority change. The
only other signed call is the system program's `create_account` for the lock
account, signed with the lock seeds. Funds in a lock leave only by being traded
against its orders, or as surplus quote through `Sweep`.

**Sweep.** Every fill of a lock's order flips into a new reverse order, so
the lock keeps the spread: over time its floor bids grow beyond what the
tokens outside the lock could ever fill. `Sweep` pays out that surplus and
nothing else. It can be sent at any time after sealing, only by the lock's
creator or `FEE_WALLET` (`LBKQ5db8PtZD9SiMqa5khZTCUo6fUKXtTtV7TCCuWiv`).
The quote locked at funding (`quote_locked`: a ladder's bid levels, plus any
surplus deposited) is the creator's floor and is never surplus: a sweep
always leaves at least that much quote in the lock. It's an amount, not a
set of prices; the floor's bids move as they fill and flip, as they always
do. It also refuses while the base mint still has a mint
authority (checked at sweep time; error 19): supply that could still be
minted could sell into the floor, so no bid is provably surplus until the
authority is revoked. Wrapped SOL (either token program's native mint) counts
as having a live authority: its mint reports a supply of 0 though anyone can
wrap more, so a SOL-base lock can be created, funded and traded, but never
swept, and `Fund` records its base as `MINT_AUTHORITY_LIVE`.

1. Circulating supply = the mint's supply minus the lock's own base (free in
   its seat or offered in its asks). The fee wallet's launch share, every
   holder and every other order on the market count as circulating.
2. Walking the vault's bids best price first, it keeps bids until they both
   add up to the circulating supply and hold at least `quote_locked`. The bid
   where that's met is trimmed to just the part needed: cancelled and re-placed as the same reverse order at its
   price, rounded up to the nearest price Manifest can rest (under one part
   in 10^8 above; skipped if that would reach the best ask). Bids below are
   cancelled, lowest first, up to 24 per call (the `Swept` event's `more`
   says to call again).
3. It withdraws the free quote in the seat (the cancelled and trimmed bids,
   plus rounding dust no order can use), less whatever the kept bids fall
   short of `quote_locked` (holders sold into the floor, or more was
   deposited than the ladder needed: that much stays), and sends half to
   the creator's and half to the fee wallet's quote accounts, whatever the
   quote token is. No other destination is accepted.

Selling the entire circulating supply into the lock fills the same bids at
the same prices before and after a sweep (the trimmed one a hair higher), so
no holder's exit gets worse; asks are never touched and base never leaves.
Surplus builds up with volume (about the spread on each round trip) and as
tokens leave circulation for good. Fuzzed in
`fuzz_sweeps_never_reduce_what_holders_can_exit_for`.

**Manifest's reverse-order fee.** Manifest charges the trader of a
`BatchUpdate` that places reverse orders a flat 5,000 lamports, paid to the
market. The vault is that trader, so `PlaceLevels` takes a `payer` (any
signer) and moves just enough SOL into the vault first: the fee, plus the
rent-exempt minimum for a data-less account on the first call. That is a
transfer *into* the vault, signed by the payer; the vault ends every call
holding exactly its rent-exempt minimum.

**Market space.** Manifest grows a market at the trader's expense when it
runs out of free blocks, and after each batch it tops the free list back up
toward five spare blocks. The vault can't pay for that, so `Fund` (paid by
the creator) and `PlaceLevels` (paid by its payer) first send Manifest's
permissionless `Expand` when the market is short. Clients don't need to
pre-expand, and someone using up a market's free blocks can't stall a lock.

**Levels that fill on placement.** Manifest only flips a *resting* reverse
order when it fills; whatever an incoming order fills as a taker just lands
in the trader's seat. For a lock that would leave value idle forever (the
vault never withdraws) and skip the floor a fill should create, and anyone
can trigger it by resting orders before or between placements. So when a
level could fill against the book, `PlaceLevels` places levels one at a time
(at most 3 per call; call again until SEALED) and rests whatever each filled
as the reverse order Manifest would have made: an ask's proceeds as a bid at
its flip price, a bid's tokens as an ask at its flip price. A bid is sized
from its quote budget, not its stored base: it buys whatever the asks at or
below its price offer and rests the rest, spending the whole budget in one
order. (Sized by base, a wall of very cheap asks would fill it far under
budget, and every re-bid of the savings would hit the same wall.) What's left
after that is rounding dust.

**Global orders.** Manifest's global orders are backed just in time from a
per-mint global account, and their makers can withdraw that backing while
the order stays on the book. Trading with one needs that mint's global
accounts in the `BatchUpdate`; without them Manifest fails any order that
could rest (as every level does) the moment it reaches one. So one crossing
global order, backed or not, would block a lock's placement for as long as
it sat there, and before the first placement almost nobody holds the base
to clear it. `PlaceLevels` therefore takes each side's global accounts as
optional trailing accounts and forwards them: a backed global order then
trades like any other (and the fill is rested as above), an unbacked one is
removed by Manifest. Clients should pass every side whose global exists
(Manifest skips one that doesn't): the quote's for asks (SOL and USDC have
globals), the base's for bids. A bid is sized counting only the global asks
Manifest will actually fill (their maker's balance covers the trade). Each
group must be exactly the accounts Manifest derives for its mint, in that
order, or the call fails with `InvalidGlobalAccounts`: the sizing reads the
base group's global, so it has to be the one Manifest trades against.
Placements that trade with global orders cost more compute: up to ~300k CU
for three bid levels, so raise the limit (or place fewer).

**Heap.** The careful path makes up to four Manifest calls per level, and
each allocates on a heap that is never freed. Three levels can outgrow
Solana's default 32KB heap, so clients should request the full 256KB
(`ComputeBudgetInstruction::request_heap_frame(262_144)`, a few CU; the
program's allocator is sized for it). A caller that doesn't can always make
progress with `count = 1`: one level's calls fit in 32KB.

**First placement.** `PlaceLevels` is permissionless, but the *first* one
(which opens the book) is reserved for the creator for 150 slots (~30s at 200ms
slots) after `Fund`. Launchbook sends the creator's dev buy in that same transaction, so
without the window a bot could place the levels itself the moment `Fund`
landed and buy first. After the window anyone may place, so a lock can't be
left unplaced if its creator disappears. This only controls who can place the
lock's levels; it does not (and cannot) stop anyone using the market itself.
Orders resting before the first placement fill against the levels as they go
up, ahead of a dev buy in the same transaction; they pay at least the ladder
price, and those fills still build the floor (see above).

**Residual trust:** the Manifest program's upgrade authority could change
Manifest itself, as for every Manifest market. Until this program is
deployed `--final`, its own upgrade authority could too. Check who holds it on
chain (see [Security](#security)).

## Addresses

| Account | Seeds (program = lock program) |
|---|---|
| lock | `["lock", market, creator, lock_id as u64 LE]` |
| vault (Manifest trader, maker on every fill) | `["vault", lock]` |

## Lifecycle

| # | Instruction | Signer | Status after |
|---|---|---|---|
| 0 | `CreateLock { lock_id, spread, num_levels, levels }` | creator | WRITING, or READY if all levels were given |
| 1 | `WriteLevels { start, levels }` (more levels, before funding) | creator | READY once all are written |
| 2 | `Fund` (claim seat, deposit **all** of the vault's token balances) | creator | LOCKED |
| 3 | `PlaceLevels { count ≤ 25 }` (accounts: lock, vault, market, system, Manifest, payer; then per side, optionally: mint, global, global vault, market vault, token program) | **anyone** (the payer covers Manifest's fee); the first one is the creator's for 150 slots (~30s) after funding | SEALED after the last level |
| 4 | `Sweep` (accounts: lock, vault, market, base mint, quote mint, vault's quote account, market quote vault, creator's and fee wallet's quote accounts, quote token program, system, Manifest, caller) | creator or fee wallet | SEALED (unchanged) |

`Fund` refuses a ladder the vault can't pay for (after any transfer fee), and
a ladder where any bid is priced at or above any ask. Clients send the token
transfer into the vault's token accounts and `Fund` in the same transaction.
`Fund` takes each mint's token program (accounts 10 and 13). It deposits
everything in both of the vault's token accounts, even the quote account of an
asks-only lock: otherwise it would sit outside the seat (and base left there
would be stranded for good: the vault only ever transfers quote, in `Sweep`). `quote_locked` can therefore be above zero for an
asks-only lock (someone sent quote to the vault first). It is not part of the
ladder, but it counts toward the reserve `Sweep` always keeps.

## Token-2022

Both mints may be classic SPL Token or Token-2022. Both are always checked,
even for an asks-only lock: filled asks flip into bids, so the lock ends up
holding quote too.

| Extension | Base mint | Quote mint |
|---|---|---|
| `PermanentDelegate` (set) | **refused**: it could move the locked supply out of the market | allowed, flagged: trust in the quote's issuer, like a freeze authority (PYUSD, tokenized stocks) |
| `TransferHook` with a program | **refused**: Manifest's transfers carry no hook accounts | **refused** |
| `TransferHook` with no program | allowed; flagged if its authority is live (it could set a hook later and halt trading) | allowed, same flag (PYUSD) |
| `NonTransferable` | **refused** | **refused** |
| `TransferFeeConfig` | allowed, flagged; `base_locked` is net of the fee | allowed, flagged; `quote_locked` is net of the fee |
| `Pausable` | allowed, flagged: its authority can halt trading | allowed, flagged |
| anything else | allowed | allowed |

Flags are recorded at funding, in `flags` (base) and `quote_flags` (quote).

## Lock account layout

All little-endian, `repr(C)`, readable with a byte cast. 248 byte header, then
`num_levels` × 16 byte levels.

| Offset | Field | Type |
|---|---|---|
| 0 | discriminant `6200244660972238220` | u64 |
| 8 | version, status, bump, vault_bump, flags, quote_flags, padding×2 | u8 ×8 |
| 16 | spread (1/100_000) | u32 |
| 20 | num_levels, levels_written, levels_placed | u16 ×3 |
| 26 | padding | 6 |
| 32 | lock_id | u64 |
| 40 | market, creator, vault, base_mint, quote_mint | Pubkey ×5 |
| 200 | base_locked, quote_locked, base_supply | u64 ×3 |
| 224 | created_slot, funded_slot, sealed_slot | u64 ×3 |

Status: 0 WRITING, 1 READY, 2 LOCKED, 3 SEALED.

Flags (`flags` for the base mint, `quote_flags` for the quote), at funding:

| Bit | Meaning |
|---|---|
| 0 | mint authority live |
| 1 | freeze authority live |
| 2 | Token-2022 mint |
| 3 | transfer fee configured (amounts locked are net of it) |
| 4 | pausable |
| 5 | permanent delegate (quote only; refused on the base) |
| 6 | transfer hook authority live, no hook program yet |

Level (16 bytes): `base_atoms u64, price_mantissa u32, price_exponent i8,
is_bid u8, padding×2`.

## Events

`Program data:` lines from this program: 8 byte discriminator
(`sha256("event:<Name>")[..8]`) then the struct.

| Event | Discriminator | Fields |
|---|---|---|
| `LockCreated` | `[244,216,59,77,83,47,61,196]` | lock, market, creator, vault, lock_id u64, spread u32, num_levels u16 |
| `LockFunded` | `[203,142,117,101,170,64,161,123]` | lock, market, vault, base_mint, quote_mint, base_locked u64, quote_locked u64, base_supply u64, flags u8, quote_flags u8 |
| `LevelsPlaced` | `[12,151,138,211,243,28,229,197]` | lock, market, vault, from u16, count u16, levels_placed u16, sealed u8 |
| `Swept` | `[254,138,9,198,192,61,165,135]` | lock, market, creator, circulating u64, covered u64, withdrawn u64, to_creator u64, to_fee_wallet u64, bids_cancelled u16, more u8 |

## For indexers

- **Attribution:** a Manifest `FillLog` whose `maker` is the `vault` of a lock
  account owned by this program is a locked-liquidity fill. `LockCreated`
  gives you the lock→vault mapping, or derive it from the seeds.
- **Locked share:** `base_locked / base_supply` from `LockFunded` (or the lock
  account). Treat the vault as non-circulating when counting holders.
- **Depth:** the ladder is fully described by the lock account's levels and
  `levels_placed`. After a level fills, Manifest places the reverse order at
  `price × (1 − spread)` (ask filled → bid) or `price ÷ (1 − spread)` (bid
  filled → ask); `FillLog.maker_sequence_number` identifies the level. The
  market account is the source of truth at any slot.

## Repository layout

| Path | What |
|---|---|
| `src/lib.rs` | entrypoint, program id, `security.txt` |
| `src/processor.rs` | the five instructions; the guarantee is at the top |
| `src/instruction.rs` | instruction tags, accounts, params and Rust builders |
| `src/state.rs` | lock account layout, seeds, constants |
| `src/events.rs`, `src/error.rs` | events and error codes |
| `tests/lock.rs` | end-to-end tests in `solana-program-test` |
| `tests/fixtures/` | `manifest.so`, dumped from mainnet (not committed) |
| `scripts/fetch-manifest.sh` | dumps the live Manifest program for the tests |

Manifest's crate is a git dependency pinned to one commit (`Cargo.toml`).

## Build and test

Run everything from the repository root. Two toolchains are involved:

- **Host Rust 1.93** (`rust-toolchain.toml`; rustup installs it on first use)
  for `cargo check`, `cargo clippy` and native unit tests.
- **Solana platform-tools v1.57** (Agave 4.2.2's `cargo-build-sbf`) to compile
  the on-chain program. It ships its own Rust and LLVM for the SBF target.

```
# 1. Host checks (no Solana tools needed)
cargo clippy --tests          # compile + lint, tests included
cargo test --lib              # native unit tests

# 2. The Manifest binary the tests run against (read-only RPC, any solana CLI)
scripts/fetch-manifest.sh     # -> tests/fixtures/manifest.so

# 3. Compile the program for the chain
cargo build-sbf --tools-version v1.57 --arch v3
#   -> target/deploy/manifest_lock.so          the deployable program
#   -> target/deploy/manifest_lock-keypair.json  throwaway, generated on first
#      build; the real program keypair is made separately, outside the repo

# 4. Build, then run the end-to-end tests: a local in-process bank loads
#    manifest.so and manifest_lock.so, creates mints and markets, and runs
#    every lock instruction plus the attacks it must refuse
cargo test-sbf --tools-version v1.57 --arch v3
```

`--tools-version v1.57` and `--arch v3` match how Manifest itself is built
and deployed (its `Cargo.toml` and `ci-verifiable-build.yml`). The lock
doesn't have to match Manifest: CPI works between programs built with any
compiler. Matching means one toolchain to trust and Manifest's pinned
verifiable-build image works for both. Install v1.57 into
`~/.cache/solana/v1.57/platform-tools` first: otherwise `cargo-build-sbf` can
fall back to its built-in tools with only a warning.

## Verified build

Releases are built with Manifest's pinned verifiable-build image, so anyone
can check that the deployed program matches this source:

```
solana-verify build --arch v3 --cargo-build-sbf-args="--tools-version v1.57" \
  --base-image solanafoundation/solana-verifiable-build@sha256:12fd4c0a0790f0fc41ef74b0cdb6bccc167ba6137eb1adb749bac649481c86bd \
  --library-name manifest_lock
solana-verify get-executable-hash target/deploy/manifest_lock.so
solana-verify get-program-hash mLCzffjGP4UsUKEhfHND16dZUdJLwZv3LWAR55SwU6D   # must match
```

## Security

Please report vulnerabilities privately to dev@manifest.trade (also the
contact in the program's on-chain `security.txt`), not in public issues or
pull requests.

- **Upgrade authority.** The program is upgradeable. Check who can upgrade it:
  `solana program show mLCzffjGP4UsUKEhfHND16dZUdJLwZv3LWAR55SwU6D`.
- **Reviews.** [`audits/2026-12-sweep-review.md`](audits/2026-12-sweep-review.md)
  (internal, December 2026); earlier review rounds are in the closed pull
  requests. No external audit yet.
