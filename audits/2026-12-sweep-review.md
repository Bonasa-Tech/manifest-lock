# Manifest Lock: security review of the `sweep` branch

| | |
|---|---|
| Date | 2026-12-07 |
| Code reviewed | `manifest-lock`, branch `sweep` at `dcc7266` |
| Fixes applied on | `sweep` at `9dd514f` (one commit later; it fixes L-02) |
| Manifest source read | `Bonasa-Tech/manifest` at `07398e3` (the commit pinned in `Cargo.toml`) |
| Manifest binary tested against | mainnet `MNFSTqtC93rEfYHB6hF82sKdZpUDFWkViLByLd1k1Ms`, dumped 2026-12-06, sha256 `ca1299a13394a7bcc4639b2a4c45333ab57181f273fedbf5831373287315bd27` |
| Toolchain | Solana platform-tools v1.57, `--arch v3` |

## Summary

The review went through all five instructions looking for account
substitution that would let a caller act with someone else's authority, then
through the fund flows of `Sweep` and `PlaceLevels` against Manifest's
matching code.

| ID | Title | Severity | Status |
|---|---|---|---|
| L-01 | `Sweep` pays out the whole floor when the base mint is wrapped SOL | **High** | Fixed in this change (mitigation revised) |
| L-02 | A resting global order blocks `PlaceLevels` and strands a funded lock | **Medium** | Fixed independently in `9dd514f` |
| I-01 | Sweep test helper could replay a cached transaction | Informational (tests only) | Fixed in this change |

No account-substitution or privilege-escalation path was found. The
per-instruction results are in [Account validation](#account-validation).

Both findings were reproduced with tests against the mainnet Manifest binary
at `dcc7266`. While this review was in progress, `9dd514f` landed on `sweep`
and fixed L-02 on its own; this change is rebased onto it and adds only the
fix for L-01. The result passes the full suite (36 integration tests,
including the four fuzz tests at their default rounds).

Severity reflects impact and how hard the bug is to trigger. High: funds
leave a lock in a way the program promises cannot happen. Medium: funds are
frozen or a core function is blocked by an outsider at low cost, without
anyone taking them.

---

## L-01: `Sweep` pays out the whole floor when the base mint is wrapped SOL

**Severity: High.** It breaks the program's central guarantee and moves all
quote above `quote_locked` out of the lock. It is not Critical because it
needs a lock whose base mint is wrapped SOL, and only the lock's creator or
`FEE_WALLET` can send `Sweep`; a third party cannot trigger it and locks with
any other base mint are not affected.

### Background

A filled ask flips into a bid one spread lower, holding what the buyer paid.
Those bids are the lock's floor. `Sweep` is the only instruction that takes
quote out of a lock, and it is meant to take only bids that no token outside
the lock could ever be sold into. It decides that from the base mint's
supply:

```
circulating = base mint supply − base the lock holds (free in its seat + in its asks)
```

It then keeps the vault's best bids until they cover `circulating` base atoms
and hold at least `quote_locked`, cancels the rest, and pays the freed quote
half to the creator and half to `FEE_WALLET`. It refuses while the base mint
still has a mint authority, because supply could then still grow.

### The bug

The calculation assumes the mint's `supply` field counts the tokens that
exist. For wrapped SOL it does not. Wrapping SOL does not mint: the token
program just marks a token account as native and tracks its lamports. The
native mint's `supply` is permanently 0 and it has no mint authority. Both
native mints read this way on mainnet (checked 2026-12-06):

| Mint | Program | `supply` | `mintAuthority` |
|---|---|---|---|
| `So11111111111111111111111111111111111111112` | SPL Token | 0 | none |
| `9pan9bMn5HatX4EJdBwg9VgCa7Uz5HL8N1m5D3NdXejP` | Token-2022 | 0 | none |

So for a lock whose base mint is wrapped SOL, at `dcc7266`:

1. `src/processor.rs:1356-1357` reads `supply = 0` and `mintable = false`, so
   the mint-authority guard passes.
2. `src/processor.rs:1388` computes `circulating = 0.saturating_sub(held) = 0`.
3. `src/processor.rs:1399` keeps a bid only while
   `covered < circulating || kept_quote < reserve`. With `circulating = 0`
   the first half is never true, so a bid is kept only to make up
   `quote_locked`. Every other bid is treated as surplus.
4. The surplus bids are cancelled (24 per call), the quote is withdrawn and
   split between the creator and `FEE_WALLET`.

Nothing earlier stops such a lock from existing. `CreateLock` and `Fund`
accept any Manifest market, and markets with SOL as the base (SOL/USDC, for
example) are ordinary on Manifest. The README says a lock "can hold any token
pair Manifest trades".

### How an adversary triggers it

The adversary is the lock's creator. No special access is needed beyond what
any creator has.

1. Pick a Manifest market whose base mint is wrapped SOL, for example
   SOL/USDC.
2. `CreateLock` with an ask ladder, then `Fund` with wrapped SOL in the
   vault's base account. For an asks-only ladder `quote_locked` is 0. Seal it
   with `PlaceLevels`.
3. Present it as what the program says it is: permanently locked liquidity
   whose sale proceeds become a floor nobody can withdraw.
4. Wait for buyers. Each purchase pays USDC into the lock, which Manifest
   rests as the vault's reverse bids.
5. Send `Sweep`, repeating while the `Swept` event's `more` flag is set.
   Every bid above `quote_locked` is cancelled and paid out. The creator
   receives half of everything buyers ever paid; `FEE_WALLET` receives the
   other half.

Step 5 can be repeated whenever new proceeds accumulate. The creator needs no
co-operation from anyone and no unusual transaction ordering.

Two variations:

- **A lock with bid levels.** `quote_locked` is the quote deposited at
  funding and stays. Everything the lock earns beyond it, which is all the
  proceeds of the locked SOL, is still swept.
- **An honest creator.** `FEE_WALLET` may send `Sweep` on its own. On a
  SOL-base lock it would take half of the creator's sale proceeds, which the
  creator intended to stay locked as two-sided liquidity, and push the other
  half out to the creator's wallet.

### Impact

- The promise in the README and in `src/processor.rs` that `Sweep` only takes
  quote "that the whole circulating supply could never sell into" is false
  for these locks: every SOL holder can sell into those bids.
- Buyers keep the SOL they bought, so they are not robbed of their purchase.
  What they lose is the floor: the bids their own payments created, which
  they were told could not be removed.
- Anyone relying on the lock being permanent loses that. A "locked" SOL
  position converts to quote as it sells and that quote leaves, half to the
  creator. Locking it achieves nothing.

Locks where wrapped SOL is the **quote** (the usual launch shape, TOKEN/SOL)
are not affected: only the base mint's supply is read.

### Reproduction

Before the fix, this test passed against the mainnet Manifest binary (it is
replaced by the regression test below; the numbers are kept in that test's
doc comment):

1. SOL-base market, asks-only lock of 3 levels of 1,000,000 base atoms at
   1.00, 1.05 and 1.10, 1% spread, `quote_locked = 0`.
2. A buyer swaps 2,000,000 quote atoms in and spends 1,999,999.
3. Selling the SOL the buyer now holds back into the lock's bids would raise
   1,980,475.
4. `Sweep`.

Result:

```
wrapped SOL base: exit 1980475 -> 0, swept 1999999 of 1999999
```

Every bid was cancelled and the full 1,999,999 was paid to the creator and
fee wallet while the buyer still held all the SOL.

### Mitigation

*Revised after review: the first version refused wrapped SOL as a base
outright (new error 21 in `CreateLock`, `Fund` and `Sweep`). That blocked
legitimate SOL-base locks (for example a SOL/USDC ladder with a USDC floor)
when only `Sweep` is unsound for them.*

Both native mints are treated as having a live mint authority
(`is_native_mint`, `src/processor.rs`):

- `Sweep` refuses a native base with the existing error `MintAuthorityLive`
  (19), checked at sweep time, so it also covers any lock funded before the
  upgrade;
- `Fund` records `MINT_AUTHORITY_LIVE` in the lock's base `flags`, so readers
  don't treat "share of supply locked" as meaningful. A SOL quote is not
  flagged: only the base's supply is ever read.

`CreateLock`, `Fund`, `PlaceLevels` and trading are unchanged for SOL-base
locks. No new error code.

### Why this solves it

`Sweep` is sound exactly when the base mint's `supply` is an upper bound on
the tokens that exist now and in the future. For every mint except the native
ones the token program maintains `supply` as the sum of all balances: it
changes only through mint (which needs the mint authority) and burn. With the
existing no-mint-authority check, supply can then only fall, so
`supply − held` really does bound what can ever be sold into the bids. The
two native mints are the only mints for which the token program does not
maintain that equality, and they are fixed, well-known addresses, so
comparing against them removes the whole class rather than one instance.

There is no on-chain figure for a "true" SOL supply, and anyone can wrap
more, so SOL behaves like a mint whose authority is live: no bid on a
SOL-base lock can ever be shown to be surplus. Treating it as exactly that
reuses the existing rule instead of adding a new one.

### Residual notes

- A SOL-base lock works as a lock but its surplus can never be swept. That
  is the conservative side to fail on.
- Regression test: `wrapped_sol_base_locks_but_never_sweeps` in
  `tests/lock.rs` funds, seals and trades a SOL-base lock, checks the flag,
  and checks `Sweep` is refused after a buy. Without the check the same
  sweep succeeds (the drain).

---

## L-02: A resting global order blocks `PlaceLevels` and strands a funded lock

**Severity: Medium.** Any outsider can do it for roughly a transaction fee,
and while it lasts the lock's deposit sits in its seat, unplaced and
unrecoverable. Nobody gains the funds, and a defender with base tokens and
the right tooling can clear the order, so it is not rated High.

### Background

`Fund` moves everything into the vault's Manifest seat, and nothing can
withdraw base afterwards. The deposit only becomes liquidity when
`PlaceLevels` rests the stored levels as reverse orders. If a level would
fill against an order already on the book, `PlaceLevels` places levels one at
a time and re-rests whatever filled.

### The bug

Manifest's global orders are backed by a separate global account rather than
the market seat. When an incoming order matches a global maker and the
instruction does not carry that mint's global accounts, Manifest:

- stops matching, if the incoming order cannot rest (IOC);
- **fails the whole instruction with `MissingGlobal` (15)**, if it can rest,
  since resting it would leave the book crossed
  (`programs/manifest/src/state/market.rs:1318-1320` at `07398e3`).

Every order the lock places is a `Reverse` order, which can rest, and at
`dcc7266` `Placer::batch` always built the `BatchUpdate` with no global
accounts (`src/processor.rs:654-664`). `PlaceLevels` had no way to pass them.

### How an adversary triggers it

The adversary needs no relationship to the lock.

1. Watch for `CreateLock`. The ladder is written on chain there, and a
   100-level ladder is 1,600 bytes, too large to share a transaction with
   `Fund` and the first `PlaceLevels`. Unless the creator lands everything in
   one atomic bundle, the market and the level prices are public first.
2. Create the global account for the quote mint if it does not exist, add a
   global seat and deposit a few quote atoms. All three are permissionless.
3. Rest a global bid for one base atom at or above the lowest ask level. (For
   a ladder with bid levels, a global ask at or below a bid level works the
   same way, but needs base tokens.)
4. The creator sends `Fund`, then `PlaceLevels`. `batch_may_cross` sees the
   bid, the careful path places the first ask, it matches the global bid as a
   taker, and Manifest returns `MissingGlobal`. The transaction reverts.

`PlaceLevels` now fails for every caller, the creator included, for as long
as the bid rests. The attacker can also do this between two `PlaceLevels`
calls of a ladder placed over several transactions, after buying out the
levels already placed.

### Impact

- The lock stays `LOCKED` with `levels_placed` unchanged. Its tokens are in
  the vault's seat, which never withdraws base, so they can neither be placed
  nor recovered.
- For a launch, the token never opens for trading.
- Clearing the order means selling base into it with the global accounts
  attached, atomically with `PlaceLevels`. In an asks-only launch the lock
  holds 99% of supply and only the fee wallet holds the rest, so the creator
  cannot do it alone. The attacker can re-place a one-atom bid for about a
  transaction fee plus Manifest's 5,000-lamport prepayment.

### Reproduction

Before the fix, this passed against the mainnet Manifest binary: fund an
asks-only lock, rest a global bid for 1 atom at 2.00 above the 1.00 first
ask, then send the creator's `PlaceLevels`. It failed with custom error 15
and the lock was left `LOCKED` with zero levels placed.

### Mitigation

Fixed in `9dd514f` ("PlaceLevels: forward Manifest global accounts"), written
independently of this review while it was under way. `PlaceLevels` accepts
Manifest's global accounts as optional trailing accounts, five per side
(mint, global, global vault, market vault, token program), for the base mint,
the quote mint or both.

- `read_globals` (`src/processor.rs:666`) requires zero, five or ten extra
  accounts, requires each group's mint to be the lock's base or quote mint,
  and refuses a repeated side, with a new error `InvalidGlobalAccounts` (20).
- `Placer::batch` forwards the groups to `batch_update_instruction` and the
  CPI. `Sweep` passes none: its one re-placed bid never reaches the best ask,
  so it cannot cross a global order.
- `bid_size_for_budget` (`src/processor.rs:527`) counts a global ask only if
  its maker's balance in the base mint's global account covers what the bid
  would take, net of what earlier asks of the same maker took in the walk.
- A builder, `place_levels_instruction_with_globals`, is added for clients.

### Why this solves it

Manifest only refuses the match because it lacks the accounts to settle the
global maker's side. With them present, the level fills against the global
order like any other order, at the maker's price, and the existing correction
logic rests the proceeds as the floor. If the global order is not backed,
Manifest removes it from the book and carries on. Either way the placement
proceeds, so a resting global order can no longer hold a lock hostage; the
attacker's bid is simply bought or discarded.

The change does not widen what the vault can do. The lock still places only
stored levels and their corrections, with no cancels. The extra accounts are
validated by Manifest itself (the global account must be the canonical one
for the market's mint, and the vaults must be Manifest's own), and they move
the *global maker's* tokens into the market, never the vault's out of it.

The sizing change is needed for the fix to be safe. A bid is sized from its
quote budget by walking the asks it will fill. If that walk counted a global
ask that turned out to be unbacked, Manifest would remove the ask instead of
filling it and the oversized bid would rest at its own, higher price, needing
more quote than its budget. Counting a global ask only when its maker's
balance covers it mirrors what Manifest does when it matches.

### Residual notes

- The caller must pass the accounts. Without them a `PlaceLevels` that meets
  a global order still fails with error 15. The README now tells clients to
  pass every side whose global account exists.
- When the vault clears a global order Manifest may refund it a small gas
  prepayment in lamports, so the vault can end a call holding slightly more
  than its rent-exempt minimum. The surplus is lamports only and cannot be
  withdrawn.
- The backing check reads the maker's global balance at sizing time. It is
  the same transaction as the placement, so the balance cannot change in
  between.
- Regression tests, from `9dd514f`:
  `global_bid_crossing_the_first_ask_is_traded`,
  `unbacked_global_bid_cannot_block_placement`,
  `bid_crossing_a_global_ask_offers_the_tokens_back` and
  `bad_global_accounts_are_refused` in `tests/lock.rs`, plus global orders in
  the opponent fuzz test. This review did not audit that commit line by line;
  it confirmed the approach matches the finding and that its tests pass.

---

## I-01: Sweep test helper could replay a cached transaction

**Informational, tests only.** `sweep_as` in `tests/lock.rs` signed each
sweep with the bank's latest blockhash. Two identical sweeps under one
blockhash are the same transaction, and the bank answers the second from its
status cache without running it. On a fast machine this made
`sweep_works_through_many_bids` and `sweep_keeps_every_holders_exit` fail
intermittently (a count of 15 or 16 sweeps where 3 ran). The helper now asks
for a new blockhash per sweep, in this change. The program is not affected.

---

## Account validation

Each instruction was checked for accounts a caller could swap for another of
their choosing, for the same account passed in two roles, and for accounts of
another type passing as the expected one.

| Instruction | Signer | How each account is bound | Result |
|---|---|---|---|
| `CreateLock` | creator | Lock is the PDA of market, creator and lock id; vault is the PDA of the lock. Market must be owned by Manifest and carry the market discriminant. Creating over an existing lock fails in the system program (`create_account`, or `allocate` on an account it does not own). | No substitution |
| `WriteLevels` | creator | Lock must be owned by the program with the lock discriminant and exact length; signer must equal the header's creator; only while `WRITING`. | No substitution |
| `Fund` | creator | Vault, market and both mints must equal the header's; the market's mints are re-read; each token program must be its mint's owner. The vault's token accounts are checked for mint, owner and initialized state. The market's token vaults are checked by Manifest in the deposit. | No substitution |
| `PlaceLevels` | payer | Vault and market must equal the header's. Orders come only from stored levels. The payer only pays in. Optional global accounts are bound by mint here and fully by Manifest. | No substitution |
| `Sweep` | creator or `FEE_WALLET` | Vault, market and both mints must equal the header's. Both payout accounts are checked for mint and token owner (the creator, `FEE_WALLET`); the vault's quote account for owner. The market's quote vault is checked by Manifest in the withdraw. | No substitution |

A lock account can only be created by `CreateLock`, which writes the creator,
market, vault and mints into its header, so every later instruction that
trusts the header is trusting values the program itself derived. A Token-2022
multisig or mint account cannot stand in for a token account in a way that
moves funds: the token program rejects it in the transfer that follows.

The sweep arithmetic was also walked against Manifest's flip and coalescing
code, including selling into the top bids, sweeping and buying back. With a
base mint whose supply is real, no sequence was found that releases quote the
kept bids or the `quote_locked` reserve need.

## Minor observations (not fixed)

- **A trim can make a sweep revert.** Re-placing the trimmed bid at its price
  rounded up can need slightly more quote than the trim frees when the kept
  part is very large and the trimmed part is tiny. Manifest then rejects the
  batch and that `Sweep` reverts. No funds move.
- **Sweep is all-or-nothing on recipients.** If the creator's quote account
  is frozen, the fee wallet's half cannot be paid either.
- **A second quote account skips `quote_locked`.** If `Fund` is given an
  empty placeholder as the vault's quote account, quote in the vault's real
  account is not deposited and is later swept half and half. It only costs
  whoever sent it.

## Limits of this review

- Manifest was read at the pinned commit and tested as the mainnet binary of
  2026-12-06; it was not itself audited. The local Manifest checkout differs
  from the pinned commit in `market.rs`.
- Whether the lock program deployed on mainnet matches `dcc7266` was not
  checked.
- The fuzz tests ran at their default rounds only.
