//! Instruction handlers.
//!
//! THE GUARANTEE, and how to check it: the vault PDA ["vault", lock] is the
//! Manifest trader that owns every locked order and balance. Only this
//! program can sign for it, and this file signs for it in exactly three
//! places, all with instructions built by Manifest's own builders:
//!
//! - `claim_seat_instruction` (in `process_fund`)
//! - `deposit_instruction` (in `process_fund`), funds moving INTO the seat
//! - `batch_update_instruction` with an empty cancel list (in
//!   `process_place_levels`), orders placed from stored levels only
//!
//! There is no `Withdraw`, no cancel, no close and no authority change, so
//! nothing that reaches the seat can ever leave it except by trading against
//! the locked orders. The only other signed CPIs are the system program's
//! `create_account` (or `allocate` + `assign`, if someone pre-funded the
//! address) for the lock account itself, signed with the lock seeds.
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
use manifest::{
    program::{
        batch_update::PlaceOrderParams, batch_update_instruction, claim_seat_instruction,
        deposit_instruction, expand_market_instruction, get_dynamic_account, invoke,
        invoke_signed,
    },
    quantities::{BaseAtoms, QuoteAtomsPerBaseAtom, WrapperU64},
    state::{
        MarketFixed, OrderType, ADVANCED_ORDER_FEE_LAMPORTS, MARKET_FIXED_DISCRIMINANT,
        MARKET_FIXED_SIZE,
    },
    validation::AccountViewExt,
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
    events::{emit, LevelsPlaced, LockCreated, LockFunded},
    instruction::{CreateLockParams, LevelParams, PlaceLevelsParams, WriteLevelsParams},
    lock_seeds,
    state::{
        flags, lock_account_size, status, Level, LockHeader, LEVEL_SIZE, LOCK_DISCRIMINANT,
        LOCK_HEADER_SIZE, LOCK_VERSION, MAX_LEVELS, MAX_REVERSE_PRICE_EXPONENT, MAX_SPREAD,
        MIN_SPREAD,
    },
    vault_seeds,
};

/// Most levels one `PlaceLevels` call places. Bounded by compute; benchmark
/// before raising.
pub const MAX_LEVELS_PER_PLACE: u8 = 25;

/// Slots after funding (~60s) during which only the creator may make the
/// first placement.
pub const CREATOR_FIRST_PLACE_SLOTS: u64 = 150;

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
    accounts.get(index).ok_or(ProgramError::NotEnoughAccountKeys)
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

// ---- Lock account access --------------------------------------------------

fn read_header(lock: &AccountView, program_id: &Pubkey) -> Result<LockHeader, ProgramError> {
    require(lock.owner_pubkey() == *program_id, LockError::InvalidLockAccount)?;
    let data = lock.try_borrow()?;
    require(data.len() >= LOCK_HEADER_SIZE, LockError::InvalidLockAccount)?;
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
    require(market.owner_pubkey() == manifest::ID, LockError::InvalidMarket)?;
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
                Ok(amount.checked_sub(fee).ok_or(LockError::NumericalOverflow)?)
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
    let mut bits: u8 = 0;

    if program == spl_token::ID {
        require(data.len() == MINT_LEN && data[45] == 1, LockError::InvalidMint)?;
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

    require(program == spl_token_2022_interface::ID, LockError::InvalidMint)?;
    let state = StateWithExtensions::<Mint2022>::unpack(&data)
        .map_err(|_| LockError::InvalidMint)?;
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
    require(token.owner_pubkey() == *program, LockError::InvalidTokenAccount)?;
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

/// Marks the lock READY once every level is written and the ladder is sound.
fn finish_writing_if_complete(
    lock: &AccountView,
    header: &mut LockHeader,
) -> ProgramResult {
    if header.levels_written == header.num_levels {
        validate_ladder(&read_levels(lock, header)?)?;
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
        &[b"lock", market.pubkey().as_ref(), creator.pubkey().as_ref(), &lock_id_le, &[bump]],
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
    let params: WriteLevelsParams =
        WriteLevelsParams::try_from_slice(data).map_err(|_| ProgramError::InvalidInstructionData)?;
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
    let base_balance: u64 =
        vault_token_balance(vault_base_token, &header.base_mint, &header.vault, &base.program)?;
    // The quote token account is only read (and deposited) when bids need it.
    let quote_balance: u64 = if quote_needed > 0 {
        vault_token_balance(vault_quote_token, &header.quote_mint, &header.vault, &quote.program)?
    } else {
        0
    };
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
            &[vault, market, vault_base_token, market_base_vault, base_token_program, base_mint],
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
            &[vault, market, vault_quote_token, market_quote_vault, quote_token_program, quote_mint],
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
    let params: PlaceLevelsParams =
        PlaceLevelsParams::try_from_slice(data).map_err(|_| ProgramError::InvalidInstructionData)?;
    let lock: &AccountView = account(accounts, 0)?;
    let vault: &AccountView = account(accounts, 1)?;
    let market: &AccountView = account(accounts, 2)?;
    let system_program: &AccountView = account(accounts, 3)?;
    let manifest_program: &AccountView = account(accounts, 4)?;
    let payer: &AccountView = account(accounts, 5)?;
    check_signer(payer)?;

    let mut header: LockHeader = read_header(lock, program_id)?;
    require(header.status == status::LOCKED, LockError::InvalidStatus)?;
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
    let orders: Vec<PlaceOrderParams> = levels[from as usize..(from + params.count as u16) as usize]
        .iter()
        .map(|level| {
            PlaceOrderParams::new(
                level.base_atoms,
                level.price_mantissa,
                level.price_exponent,
                level.is_bid == 1,
                OrderType::Reverse,
                header.spread,
            )
        })
        .collect();

    // Manifest charges the batch's trader (the vault) a flat fee for placing
    // reverse orders. The caller covers it, plus the vault's rent-exempt
    // minimum the first time, which then stays in the vault for good.
    let needed: u64 = Rent::get()?
        .try_minimum_balance(0)?
        .checked_add(ADVANCED_ORDER_FEE_LAMPORTS)
        .ok_or(LockError::NumericalOverflow)?;
    let held: u64 = vault.lamports();
    if held < needed {
        // Unsigned: the payer signed the transaction; nothing signs for the vault.
        invoke(
            &solana_system_interface::instruction::transfer(
                payer.pubkey(),
                vault.pubkey(),
                needed - held,
            ),
            &[payer, vault, system_program],
        )?;
    }

    // One block per order placed, plus Manifest's spare reserve: after a
    // batch, BatchUpdate tops the free list back up toward five blocks at the
    // trader's expense. The payer grows the market up front so the vault
    // never has to.
    ensure_free_blocks(
        market,
        payer,
        system_program,
        params.count as u32 + MANIFEST_FREE_BLOCK_RESERVE,
    )?;

    let vault_bump: [u8; 1] = [header.vault_bump];
    let lock_key: Pubkey = *lock.pubkey();
    invoke_signed(
        &batch_update_instruction(
            &header.market,
            &header.vault,
            None,
            // No cancels, ever.
            vec![],
            orders,
            None,
            None,
            None,
            None,
        ),
        &[vault, market, system_program],
        &[&[b"vault", lock_key.as_ref(), &vault_bump]],
    )?;

    header.levels_placed = from + params.count as u16;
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
        count: params.count as u16,
        levels_placed: header.levels_placed,
        sealed: sealed as u8,
        _padding: 0,
    });
    Ok(())
}
