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
//! the locked orders. The only other signed CPI is the system program's
//! `create_account` for the lock account itself, signed with the lock seeds.

use borsh::BorshDeserialize;
use manifest::{
    program::{
        batch_update::PlaceOrderParams, batch_update_instruction, claim_seat_instruction,
        deposit_instruction, invoke_signed,
    },
    quantities::{BaseAtoms, QuoteAtomsPerBaseAtom, WrapperU64},
    state::{MarketFixed, OrderType, MARKET_FIXED_DISCRIMINANT, MARKET_FIXED_SIZE},
    utils::create_account,
    validation::AccountViewExt,
};
use pinocchio::{
    account::AccountView,
    error::ProgramError,
    sysvars::{clock::Clock, rent::Rent, Sysvar},
    ProgramResult,
};
use solana_program::pubkey::Pubkey;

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

/// Balance of a token account the vault owns for `mint`. An account that
/// does not exist yet counts as empty, so a pure-ask lock needs no quote
/// account (and vice versa).
fn vault_token_balance(
    token: &AccountView,
    mint: &Pubkey,
    vault: &Pubkey,
) -> Result<u64, ProgramError> {
    if token.data_len() == 0 {
        return Ok(0);
    }
    require(token.owner_pubkey() == spl_token::ID, LockError::InvalidTokenAccount)?;
    let data = token.try_borrow()?;
    require(data.len() == TOKEN_ACCOUNT_LEN, LockError::InvalidTokenAccount)?;
    require(
        data[0..32] == mint.to_bytes() && data[32..64] == vault.to_bytes() && data[108] == 1,
        LockError::InvalidTokenAccount,
    )?;
    Ok(u64::from_le_bytes(data[64..72].try_into().unwrap()))
}

/// (supply, flags) of a classic SPL mint.
fn mint_info(mint: &AccountView) -> Result<(u64, u8), ProgramError> {
    require(mint.owner_pubkey() == spl_token::ID, LockError::InvalidMint)?;
    let data = mint.try_borrow()?;
    require(data.len() == MINT_LEN && data[45] == 1, LockError::InvalidMint)?;
    let supply: u64 = u64::from_le_bytes(data[36..44].try_into().unwrap());
    let mut bits: u8 = 0;
    if data[0..4] != [0, 0, 0, 0] {
        bits |= flags::MINT_AUTHORITY_LIVE;
    }
    if data[46..50] != [0, 0, 0, 0] {
        bits |= flags::FREEZE_AUTHORITY_LIVE;
    }
    Ok((supply, bits))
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

    create_account(
        creator,
        lock,
        system_program,
        program_id,
        &Rent::get()?,
        lock_account_size(params.num_levels) as u64,
        vec![
            b"lock".to_vec(),
            market.pubkey().to_bytes().to_vec(),
            creator.pubkey().to_bytes().to_vec(),
            lock_id_le.to_vec(),
            vec![bump],
        ],
    )?;

    let mut header: LockHeader = LockHeader {
        discriminant: LOCK_DISCRIMINANT,
        version: LOCK_VERSION,
        status: status::WRITING,
        bump,
        vault_bump,
        flags: 0,
        _padding0: [0; 3],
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
    let token_program: &AccountView = account(accounts, 10)?;
    let system_program: &AccountView = account(accounts, 11)?;
    let manifest_program: &AccountView = account(accounts, 12)?;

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
    check_key(token_program, &spl_token::ID)?;
    check_key(system_program, &solana_system_interface::program::ID)?;
    check_key(manifest_program, &manifest::ID)?;

    let (base_needed, quote_needed) = ladder_requirements(&read_levels(lock, &header)?)?;
    let (base_supply, mint_flags) = mint_info(base_mint)?;
    let base_balance: u64 = vault_token_balance(vault_base_token, &header.base_mint, &header.vault)?;
    // The quote side is only read (and deposited) when bids need it, so an
    // asks-only lock can quote any token Manifest trades, Token-2022 included.
    let quote_balance: u64 = if quote_needed > 0 {
        mint_info(quote_mint)?;
        vault_token_balance(vault_quote_token, &header.quote_mint, &header.vault)?
    } else {
        0
    };
    require(
        base_balance >= base_needed && quote_balance >= quote_needed,
        LockError::Underfunded,
    )?;

    let vault_bump: [u8; 1] = [header.vault_bump];
    let lock_key: Pubkey = *lock.pubkey();
    let signer_seeds: &[&[&[u8]]] = &[&[b"vault", lock_key.as_ref(), &vault_bump]];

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
                spl_token::ID,
                None,
            ),
            &[vault, market, vault_base_token, market_base_vault, token_program, base_mint],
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
                spl_token::ID,
                None,
            ),
            &[vault, market, vault_quote_token, market_quote_vault, token_program, quote_mint],
            signer_seeds,
        )?;
    }

    header.status = status::LOCKED;
    header.base_locked = base_balance;
    header.quote_locked = quote_balance;
    header.base_supply = base_supply;
    header.flags = mint_flags;
    header.funded_slot = Clock::get()?.slot;
    write_header(lock, &header)?;

    emit(&LockFunded {
        lock: lock_key,
        market: header.market,
        vault: header.vault,
        base_mint: header.base_mint,
        quote_mint: header.quote_mint,
        base_locked: base_balance,
        quote_locked: quote_balance,
        base_supply,
        flags: mint_flags,
        _padding: [0; 7],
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

    let mut header: LockHeader = read_header(lock, program_id)?;
    require(header.status == status::LOCKED, LockError::InvalidStatus)?;
    require(*vault.pubkey() == header.vault, LockError::InvalidVault)?;
    require(*market.pubkey() == header.market, LockError::InvalidMarket)?;
    check_key(system_program, &solana_system_interface::program::ID)?;
    check_key(manifest_program, &manifest::ID)?;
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
