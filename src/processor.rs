//! Instruction handlers.
//!
//! THE GUARANTEE, and how to check it: the vault PDA ["vault", lock] is the
//! Manifest trader that owns every locked order and balance. Only this
//! program can sign for it, and this file signs for it in exactly these
//! places, all with instructions built by Manifest's or the token program's
//! own builders:
//!
//! - `claim_seat_instruction` (in `process_fund`)
//! - `deposit_instruction` (in `process_fund`), funds moving INTO the seat
//! - `batch_update_instruction` with an empty cancel list (in
//!   `process_place_levels`), orders placed from stored levels only
//! - in `process_sweep` only (sent by the creator or `FEE_WALLET`):
//!   `batch_update_instruction` cancelling surplus bids and
//!   re-placing at most one trimmed bid, `withdraw_instruction` for quote,
//!   and two `transfer_checked`s of that quote, half to the creator and half
//!   to `FEE_WALLET`
//!
//! `Sweep` takes only quote that is neither reachable by any holder nor part
//! of the creator's floor: it keeps the vault's best bids until they both
//! cover every base atom outside the lock (the mint's supply less the lock's
//! own free base and resting asks, so the fee wallet's share and every other
//! holder count) and hold at least `quote_locked` (what was deposited at
//! funding), trims the bid where that's met (re-placed at its price rounded
//! up), and cancels the bids below. If the kept bids hold less than
//! `quote_locked`, free quote makes up the difference and stays. Selling the
//! whole circulating supply into the lock fills the same bids at the same
//! prices (or a hair better) before and after a sweep. Asks are never
//! cancelled, base is never withdrawn, and the quote can only go to those two
//! accounts.
//!
//! There is no other withdrawal, cancel, close or authority change. The only
//! other signed CPIs are the system program's `create_account` (or
//! `allocate` + `assign`, if someone pre-funded the address) for the lock
//! account itself, signed with the lock seeds.
//!
//! One unsigned CPI moves lamports INTO the vault: `PlaceLevels` tops it up
//! from the caller so it can pay Manifest's flat fee for placing reverse
//! orders (`ADVANCED_ORDER_FEE_LAMPORTS`, charged to the batch's trader). The
//! vault keeps the rent-exempt minimum for a data-less account; everything
//! above it goes to the market as the fee.
//!
//! `Fund` and `PlaceLevels` may also send Manifest's permissionless `Expand`
//! (unsigned, paid by the creator or caller) so the market has free blocks
//! for the seat and the orders: otherwise Manifest would charge the vault.

use borsh::BorshDeserialize;
use hypertree::{DataIndex, HyperTreeValueIteratorTrait};
use manifest::{
    program::{
        batch_update::{CancelOrderParams, PlaceOrderParams},
        batch_update_instruction, claim_seat_instruction, deposit_instruction,
        expand_market_instruction, get_dynamic_account, invoke, invoke_signed,
        withdraw_instruction,
    },
    quantities::{BaseAtoms, QuoteAtoms, QuoteAtomsPerBaseAtom, WrapperU64},
    state::{
        GlobalFixed, MarketFixed, OrderType, RestingOrder, ADVANCED_ORDER_FEE_LAMPORTS,
        GLOBAL_FIXED_SIZE, MARKET_FIXED_DISCRIMINANT, MARKET_FIXED_SIZE,
    },
    validation::{
        get_global_address, get_global_vault_address, get_vault_address as market_vault_address,
        AccountViewExt,
    },
};
use pinocchio::{
    account::AccountView,
    error::ProgramError,
    sysvars::{clock::Clock, rent::Rent, Sysvar},
    ProgramResult,
};
use solana_program::pubkey::Pubkey;
use spl_token_2022_interface::{
    extension::{
        non_transferable::NonTransferable, pausable::PausableConfig,
        permanent_delegate::PermanentDelegate, transfer_fee::TransferFeeConfig,
        transfer_hook::TransferHook, BaseStateWithExtensions, StateWithExtensions,
    },
    state::Mint as Mint2022,
};

use crate::{
    error::LockError,
    events::{emit, LevelsPlaced, LockCreated, LockFunded, Swept},
    instruction::{CreateLockParams, LevelParams, PlaceLevelsParams, WriteLevelsParams},
    lock_seeds,
    state::{
        flags, lock_account_size, status, Level, LockHeader, FEE_WALLET, LEVEL_SIZE,
        LOCK_DISCRIMINANT, LOCK_HEADER_SIZE, LOCK_VERSION, MAX_LEVELS, MAX_REVERSE_PRICE_EXPONENT,
        MAX_SPREAD, MIN_SPREAD,
    },
    vault_seeds,
};

/// Most levels one `PlaceLevels` call places. Bounded by compute; benchmark
/// before raising.
pub const MAX_LEVELS_PER_PLACE: u8 = 25;

/// Most levels one call places when some could fill against the book (each
/// is placed and corrected on its own, which costs heap and compute).
pub const MAX_LEVELS_PER_CAREFUL_PLACE: u8 = 3;

/// Rounds of "rest what a taker fill brought in at its flip price" per level.
pub const MAX_FLIP_CORRECTIONS: u32 = 3;

/// Slots after funding (~30s at 200ms slots) during which only the creator
/// may make the first placement of the lock's levels. It controls who can run
/// PlaceLevels, not who can use the market: anyone can still rest their own
/// orders on it directly, and those fill against the levels as they go up.
pub const CREATOR_FIRST_PLACE_SLOTS: u64 = 150;

/// Most excess bids one `Sweep` cancels (lowest-priced first); it reports
/// `more` and the caller calls again.
pub const MAX_SWEEP_CANCELS: usize = 24;

/// Free blocks Manifest's BatchUpdate keeps in reserve (it replenishes the
/// free list toward this many after placing, charging the trader).
const MANIFEST_FREE_BLOCK_RESERVE: u32 = 5;

// SPL Token account and mint layouts.
const TOKEN_ACCOUNT_LEN: usize = 165;
const MINT_LEN: usize = 82;

fn require(condition: bool, error: LockError) -> ProgramResult {
    if condition {
        Ok(())
    } else {
        Err(error.into())
    }
}

fn account(accounts: &[AccountView], index: usize) -> Result<&AccountView, ProgramError> {
    accounts
        .get(index)
        .ok_or(ProgramError::NotEnoughAccountKeys)
}

fn check_signer(info: &AccountView) -> ProgramResult {
    if info.is_signer() {
        Ok(())
    } else {
        Err(ProgramError::MissingRequiredSignature)
    }
}

fn check_key(info: &AccountView, expected: &Pubkey) -> ProgramResult {
    if info.pubkey() == expected {
        Ok(())
    } else {
        Err(ProgramError::IncorrectProgramId)
    }
}

/// Token-2022's wrapped SOL mint (classic SPL Token's is
/// `spl_token::native_mint::ID`).
const NATIVE_MINT_2022: Pubkey =
    solana_program::pubkey!("9pan9bMn5HatX4EJdBwg9VgCa7Uz5HL8N1m5D3NdXejP");

/// Wrapped SOL (either program's native mint) reports a supply of 0 and no
/// mint authority, yet anyone can wrap more: its supply is unbounded. It is
/// treated as having a live mint authority, so a SOL-base lock is flagged
/// `MINT_AUTHORITY_LIVE` at funding and `Sweep` refuses it (otherwise it
/// would count nothing as circulating and pay out the whole floor).
fn is_native_mint(mint: &Pubkey) -> bool {
    *mint == spl_token::native_mint::ID || *mint == NATIVE_MINT_2022
}

// ---- Lock account access --------------------------------------------------

fn read_header(lock: &AccountView, program_id: &Pubkey) -> Result<LockHeader, ProgramError> {
    require(
        lock.owner_pubkey() == *program_id,
        LockError::InvalidLockAccount,
    )?;
    let data = lock.try_borrow()?;
    require(
        data.len() >= LOCK_HEADER_SIZE,
        LockError::InvalidLockAccount,
    )?;
    let header: LockHeader = bytemuck::pod_read_unaligned(&data[..LOCK_HEADER_SIZE]);
    require(
        header.discriminant == LOCK_DISCRIMINANT
            && data.len() == lock_account_size(header.num_levels),
        LockError::InvalidLockAccount,
    )?;
    Ok(header)
}

fn write_header(lock: &AccountView, header: &LockHeader) -> ProgramResult {
    let mut data = lock.try_borrow_mut()?;
    data[..LOCK_HEADER_SIZE].copy_from_slice(bytemuck::bytes_of(header));
    Ok(())
}

fn read_levels(lock: &AccountView, header: &LockHeader) -> Result<Vec<Level>, ProgramError> {
    let data = lock.try_borrow()?;
    Ok((0..header.num_levels as usize)
        .map(|i| {
            let at: usize = LOCK_HEADER_SIZE + i * LEVEL_SIZE;
            bytemuck::pod_read_unaligned(&data[at..at + LEVEL_SIZE])
        })
        .collect())
}

fn write_levels(lock: &AccountView, start: u16, levels: &[LevelParams]) -> ProgramResult {
    let mut data = lock.try_borrow_mut()?;
    for (i, params) in levels.iter().enumerate() {
        let level: Level = (*params).into();
        let at: usize = LOCK_HEADER_SIZE + (start as usize + i) * LEVEL_SIZE;
        data[at..at + LEVEL_SIZE].copy_from_slice(bytemuck::bytes_of(&level));
    }
    Ok(())
}

// ---- Validation -----------------------------------------------------------

fn level_price(level: &Level) -> Result<QuoteAtomsPerBaseAtom, ProgramError> {
    QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(
        level.price_mantissa,
        level.price_exponent,
    )
    .map_err(|_| LockError::InvalidLevel.into())
}

fn validate_level(params: &LevelParams) -> ProgramResult {
    require(
        params.base_atoms > 0
            && params.price_mantissa > 0
            && params.price_exponent <= MAX_REVERSE_PRICE_EXPONENT,
        LockError::InvalidLevel,
    )?;
    level_price(&(*params).into())?;
    Ok(())
}

/// Every bid must be priced strictly below every ask, so the ladder never
/// trades against itself.
fn validate_ladder(levels: &[Level]) -> ProgramResult {
    let mut best_bid: Option<QuoteAtomsPerBaseAtom> = None;
    let mut best_ask: Option<QuoteAtomsPerBaseAtom> = None;
    for level in levels {
        let price: QuoteAtomsPerBaseAtom = level_price(level)?;
        if level.is_bid == 1 {
            best_bid = Some(best_bid.map_or(price, |b| b.max(price)));
        } else {
            best_ask = Some(best_ask.map_or(price, |a| a.min(price)));
        }
    }
    if let (Some(bid), Some(ask)) = (best_bid, best_ask) {
        require(bid < ask, LockError::CrossedLadder)?;
    }
    Ok(())
}

/// (base atoms the asks need, quote atoms the bids need, rounded up).
fn ladder_requirements(levels: &[Level]) -> Result<(u64, u64), ProgramError> {
    let mut base: u64 = 0;
    let mut quote: u64 = 0;
    for level in levels {
        if level.is_bid == 1 {
            let needed: u64 = level_price(level)?
                .checked_quote_for_base(BaseAtoms::new(level.base_atoms), true)?
                .as_u64();
            quote = quote
                .checked_add(needed)
                .ok_or(LockError::NumericalOverflow)?;
        } else {
            base = base
                .checked_add(level.base_atoms)
                .ok_or(LockError::NumericalOverflow)?;
        }
    }
    Ok((base, quote))
}

/// Base and quote mints of a Manifest market.
fn market_mints(market: &AccountView) -> Result<(Pubkey, Pubkey), ProgramError> {
    require(
        market.owner_pubkey() == manifest::ID,
        LockError::InvalidMarket,
    )?;
    let data = market.try_borrow()?;
    require(data.len() >= MARKET_FIXED_SIZE, LockError::InvalidMarket)?;
    require(
        data[..8] == MARKET_FIXED_DISCRIMINANT.to_le_bytes(),
        LockError::InvalidMarket,
    )?;
    let fixed: MarketFixed = bytemuck::pod_read_unaligned(&data[..MARKET_FIXED_SIZE]);
    Ok((*fixed.get_base_mint(), *fixed.get_quote_mint()))
}

/// What `Fund` needs to know about a mint, classic SPL Token or Token-2022.
struct MintInfo {
    /// Owning token program: the one transfers of this mint go through.
    program: Pubkey,
    supply: u64,
    /// `flags::*` bits.
    flags: u8,
    /// Token-2022 transfer fee, if the mint has one.
    transfer_fee: Option<TransferFeeConfig>,
}

impl MintInfo {
    /// What arrives after this mint's transfer fee (the whole amount if none).
    fn net_of_fee(&self, amount: u64, epoch: u64) -> Result<u64, ProgramError> {
        match &self.transfer_fee {
            None => Ok(amount),
            Some(config) => {
                let fee: u64 = config
                    .calculate_epoch_fee(epoch, amount)
                    .ok_or(LockError::NumericalOverflow)?;
                Ok(amount
                    .checked_sub(fee)
                    .ok_or(LockError::NumericalOverflow)?)
            }
        }
    }
}

/// Reads a mint of either token program and applies the extension policy.
///
/// Refused, because they would break the lock or the market it trades on:
/// - `PermanentDelegate` on the base mint: the delegate could transfer the
///   locked supply out of the market's vault. (On the quote mint it is
///   recorded as `PERMANENT_DELEGATE` instead: that is trust in the quote's
///   issuer, like a freeze authority, and some regulated quotes carry one.)
/// - `TransferHook` with a hook program, on either mint: Manifest's
///   transfers carry no hook accounts, so deposits and swaps would fail.
/// - `NonTransferable` on either mint: it cannot trade at all.
///
/// Recorded as flags: live mint and freeze authority, Token-2022, transfer
/// fee (amounts locked are net of it), pausable, a live hook authority.
fn mint_info(mint: &AccountView, is_base: bool) -> Result<MintInfo, ProgramError> {
    let program: Pubkey = mint.owner_pubkey();
    let data = mint.try_borrow()?;
    // Only the base: a SOL quote is ordinary (its supply is never read).
    let mut bits: u8 = if is_base && is_native_mint(mint.pubkey()) {
        flags::MINT_AUTHORITY_LIVE
    } else {
        0
    };

    if program == spl_token::ID {
        require(
            data.len() == MINT_LEN && data[45] == 1,
            LockError::InvalidMint,
        )?;
        if data[0..4] != [0, 0, 0, 0] {
            bits |= flags::MINT_AUTHORITY_LIVE;
        }
        if data[46..50] != [0, 0, 0, 0] {
            bits |= flags::FREEZE_AUTHORITY_LIVE;
        }
        return Ok(MintInfo {
            program,
            supply: u64::from_le_bytes(data[36..44].try_into().unwrap()),
            flags: bits,
            transfer_fee: None,
        });
    }

    require(
        program == spl_token_2022_interface::ID,
        LockError::InvalidMint,
    )?;
    let state =
        StateWithExtensions::<Mint2022>::unpack(&data).map_err(|_| LockError::InvalidMint)?;
    require(state.base.is_initialized, LockError::InvalidMint)?;
    bits |= flags::TOKEN_2022;
    if state.base.mint_authority.is_some() {
        bits |= flags::MINT_AUTHORITY_LIVE;
    }
    if state.base.freeze_authority.is_some() {
        bits |= flags::FREEZE_AUTHORITY_LIVE;
    }
    if let Ok(ext) = state.get_extension::<PermanentDelegate>() {
        if Option::<Pubkey>::from(ext.delegate).is_some() {
            require(!is_base, LockError::MintExtensionNotAllowed)?;
            bits |= flags::PERMANENT_DELEGATE;
        }
    }
    if let Ok(ext) = state.get_extension::<TransferHook>() {
        // A hook program set now: deposits and swaps would fail.
        require(
            Option::<Pubkey>::from(ext.program_id).is_none(),
            LockError::MintExtensionNotAllowed,
        )?;
        // No program yet, but whoever holds the authority can set one later
        // and halt trading. Recorded, not refused: PYUSD is like this.
        if Option::<Pubkey>::from(ext.authority).is_some() {
            bits |= flags::HOOK_AUTHORITY_LIVE;
        }
    }
    require(
        state.get_extension::<NonTransferable>().is_err(),
        LockError::MintExtensionNotAllowed,
    )?;
    if state.get_extension::<PausableConfig>().is_ok() {
        bits |= flags::PAUSABLE;
    }
    let transfer_fee: Option<TransferFeeConfig> =
        state.get_extension::<TransferFeeConfig>().ok().copied();
    if transfer_fee.is_some() {
        bits |= flags::TRANSFER_FEE;
    }
    Ok(MintInfo {
        program,
        supply: state.base.supply,
        flags: bits,
        transfer_fee,
    })
}

/// Balance of a token account the vault owns for `mint`, under the mint's
/// token program. An account that does not exist yet counts as empty, so a
/// pure-ask lock needs no quote account (and vice versa).
fn vault_token_balance(
    token: &AccountView,
    mint: &Pubkey,
    vault: &Pubkey,
    program: &Pubkey,
) -> Result<u64, ProgramError> {
    if token.data_len() == 0 {
        return Ok(0);
    }
    require(
        token.owner_pubkey() == *program,
        LockError::InvalidTokenAccount,
    )?;
    let data = token.try_borrow()?;
    // Token-2022 accounts are the classic 165 bytes plus an account-type byte
    // (2 = account) and extensions; the base layout is identical.
    let shape_ok: bool = if *program == spl_token::ID {
        data.len() == TOKEN_ACCOUNT_LEN
    } else {
        data.len() == TOKEN_ACCOUNT_LEN
            || (data.len() > TOKEN_ACCOUNT_LEN && data[TOKEN_ACCOUNT_LEN] == 2)
    };
    require(shape_ok, LockError::InvalidTokenAccount)?;
    require(
        data[0..32] == mint.to_bytes() && data[32..64] == vault.to_bytes() && data[108] == 1,
        LockError::InvalidTokenAccount,
    )?;
    Ok(u64::from_le_bytes(data[64..72].try_into().unwrap()))
}

/// Grows the market so it has at least `needed` free blocks, paid by `payer`.
///
/// Manifest expands a market at the trader's expense when it has no free
/// block, and the trader here is the vault, which only ever holds its
/// rent-exempt minimum. Anyone can use up a market's free blocks (with their
/// own orders), so the lock tops them up itself with a permissionless,
/// unsigned `Expand` paid by the caller, rather than relying on clients.
///
/// Manifest's `Expand` takes the number of free blocks the market should
/// have (not how many to add) and adds only the shortfall; with enough free
/// blocks already it does nothing. So the check is skipped here when no
/// expansion is needed, and the target is passed through as is.
fn ensure_free_blocks(
    market: &AccountView,
    payer: &AccountView,
    system_program: &AccountView,
    needed: u32,
) -> ProgramResult {
    let short: bool = {
        let data = market.try_borrow()?;
        get_dynamic_account::<MarketFixed>(&data)
            .free_blocks_short_of_n(needed)
            .is_some_and(|missing| missing > 0)
    };
    if !short {
        return Ok(());
    }
    let mut expand = expand_market_instruction(market.pubkey(), payer.pubkey());
    expand.data.extend_from_slice(&needed.to_le_bytes());
    invoke(&expand, &[payer, market, system_program])
}

/// The vault's free (not resting) balances in its seat.
fn vault_free(market: &AccountView, vault: &AccountView) -> Result<(u64, u64), ProgramError> {
    let data = market.try_borrow()?;
    let (base, quote) =
        get_dynamic_account::<MarketFixed>(&data).get_trader_balance(vault.pubkey());
    Ok((base.as_u64(), quote.as_u64()))
}

/// Whether any level in `batch` could fill against the current book: an ask
/// at or below the best bid, or a bid at or above the best ask.
fn batch_may_cross(market: &AccountView, batch: &[Level]) -> Result<bool, ProgramError> {
    let data = market.try_borrow()?;
    let book = get_dynamic_account::<MarketFixed>(&data);
    let best_bid: Option<QuoteAtomsPerBaseAtom> = book
        .get_bids()
        .iter::<RestingOrder>()
        .next()
        .map(|(_, o)| o.get_price());
    let best_ask: Option<QuoteAtomsPerBaseAtom> = book
        .get_asks()
        .iter::<RestingOrder>()
        .next()
        .map(|(_, o)| o.get_price());
    for level in batch {
        let price: QuoteAtomsPerBaseAtom = level_price(level)?;
        let crosses: bool = if level.is_bid == 1 {
            best_ask.is_some_and(|ask| price >= ask)
        } else {
            best_bid.is_some_and(|bid| price <= bid)
        };
        if crosses {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Base atoms a bid at `price` should be sized to so it spends `budget` quote
/// atoms in one order: whatever the asks priced at or below `price` sell for,
/// then the rest resting at `price`. Read-only; Manifest does the actual
/// matching. Fill costs are rounded up, so the estimate never overspends; any
/// shortfall is rounding-sized and handled as a correction.
///
/// Sizing by base alone (the level's `base_atoms`) would stop the bid once it
/// had that many atoms, so a book of cheap asks would leave most of the quote
/// unspent: re-bidding it would hit the same cheap asks again, round after
/// round, and whatever was left at the cap would sit idle in the seat.
///
/// Global asks count the way Manifest fills them: only if the maker's balance
/// in the base mint's global (`base_global`, the account `read_globals` has
/// checked is the one the CPI uses) covers what the bid would take,
/// net of what earlier asks of theirs in this walk took; otherwise Manifest
/// removes the order and moves on, and so does this. Counting an unbacked one
/// would size the bid past its budget (the placement would fail); skipping a
/// backed one would leave budget behind on every round, as a cheap wall does.
fn bid_size_for_budget(
    market: &AccountView,
    budget: u64,
    price: QuoteAtomsPerBaseAtom,
    now_slot: u32,
    base_global: Option<&AccountView>,
) -> Result<u64, ProgramError> {
    let data = market.try_borrow()?;
    let book = get_dynamic_account::<MarketFixed>(&data);
    let global_data = match base_global {
        Some(g) if g.owned_by(&manifest::ID) && g.data_len() >= GLOBAL_FIXED_SIZE => {
            Some(g.try_borrow()?)
        }
        _ => None,
    };
    let global = global_data
        .as_ref()
        .map(|d| get_dynamic_account::<GlobalFixed>(d));
    // Global base this walk has counted per maker.
    let mut drawn: Vec<(Pubkey, u64)> = Vec::new();
    let mut remaining: u64 = budget;
    let mut base: u64 = 0;
    for (_, ask) in book.get_asks().iter::<RestingOrder>() {
        let ask_price: QuoteAtomsPerBaseAtom = ask.get_price();
        if ask_price > price || remaining == 0 {
            break;
        }
        if ask.is_expired(now_slot) {
            continue;
        }
        let size: BaseAtoms = ask.get_num_base_atoms();
        let cost: u64 = ask_price.checked_quote_for_base(size, true)?.as_u64();
        // (base taken, quote spent); the last ask is only partly taken.
        let (take, spent): (u64, u64) = if cost <= remaining {
            (size.as_u64(), cost)
        } else {
            let part: u64 = ask_price
                .checked_base_for_quote(QuoteAtoms::new(remaining), false)?
                .as_u64();
            (part, remaining)
        };
        if ask.is_global() {
            // Without the base global, Manifest fails the placement here.
            let Some(global) = global.as_ref() else {
                break;
            };
            let maker: Pubkey = *book.get_trader_key_by_index(ask.get_trader_index());
            let entry: usize = match drawn.iter().position(|(m, _)| *m == maker) {
                Some(i) => i,
                None => {
                    drawn.push((maker, 0));
                    drawn.len() - 1
                }
            };
            let balance: u64 = global.get_balance_atoms(&maker).as_u64();
            if balance.saturating_sub(drawn[entry].1) < take {
                continue;
            }
            drawn[entry].1 += take;
        }
        base = base.checked_add(take).ok_or(LockError::NumericalOverflow)?;
        remaining -= spent;
        if spent < cost {
            return Ok(base);
        }
    }
    let rest: u64 = price
        .checked_base_for_quote(QuoteAtoms::new(remaining), false)?
        .as_u64();
    Ok(base.checked_add(rest).ok_or(LockError::NumericalOverflow)?)
}

/// The price a level's reverse order flips to when it fills, as Manifest
/// computes it, in mantissa/exponent form: an ask at p comes back as a bid at
/// p × (1 − spread), a bid at p as an ask at p ÷ (1 − spread). Rounded toward
/// the vault (bids down, asks up) when precision has to be dropped. None if
/// the result can't be expressed as a reverse order price.
fn flip_price(
    price_mantissa: u32,
    price_exponent: i8,
    is_bid: bool,
    spread: u32,
) -> Option<(u32, i8)> {
    const UNIT: u64 = 100_000;
    let s: u64 = spread as u64;
    let (mut mantissa, mut exponent): (u64, i32) = if is_bid {
        let numerator: u64 = price_mantissa as u64 * UNIT;
        let denominator: u64 = UNIT - s;
        (numerator.div_ceil(denominator), price_exponent as i32)
    } else {
        (
            price_mantissa as u64 * (UNIT - s),
            price_exponent as i32 - 5,
        )
    };
    while mantissa > u32::MAX as u64 || exponent < QuoteAtomsPerBaseAtom::MIN_EXP as i32 {
        mantissa = if is_bid {
            mantissa.div_ceil(10)
        } else {
            mantissa / 10
        };
        exponent += 1;
    }
    if mantissa == 0 || exponent > MAX_REVERSE_PRICE_EXPONENT as i32 {
        return None;
    }
    Some((mantissa as u32, exponent as i8))
}

/// Places orders for the vault, the only way this program trades for it.
struct Placer<'a> {
    header: &'a LockHeader,
    lock_key: Pubkey,
    vault: &'a AccountView,
    market: &'a AccountView,
    payer: &'a AccountView,
    system_program: &'a AccountView,
    globals: Globals<'a>,
}

/// Manifest global accounts `PlaceLevels` forwards to `BatchUpdate`: one
/// group per side at most, identified by its mint.
#[derive(Default)]
struct Globals<'a> {
    accounts: &'a [AccountView],
    /// The side's token program, for sides that were given.
    base: Option<Pubkey>,
    quote: Option<Pubkey>,
    /// The base mint's global account, for sizing bids against global asks.
    base_global: Option<&'a AccountView>,
}

/// Accounts per side: mint, global, global vault, market vault, token program.
const GLOBAL_GROUP_LEN: usize = 5;

/// Reads `PlaceLevels`' optional trailing accounts: at most one group per
/// side, in either order, and each group exactly the accounts Manifest's
/// `batch_update_instruction` derives for its mint (mint, global, global
/// vault, market vault, the token program that owns the mint).
///
/// The CPI alone doesn't enforce that. It finds its accounts by address
/// anywhere in what it's given, so groups holding the right accounts in the
/// wrong places still pass it, while `bid_size_for_budget` reads the base
/// group's global by position: with the base and quote globals swapped it
/// would size bids from the quote global while Manifest fills them against
/// the base one (external audit, Dec 2026). So the local reading and the
/// CPI are made to agree here, on every account of the group.
///
/// A global that was never created still has its address, and passes:
/// Manifest skips it.
fn read_globals<'a>(
    header: &LockHeader,
    accounts: &'a [AccountView],
) -> Result<Globals<'a>, ProgramError> {
    require(
        accounts.len().is_multiple_of(GLOBAL_GROUP_LEN) && accounts.len() <= 2 * GLOBAL_GROUP_LEN,
        LockError::InvalidGlobalAccounts,
    )?;
    let mut globals = Globals {
        accounts,
        ..Globals::default()
    };
    for group in accounts.chunks(GLOBAL_GROUP_LEN) {
        let mint: &Pubkey = group[0].pubkey();
        let is_base: bool = if *mint == header.base_mint {
            true
        } else if *mint == header.quote_mint {
            false
        } else {
            return Err(LockError::InvalidGlobalAccounts.into());
        };
        let side: &Option<Pubkey> = if is_base {
            &globals.base
        } else {
            &globals.quote
        };
        require(side.is_none(), LockError::InvalidGlobalAccounts)?;
        let token_program: Pubkey = group[0].owner_pubkey();
        require(
            (token_program == spl_token::ID || token_program == spl_token_2022_interface::ID)
                && *group[1].pubkey() == get_global_address(mint).0
                && *group[2].pubkey() == get_global_vault_address(mint).0
                && *group[3].pubkey() == market_vault_address(&header.market, mint).0
                && *group[4].pubkey() == token_program,
            LockError::InvalidGlobalAccounts,
        )?;
        if is_base {
            globals.base = Some(token_program);
            globals.base_global = Some(&group[1]);
        } else {
            globals.quote = Some(token_program);
        }
    }
    Ok(globals)
}

/// Quote a bid placed with a budget of `amount` didn't spend, from the
/// vault's free quote before and after the placement. A bid sized by
/// `bid_size_for_budget` never spends more than its budget, so a debit above
/// it (or free quote going up) means the sizing and Manifest disagreed: the
/// excess would have come out of quote that belongs to later levels. Fail
/// the whole placement rather than carry on.
fn unspent_bid_budget(
    amount: u64,
    quote_before: u64,
    quote_after: u64,
) -> Result<u64, ProgramError> {
    let debited: u64 = quote_before
        .checked_sub(quote_after)
        .ok_or(LockError::NumericalOverflow)?;
    Ok(amount
        .checked_sub(debited)
        .ok_or(LockError::NumericalOverflow)?)
}

impl Placer<'_> {
    fn level_order(&self, level: &Level) -> PlaceOrderParams {
        self.reverse(
            level.base_atoms,
            level.price_mantissa,
            level.price_exponent,
            level.is_bid == 1,
        )
    }

    fn reverse(
        &self,
        base_atoms: u64,
        mantissa: u32,
        exponent: i8,
        is_bid: bool,
    ) -> PlaceOrderParams {
        PlaceOrderParams::new(
            base_atoms,
            mantissa,
            exponent,
            is_bid,
            OrderType::Reverse,
            self.header.spread,
        )
    }

    /// One `BatchUpdate` for the vault, with no cancels: how `PlaceLevels`
    /// places stored levels and their flip corrections.
    fn orders(&self, orders: Vec<PlaceOrderParams>) -> ProgramResult {
        // No cancels, ever.
        self.batch(vec![], orders)
    }

    /// One `BatchUpdate` for the vault. Only `Sweep` passes cancels (surplus
    /// bids, and the one bid it trims). Manifest charges its trader (the
    /// vault) a flat fee per batch that places reverse orders, so when there
    /// are orders the payer first tops the vault up to its rent-exempt
    /// minimum plus the fee; the minimum stays in the vault for good.
    fn batch(
        &self,
        cancels: Vec<CancelOrderParams>,
        orders: Vec<PlaceOrderParams>,
    ) -> ProgramResult {
        if !orders.is_empty() {
            let needed: u64 = Rent::get()?
                .try_minimum_balance(0)?
                .checked_add(ADVANCED_ORDER_FEE_LAMPORTS)
                .ok_or(LockError::NumericalOverflow)?;
            let held: u64 = self.vault.lamports();
            if held < needed {
                // Unsigned: the payer signed the transaction; nothing signs for the vault.
                invoke(
                    &solana_system_interface::instruction::transfer(
                        self.payer.pubkey(),
                        self.vault.pubkey(),
                        needed - held,
                    ),
                    &[self.payer, self.vault, self.system_program],
                )?;
            }
        }
        let vault_bump: [u8; 1] = [self.header.vault_bump];
        invoke_signed(
            &batch_update_instruction(
                &self.header.market,
                &self.header.vault,
                None,
                cancels,
                orders,
                self.globals.base.map(|_| self.header.base_mint),
                self.globals.base,
                self.globals.quote.map(|_| self.header.quote_mint),
                self.globals.quote,
            ),
            &[self.vault, self.market, self.system_program]
                .into_iter()
                .chain(self.globals.accounts.iter())
                .collect::<Vec<&AccountView>>(),
            &[&[b"vault", self.lock_key.as_ref(), &vault_bump]],
        )
    }
}

/// Marks the lock READY once every level is written and the ladder is sound.
fn finish_writing_if_complete(lock: &AccountView, header: &mut LockHeader) -> ProgramResult {
    if header.levels_written == header.num_levels {
        let levels: Vec<Level> = read_levels(lock, header)?;
        validate_ladder(&levels)?;
        // Every level must be able to flip: if one fills as a taker when
        // placed, PlaceLevels rests it at its flip price, which has to be a
        // valid reverse order price (it isn't at the extremes of the range).
        for level in &levels {
            require(
                flip_price(
                    level.price_mantissa,
                    level.price_exponent,
                    level.is_bid == 1,
                    header.spread,
                )
                .is_some(),
                LockError::InvalidLevel,
            )?;
        }
        header.status = status::READY;
    }
    Ok(())
}

/// Creates the lock account at its PDA. The address is predictable, so anyone
/// can send it lamports first; `create_account` would then fail forever and
/// block that lock id. A pre-funded address is topped up to rent-exempt and
/// then allocated and assigned instead (the standard PDA pattern).
fn create_lock_account(
    creator: &AccountView,
    lock: &AccountView,
    system_program: &AccountView,
    program_id: &Pubkey,
    space: usize,
    seeds: &[&[u8]],
) -> ProgramResult {
    let rent_min: u64 = Rent::get()?.try_minimum_balance(space)?;
    let held: u64 = lock.lamports();
    if held == 0 {
        return invoke_signed(
            &solana_system_interface::instruction::create_account(
                creator.pubkey(),
                lock.pubkey(),
                rent_min,
                space as u64,
                program_id,
            ),
            &[creator, lock, system_program],
            &[seeds],
        );
    }
    if held < rent_min {
        invoke(
            &solana_system_interface::instruction::transfer(
                creator.pubkey(),
                lock.pubkey(),
                rent_min - held,
            ),
            &[creator, lock, system_program],
        )?;
    }
    invoke_signed(
        &solana_system_interface::instruction::allocate(lock.pubkey(), space as u64),
        &[lock, system_program],
        &[seeds],
    )?;
    invoke_signed(
        &solana_system_interface::instruction::assign(lock.pubkey(), program_id),
        &[lock, system_program],
        &[seeds],
    )
}

// ---- Handlers -------------------------------------------------------------

pub fn process_create_lock(
    program_id: &Pubkey,
    accounts: &[AccountView],
    data: &[u8],
) -> ProgramResult {
    let params: CreateLockParams =
        CreateLockParams::try_from_slice(data).map_err(|_| ProgramError::InvalidInstructionData)?;
    let creator: &AccountView = account(accounts, 0)?;
    let lock: &AccountView = account(accounts, 1)?;
    let vault: &AccountView = account(accounts, 2)?;
    let market: &AccountView = account(accounts, 3)?;
    let system_program: &AccountView = account(accounts, 4)?;

    check_signer(creator)?;
    check_key(system_program, &solana_system_interface::program::ID)?;
    require(
        (MIN_SPREAD..=MAX_SPREAD).contains(&params.spread),
        LockError::InvalidSpread,
    )?;
    require(
        params.num_levels >= 1
            && params.num_levels <= MAX_LEVELS
            && params.levels.len() <= params.num_levels as usize,
        LockError::InvalidLevelCount,
    )?;
    for level in &params.levels {
        validate_level(level)?;
    }
    let (base_mint, quote_mint) = market_mints(market)?;

    let lock_id_le: [u8; 8] = params.lock_id.to_le_bytes();
    let (lock_key, bump) = Pubkey::find_program_address(
        lock_seeds!(market.pubkey(), creator.pubkey(), &lock_id_le),
        program_id,
    );
    check_key(lock, &lock_key)?;
    let (vault_key, vault_bump) = Pubkey::find_program_address(vault_seeds!(lock_key), program_id);
    check_key(vault, &vault_key)?;

    create_lock_account(
        creator,
        lock,
        system_program,
        program_id,
        lock_account_size(params.num_levels),
        &[
            b"lock",
            market.pubkey().as_ref(),
            creator.pubkey().as_ref(),
            &lock_id_le,
            &[bump],
        ],
    )?;

    let mut header: LockHeader = LockHeader {
        discriminant: LOCK_DISCRIMINANT,
        version: LOCK_VERSION,
        status: status::WRITING,
        bump,
        vault_bump,
        flags: 0,
        quote_flags: 0,
        _padding0: [0; 2],
        spread: params.spread,
        num_levels: params.num_levels,
        levels_written: params.levels.len() as u16,
        levels_placed: 0,
        _padding1: [0; 6],
        lock_id: params.lock_id,
        market: *market.pubkey(),
        creator: *creator.pubkey(),
        vault: vault_key,
        base_mint,
        quote_mint,
        base_locked: 0,
        quote_locked: 0,
        base_supply: 0,
        created_slot: Clock::get()?.slot,
        funded_slot: 0,
        sealed_slot: 0,
    };
    write_levels(lock, 0, &params.levels)?;
    finish_writing_if_complete(lock, &mut header)?;
    write_header(lock, &header)?;

    emit(&LockCreated {
        lock: lock_key,
        market: *market.pubkey(),
        creator: *creator.pubkey(),
        vault: vault_key,
        lock_id: params.lock_id,
        spread: params.spread,
        num_levels: params.num_levels,
        _padding: [0; 2],
    });
    Ok(())
}

pub fn process_write_levels(
    program_id: &Pubkey,
    accounts: &[AccountView],
    data: &[u8],
) -> ProgramResult {
    let params: WriteLevelsParams = WriteLevelsParams::try_from_slice(data)
        .map_err(|_| ProgramError::InvalidInstructionData)?;
    let creator: &AccountView = account(accounts, 0)?;
    let lock: &AccountView = account(accounts, 1)?;

    check_signer(creator)?;
    let mut header: LockHeader = read_header(lock, program_id)?;
    require(header.creator == *creator.pubkey(), LockError::NotCreator)?;
    require(header.status == status::WRITING, LockError::InvalidStatus)?;
    let end: usize = params.start as usize + params.levels.len();
    require(
        !params.levels.is_empty()
            && params.start <= header.levels_written
            && end <= header.num_levels as usize,
        LockError::InvalidWriteRange,
    )?;
    for level in &params.levels {
        validate_level(level)?;
    }

    write_levels(lock, params.start, &params.levels)?;
    header.levels_written = header.levels_written.max(end as u16);
    finish_writing_if_complete(lock, &mut header)?;
    write_header(lock, &header)
}

pub fn process_fund(program_id: &Pubkey, accounts: &[AccountView]) -> ProgramResult {
    let creator: &AccountView = account(accounts, 0)?;
    let lock: &AccountView = account(accounts, 1)?;
    let vault: &AccountView = account(accounts, 2)?;
    let market: &AccountView = account(accounts, 3)?;
    let base_mint: &AccountView = account(accounts, 4)?;
    let quote_mint: &AccountView = account(accounts, 5)?;
    let vault_base_token: &AccountView = account(accounts, 6)?;
    let vault_quote_token: &AccountView = account(accounts, 7)?;
    let market_base_vault: &AccountView = account(accounts, 8)?;
    let market_quote_vault: &AccountView = account(accounts, 9)?;
    let base_token_program: &AccountView = account(accounts, 10)?;
    let system_program: &AccountView = account(accounts, 11)?;
    let manifest_program: &AccountView = account(accounts, 12)?;
    let quote_token_program: &AccountView = account(accounts, 13)?;

    check_signer(creator)?;
    let mut header: LockHeader = read_header(lock, program_id)?;
    require(header.creator == *creator.pubkey(), LockError::NotCreator)?;
    require(header.status == status::READY, LockError::InvalidStatus)?;
    require(*vault.pubkey() == header.vault, LockError::InvalidVault)?;
    require(*market.pubkey() == header.market, LockError::InvalidMarket)?;
    // Re-read the market's mints rather than trusting the header alone.
    require(
        market_mints(market)? == (header.base_mint, header.quote_mint),
        LockError::InvalidMarket,
    )?;
    check_key(base_mint, &header.base_mint)?;
    check_key(quote_mint, &header.quote_mint)?;
    check_key(system_program, &solana_system_interface::program::ID)?;
    check_key(manifest_program, &manifest::ID)?;

    let (base_needed, quote_needed) = ladder_requirements(&read_levels(lock, &header)?)?;
    // Both mints are always checked: even an asks-only lock ends up holding
    // quote (filled levels flip into bids), so the quote's policy matters too.
    let base: MintInfo = mint_info(base_mint, true)?;
    let quote: MintInfo = mint_info(quote_mint, false)?;
    check_key(base_token_program, &base.program)?;
    check_key(quote_token_program, &quote.program)?;

    let epoch: u64 = Clock::get()?.epoch;
    let base_balance: u64 = vault_token_balance(
        vault_base_token,
        &header.base_mint,
        &header.vault,
        &base.program,
    )?;
    // Both balances are always read and deposited, even for an asks-only
    // ladder: after Fund the vault's token accounts are only used by Sweep's
    // quote payouts, so base left there would be stranded for good, and quote
    // would sit outside the seat. An account that doesn't exist yet reads as
    // empty.
    let quote_balance: u64 = vault_token_balance(
        vault_quote_token,
        &header.quote_mint,
        &header.vault,
        &quote.program,
    )?;
    // What the seat is credited after any Token-2022 transfer fee.
    let base_locked: u64 = base.net_of_fee(base_balance, epoch)?;
    let quote_locked: u64 = quote.net_of_fee(quote_balance, epoch)?;
    require(
        base_locked >= base_needed && quote_locked >= quote_needed,
        LockError::Underfunded,
    )?;

    let vault_bump: [u8; 1] = [header.vault_bump];
    let lock_key: Pubkey = *lock.pubkey();
    let signer_seeds: &[&[&[u8]]] = &[&[b"vault", lock_key.as_ref(), &vault_bump]];

    // The seat takes one block; the creator pays to grow the market if needed.
    ensure_free_blocks(market, creator, system_program, 2)?;
    invoke_signed(
        &claim_seat_instruction(&header.market, &header.vault),
        &[vault, market, system_program],
        signer_seeds,
    )?;
    // Everything the vault holds goes in, including any surplus beyond what
    // the ladder needs: it stays in the seat and can never leave.
    if base_balance > 0 {
        invoke_signed(
            &deposit_instruction(
                &header.market,
                &header.vault,
                &header.base_mint,
                base_balance,
                vault_base_token.pubkey(),
                base.program,
                None,
            ),
            &[
                vault,
                market,
                vault_base_token,
                market_base_vault,
                base_token_program,
                base_mint,
            ],
            signer_seeds,
        )?;
    }
    if quote_balance > 0 {
        invoke_signed(
            &deposit_instruction(
                &header.market,
                &header.vault,
                &header.quote_mint,
                quote_balance,
                vault_quote_token.pubkey(),
                quote.program,
                None,
            ),
            &[
                vault,
                market,
                vault_quote_token,
                market_quote_vault,
                quote_token_program,
                quote_mint,
            ],
            signer_seeds,
        )?;
    }

    header.status = status::LOCKED;
    header.base_locked = base_locked;
    header.quote_locked = quote_locked;
    header.base_supply = base.supply;
    header.flags = base.flags;
    header.quote_flags = quote.flags;
    header.funded_slot = Clock::get()?.slot;
    write_header(lock, &header)?;

    emit(&LockFunded {
        lock: lock_key,
        market: header.market,
        vault: header.vault,
        base_mint: header.base_mint,
        quote_mint: header.quote_mint,
        base_locked,
        quote_locked,
        base_supply: base.supply,
        flags: base.flags,
        quote_flags: quote.flags,
        _padding: [0; 6],
    });
    Ok(())
}

pub fn process_place_levels(
    program_id: &Pubkey,
    accounts: &[AccountView],
    data: &[u8],
) -> ProgramResult {
    let params: PlaceLevelsParams = PlaceLevelsParams::try_from_slice(data)
        .map_err(|_| ProgramError::InvalidInstructionData)?;
    let lock: &AccountView = account(accounts, 0)?;
    let vault: &AccountView = account(accounts, 1)?;
    let market: &AccountView = account(accounts, 2)?;
    let system_program: &AccountView = account(accounts, 3)?;
    let manifest_program: &AccountView = account(accounts, 4)?;
    let payer: &AccountView = account(accounts, 5)?;
    check_signer(payer)?;

    let mut header: LockHeader = read_header(lock, program_id)?;
    require(header.status == status::LOCKED, LockError::InvalidStatus)?;
    // Global orders a level crosses: with these Manifest trades with them
    // (or removes them if unbacked) and the careful path below rests what
    // filled; without them it fails the whole call, so anyone could block
    // the lock with one crossing global order.
    let globals: Globals = read_globals(&header, accounts.get(6..).unwrap_or(&[]))?;
    require(*vault.pubkey() == header.vault, LockError::InvalidVault)?;
    require(*market.pubkey() == header.market, LockError::InvalidMarket)?;
    check_key(system_program, &solana_system_interface::program::ID)?;
    check_key(manifest_program, &manifest::ID)?;
    // The first placement opens the book. Only the creator may make it for a
    // short while after funding, so a dev buy sent in the same transaction
    // lands before anyone else can trade (otherwise a bot could place the
    // levels itself the moment Fund lands and buy first). After the window
    // anyone may, so a lock can't be left unplaced if the creator vanishes.
    if header.levels_placed == 0 && *payer.pubkey() != header.creator {
        let open_from: u64 = header.funded_slot.saturating_add(CREATOR_FIRST_PLACE_SLOTS);
        require(Clock::get()?.slot > open_from, LockError::NotCreator)?;
    }
    let remaining: u16 = header.num_levels - header.levels_placed;
    require(
        params.count >= 1
            && params.count <= MAX_LEVELS_PER_PLACE
            && params.count as u16 <= remaining,
        LockError::InvalidCount,
    )?;

    let from: u16 = header.levels_placed;
    let levels: Vec<Level> = read_levels(lock, &header)?;
    let batch: &[Level] = &levels[from as usize..(from + params.count as u16) as usize];
    let place = Placer {
        header: &header,
        lock_key: *lock.pubkey(),
        vault,
        market,
        payer,
        system_program,
        globals,
    };

    // Levels actually placed by this call (fewer than asked on the careful
    // path below; the caller simply calls again).
    let placed: u16;
    if !batch_may_cross(market, batch)? {
        // Nothing on the book can match these levels: they all rest.
        // One block per order plus Manifest's spare reserve (after a batch,
        // BatchUpdate tops the free list back up toward five blocks at the
        // trader's expense); the payer grows the market so the vault never has
        // to.
        ensure_free_blocks(
            market,
            payer,
            system_program,
            params.count as u32 + MANIFEST_FREE_BLOCK_RESERVE,
        )?;
        place.orders(batch.iter().map(|l| place.level_order(l)).collect())?;
        placed = batch.len() as u16;
    } else {
        // Some level would fill against an order already on the book. Manifest
        // only flips a *resting* reverse order when it fills; what an incoming
        // one fills as a taker just lands in the trader's seat. For the lock
        // that would leave value idle forever (the vault never withdraws) and
        // skip the floor a fill should create. So place these one by one and
        // rest whatever each level filled as the reverse order Manifest would
        // have made: an ask's proceeds as a bid at its flip price, a bid's
        // tokens as an ask at its flip price.
        ensure_free_blocks(
            market,
            payer,
            system_program,
            // Each level, its corrective orders, and room for the reverse
            // orders they take against to flip.
            2 * (MAX_FLIP_CORRECTIONS + 1) * MAX_LEVELS_PER_CAREFUL_PLACE as u32
                + MANIFEST_FREE_BLOCK_RESERVE,
        )?;
        // Each level costs up to two CPIs and their allocations on a heap
        // that is never freed, so this path does a few levels per call.
        let careful: &[Level] = &batch[..batch.len().min(MAX_LEVELS_PER_CAREFUL_PLACE as usize)];
        placed = careful.len() as u16;
        let now_slot: u32 = Clock::get()?.slot as u32;
        for level in careful {
            // Place the level, then rest whatever filled as a taker the way
            // Manifest would have had the order been resting:
            // - an ask's proceeds as a bid at its flip price (the floor);
            // - a bid's purchase as an ask at its flip price.
            // Queue entries are (amount, mantissa, exponent, is_bid), where the
            // amount is base atoms for an ask and a quote budget for a bid: a
            // bid is sized when placed so it spends its whole budget in one
            // order (`bid_size_for_budget`). After that nothing in the queue
            // can cross again (the book is never crossed, and every follow-up
            // rests on the far side of what it just traded with), so what's
            // left at the cap is rounding-sized: the bound is for safety.
            let price0 = level_price(level)?;
            let first_amount: u64 = if level.is_bid == 1 {
                price0
                    .checked_quote_for_base(BaseAtoms::new(level.base_atoms), true)?
                    .as_u64()
            } else {
                level.base_atoms
            };
            let mut queue: Vec<(u64, u32, i8, bool)> = vec![(
                first_amount,
                level.price_mantissa,
                level.price_exponent,
                level.is_bid == 1,
            )];
            // First in, first out: a purchase is re-offered before any
            // rounding remainder buys more.
            let mut next: usize = 0;
            while next < queue.len() && next <= MAX_FLIP_CORRECTIONS as usize {
                let (amount, mantissa, exponent, is_bid) = queue[next];
                next += 1;
                let price =
                    QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(mantissa, exponent)
                        .map_err(|_| LockError::InvalidLevel)?;
                let size: u64 = if is_bid {
                    bid_size_for_budget(market, amount, price, now_slot, place.globals.base_global)?
                } else {
                    amount
                };
                if size == 0 {
                    continue;
                }
                let (base_before, quote_before) = vault_free(market, vault)?;
                place.orders(vec![place.reverse(size, mantissa, exponent, is_bid)])?;
                let (base_after, quote_after) = vault_free(market, vault)?;
                let flip = flip_price(mantissa, exponent, is_bid, header.spread);
                if is_bid {
                    // Tokens bought as a taker: offer them back.
                    let bought: u64 = base_after.saturating_sub(base_before);
                    if let (Some((m, e)), true) = (flip, bought > 0) {
                        queue.push((bought, m, e, false));
                    }
                    // Budget the bid didn't spend (rounding): more bid at the
                    // same price.
                    let saved: u64 = unspent_bid_budget(amount, quote_before, quote_after)?;
                    if saved > 0 {
                        queue.push((saved, mantissa, exponent, true));
                    }
                } else {
                    // Sold as a taker: the proceeds become the floor.
                    let proceeds: u64 = quote_after.saturating_sub(quote_before);
                    if let (Some((m, e)), true) = (flip, proceeds > 0) {
                        queue.push((proceeds, m, e, true));
                    }
                }
            }
        }
    }

    let lock_key: Pubkey = *lock.pubkey();
    header.levels_placed = from + placed;
    let sealed: bool = header.levels_placed == header.num_levels;
    if sealed {
        header.status = status::SEALED;
        header.sealed_slot = Clock::get()?.slot;
    }
    write_header(lock, &header)?;

    emit(&LevelsPlaced {
        lock: lock_key,
        market: header.market,
        vault: header.vault,
        from,
        count: placed,
        levels_placed: header.levels_placed,
        sealed: sealed as u8,
        _padding: 0,
    });
    Ok(())
}

// ---- Sweep ----------------------------------------------------------------

/// Supply, decimals and whether a mint authority is set, for a classic SPL
/// Token or Token-2022 mint.
fn mint_supply_and_decimals(mint: &AccountView) -> Result<(u64, u8, bool), ProgramError> {
    let program: Pubkey = mint.owner_pubkey();
    let data = mint.try_borrow()?;
    if program == spl_token::ID {
        require(
            data.len() == MINT_LEN && data[45] == 1,
            LockError::InvalidMint,
        )?;
        return Ok((
            u64::from_le_bytes(data[36..44].try_into().unwrap()),
            data[44],
            data[0..4] != [0, 0, 0, 0],
        ));
    }
    require(
        program == spl_token_2022_interface::ID,
        LockError::InvalidMint,
    )?;
    let state =
        StateWithExtensions::<Mint2022>::unpack(&data).map_err(|_| LockError::InvalidMint)?;
    require(state.base.is_initialized, LockError::InvalidMint)?;
    Ok((
        state.base.supply,
        state.base.decimals,
        state.base.mint_authority.is_some(),
    ))
}

/// (mint, owner, amount) of an initialized token account under `program`.
fn token_account(
    token: &AccountView,
    program: &Pubkey,
) -> Result<(Pubkey, Pubkey, u64), ProgramError> {
    require(
        token.owner_pubkey() == *program,
        LockError::InvalidTokenAccount,
    )?;
    let data = token.try_borrow()?;
    let shape_ok: bool = data.len() == TOKEN_ACCOUNT_LEN
        || (*program != spl_token::ID
            && data.len() > TOKEN_ACCOUNT_LEN
            && data[TOKEN_ACCOUNT_LEN] == 2);
    require(shape_ok && data[108] == 1, LockError::InvalidTokenAccount)?;
    Ok((
        Pubkey::new_from_array(data[0..32].try_into().unwrap()),
        Pubkey::new_from_array(data[32..64].try_into().unwrap()),
        u64::from_le_bytes(data[64..72].try_into().unwrap()),
    ))
}

/// The smallest reverse-order price at or above `price`, as (mantissa,
/// exponent). Manifest stores prices as u128 × 10^-18 and rests reverse
/// orders from a mantissa and exponent, so a price Manifest computed (a flip)
/// may not be expressible exactly; rounding up keeps a re-placed bid at least
/// as good for sellers (by under one part in 10^8).
fn price_at_or_above(price: QuoteAtomsPerBaseAtom) -> Option<(u32, i8)> {
    let words: [u64; 2] = bytemuck::cast(price);
    let value: u128 = (words[1] as u128) << 64 | words[0] as u128;
    let mut scale: u128 = 1; // 10^(exponent + 18) at MIN_EXP (-18)
    for exponent in QuoteAtomsPerBaseAtom::MIN_EXP..=MAX_REVERSE_PRICE_EXPONENT {
        let mantissa: u128 = value.div_ceil(scale);
        if mantissa == 0 {
            return None;
        }
        if mantissa <= u32::MAX as u128 {
            return Some((mantissa as u32, exponent));
        }
        scale = scale.checked_mul(10)?;
    }
    None
}

/// Pays out quote the lock's bids can never need, half to the creator and
/// half to `FEE_WALLET`. Only those two may send it, at any time after
/// sealing, and only once the base mint has no mint authority.
///
/// Two things are kept. Holders: every base atom outside the lock could be
/// sold into the lock's bids, best price first, filling the vault's highest
/// bids up to the circulating supply. The creator's floor: whatever quote was
/// locked at funding (`quote_locked`, the ladder's bids plus any surplus)
/// stays locked as an amount, at least. So bids are kept, best first, until
/// both are met; the bid where that happens is trimmed to just what's needed
/// (cancelled and re-placed as the same reverse order at its price, rounded
/// up); bids below are cancelled (lowest first, `MAX_SWEEP_CANCELS` per
/// call); and the freed quote, with any other idle quote in the seat beyond
/// what the reserve still needs, is withdrawn and split. Holders can still
/// sell everything at the prices they could before, or a hair better.
/// Volume keeps adding floor (each fill flips into a new reverse order); a
/// sweep only takes the part no supply exists to reach.
pub fn process_sweep(program_id: &Pubkey, accounts: &[AccountView]) -> ProgramResult {
    let lock: &AccountView = account(accounts, 0)?;
    let vault: &AccountView = account(accounts, 1)?;
    let market: &AccountView = account(accounts, 2)?;
    let base_mint: &AccountView = account(accounts, 3)?;
    let quote_mint: &AccountView = account(accounts, 4)?;
    let vault_quote_token: &AccountView = account(accounts, 5)?;
    let market_quote_vault: &AccountView = account(accounts, 6)?;
    let creator_quote_token: &AccountView = account(accounts, 7)?;
    let fee_quote_token: &AccountView = account(accounts, 8)?;
    let quote_token_program: &AccountView = account(accounts, 9)?;
    let system_program: &AccountView = account(accounts, 10)?;
    let manifest_program: &AccountView = account(accounts, 11)?;
    let caller: &AccountView = account(accounts, 12)?;

    check_signer(caller)?;
    let header: LockHeader = read_header(lock, program_id)?;
    require(
        *caller.pubkey() == header.creator || *caller.pubkey() == FEE_WALLET,
        LockError::NotSweeper,
    )?;
    require(header.status == status::SEALED, LockError::InvalidStatus)?;
    require(*vault.pubkey() == header.vault, LockError::InvalidVault)?;
    require(*market.pubkey() == header.market, LockError::InvalidMarket)?;
    check_key(base_mint, &header.base_mint)?;
    check_key(quote_mint, &header.quote_mint)?;
    check_key(system_program, &solana_system_interface::program::ID)?;
    check_key(manifest_program, &manifest::ID)?;
    let quote_program: Pubkey = quote_mint.owner_pubkey();
    check_key(quote_token_program, &quote_program)?;

    // Where the quote may go: the creator's and the fee wallet's accounts for
    // this quote mint, through the vault's own account (Manifest withdraws
    // only to the trader's).
    let (mint, owner, _) = token_account(creator_quote_token, &quote_program)?;
    require(
        mint == header.quote_mint && owner == header.creator,
        LockError::InvalidRecipient,
    )?;
    let (mint, owner, _) = token_account(fee_quote_token, &quote_program)?;
    require(
        mint == header.quote_mint && owner == FEE_WALLET,
        LockError::InvalidRecipient,
    )?;
    let (mint, owner, _) = token_account(vault_quote_token, &quote_program)?;
    require(
        mint == header.quote_mint && owner == header.vault,
        LockError::InvalidTokenAccount,
    )?;

    // While the base mint can still mint, supply has no ceiling: tokens
    // minted later could sell into the floor, and the surplus a sweep would
    // take is what would otherwise absorb them. So nothing is surplus until
    // the authority is gone (checked now, not at funding: revoking later
    // makes a lock sweepable).
    let (supply, _, mintable) = mint_supply_and_decimals(base_mint)?;
    require(
        !mintable && !is_native_mint(base_mint.pubkey()),
        LockError::MintAuthorityLive,
    )?;
    let (_, quote_decimals, _) = mint_supply_and_decimals(quote_mint)?;

    // The creator's own floor: quote deposited at funding stays locked. The
    // kept bids (and, if they fall short, free quote) always hold at least
    // this much. Zero for an asks-only ladder unless someone sent quote first.
    let reserve: u64 = header.quote_locked;

    // Which bids are surplus. Read-only pass over the book.
    let mut lowest: [(u64, DataIndex); MAX_SWEEP_CANCELS] = [(0, 0); MAX_SWEEP_CANCELS];
    let mut excess: usize = 0;
    // The bid where the keep conditions are met partway: (sequence, index,
    // atoms needed from it, its price).
    let mut boundary: Option<(u64, DataIndex, u64, QuoteAtomsPerBaseAtom)> = None;
    let (circulating, covered, kept_quote, best_ask) = {
        let data = market.try_borrow()?;
        let book = get_dynamic_account::<MarketFixed>(&data);
        let trader: DataIndex = book.get_trader_index(vault.pubkey());
        let (free_base, _) = book.get_trader_balance(vault.pubkey());
        // Base the lock holds: free in its seat or offered in its asks.
        let mut held: u64 = free_base.as_u64();
        for (_, order) in book.get_asks().iter::<RestingOrder>() {
            if order.get_trader_index() == trader {
                held = held.saturating_add(order.get_num_base_atoms().as_u64());
            }
        }
        let best_ask: Option<QuoteAtomsPerBaseAtom> = book
            .get_asks()
            .iter::<RestingOrder>()
            .next()
            .map(|(_, o)| o.get_price());
        let circulating: u64 = supply.saturating_sub(held);
        // Best bid first: keep bids until they both cover the circulating
        // supply and hold the creator's reserve.
        let mut covered: u64 = 0;
        let mut kept_quote: u64 = 0;
        for (index, order) in book.get_bids().iter::<RestingOrder>() {
            if order.get_trader_index() != trader {
                continue;
            }
            let size: u64 = order.get_num_base_atoms().as_u64();
            let price: QuoteAtomsPerBaseAtom = order.get_price();
            if covered < circulating || kept_quote < reserve {
                // Atoms still needed from this bid for each condition.
                let for_cover: u64 = circulating.saturating_sub(covered);
                let for_reserve: u64 = price
                    .checked_base_for_quote(
                        QuoteAtoms::new(reserve.saturating_sub(kept_quote)),
                        true,
                    )?
                    .as_u64();
                let needed: u64 = for_cover.max(for_reserve);
                let take: u64 = if size > needed {
                    boundary = Some((order.get_sequence_number(), index, needed, price));
                    needed
                } else {
                    size
                };
                covered = covered.saturating_add(take);
                kept_quote = kept_quote.saturating_add(
                    price
                        .checked_quote_for_base(BaseAtoms::new(take), true)?
                        .as_u64(),
                );
            } else {
                // Remember the lowest-priced ones (they come last).
                lowest[excess % MAX_SWEEP_CANCELS] = (order.get_sequence_number(), index);
                excess += 1;
            }
        }
        (circulating, covered, kept_quote, best_ask)
    };

    let mut cancels: Vec<CancelOrderParams> = lowest[..excess.min(MAX_SWEEP_CANCELS)]
        .iter()
        .map(|(sequence, index)| CancelOrderParams::new_with_hint(*sequence, Some(*index)))
        .collect();
    let mut orders: Vec<PlaceOrderParams> = vec![];
    if let Some((sequence, index, needed, price)) = boundary {
        // Re-place only what the circulating supply could sell into, at the
        // same price or a hair above. Skipped if that would reach the best
        // ask (it would trade instead of resting); the bid stays whole.
        if let Some((mantissa, exponent)) = price_at_or_above(price) {
            let new_price =
                QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(mantissa, exponent)
                    .map_err(|_| LockError::InvalidLevel)?;
            if best_ask.is_none_or(|ask| new_price < ask) {
                cancels.push(CancelOrderParams::new_with_hint(sequence, Some(index)));
                orders.push(PlaceOrderParams::new(
                    needed,
                    mantissa,
                    exponent,
                    true,
                    OrderType::Reverse,
                    header.spread,
                ));
            }
        }
    }

    let lock_key: Pubkey = *lock.pubkey();
    let place = Placer {
        header: &header,
        lock_key,
        vault,
        market,
        payer: caller,
        system_program,
        // Sweep's one re-placed bid never reaches the best ask, so it can't
        // cross a global order.
        globals: Globals::default(),
    };
    let bids_cancelled: usize = cancels.len();
    if !cancels.is_empty() {
        if !orders.is_empty() {
            // The re-placed bid takes a block (and Manifest's spare reserve
            // after it); the caller pays to grow the market if needed.
            ensure_free_blocks(
                market,
                caller,
                system_program,
                1 + MANIFEST_FREE_BLOCK_RESERVE,
            )?;
        }
        place.batch(cancels, orders)?;
    }

    let vault_bump: [u8; 1] = [header.vault_bump];
    let seeds: &[&[&[u8]]] = &[&[b"vault", lock_key.as_ref(), &vault_bump]];

    // Everything idle in the seat's quote: the cancelled bids and trimmed
    // part, plus any rounding dust or funding surplus no order can use. If
    // the kept bids hold less than the reserve (holders sold into the floor,
    // or the creator deposited more than the ladder needed), that much stays.
    let (_, free_quote) = vault_free(market, vault)?;
    let withdraw: u64 = free_quote.saturating_sub(reserve.saturating_sub(kept_quote));
    if withdraw > 0 {
        invoke_signed(
            &withdraw_instruction(
                &header.market,
                &header.vault,
                &header.quote_mint,
                withdraw,
                vault_quote_token.pubkey(),
                quote_program,
                None,
            ),
            &[
                vault,
                market,
                vault_quote_token,
                market_quote_vault,
                quote_token_program,
                quote_mint,
            ],
            seeds,
        )?;
    }

    // What arrived (net of any transfer fee), plus anything sent to the
    // vault's account directly.
    let (_, _, withdrawn) = token_account(vault_quote_token, &quote_program)?;
    require(withdrawn > 0, LockError::NothingToSweep)?;
    let to_creator: u64 = withdrawn / 2;
    let to_fee_wallet: u64 = withdrawn - to_creator;
    for (destination, amount) in [
        (creator_quote_token, to_creator),
        (fee_quote_token, to_fee_wallet),
    ] {
        if amount == 0 {
            continue;
        }
        let transfer = spl_token_2022_interface::instruction::transfer_checked(
            &quote_program,
            vault_quote_token.pubkey(),
            quote_mint.pubkey(),
            destination.pubkey(),
            vault.pubkey(),
            &[],
            amount,
            quote_decimals,
        )
        .map_err(|_| ProgramError::IncorrectProgramId)?;
        invoke_signed(
            &transfer,
            &[vault_quote_token, quote_mint, destination, vault],
            seeds,
        )?;
    }

    emit(&Swept {
        lock: lock_key,
        market: header.market,
        creator: header.creator,
        circulating,
        covered,
        withdrawn,
        to_creator,
        to_fee_wallet,
        bids_cancelled: bids_cancelled as u16,
        more: (excess > MAX_SWEEP_CANCELS) as u8,
        _padding: [0; 5],
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unspent_bid_budget_never_hides_an_overspend() {
        let overflow: ProgramError = LockError::NumericalOverflow.into();
        // Spent exactly the budget, or less (rounding comes back as more bid).
        assert_eq!(unspent_bid_budget(100, 1_000, 900), Ok(0));
        assert_eq!(unspent_bid_budget(100, 1_000, 950), Ok(50));
        assert_eq!(unspent_bid_budget(100, 1_000, 1_000), Ok(100));
        // Spent more than the budget: later levels' quote.
        assert_eq!(unspent_bid_budget(100, 1_000, 0), Err(overflow.clone()));
        assert_eq!(unspent_bid_budget(100, 1_000, 899), Err(overflow.clone()));
        // Free quote went up during a bid: not something a bid does.
        assert_eq!(unspent_bid_budget(100, 1_000, 1_001), Err(overflow));
    }
}
