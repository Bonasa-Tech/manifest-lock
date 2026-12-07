//! Instructions. Data is a one byte tag followed by the Borsh params.
//!
//! There are exactly five. Only `Sweep` moves funds out of the seat, and only
//! quote that no holder could reach and that isn't the creator's locked floor
//! (see `process_sweep`):
//!
//! | tag | name          | who        | does                                         |
//! |-----|---------------|------------|----------------------------------------------|
//! | 0   | CreateLock    | creator    | creates the lock account, writes levels      |
//! | 1   | WriteLevels   | creator    | writes more levels (before funding only)     |
//! | 2   | Fund          | creator    | claims the vault's seat, deposits everything |
//! | 3   | PlaceLevels   | anyone     | places the next stored levels                |
//! | 4   | Sweep         | creator or fee wallet | pays out surplus bids: half each |

use borsh::{BorshDeserialize, BorshSerialize};
use solana_program::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
};

use crate::state::{get_lock_address, get_vault_address, Level};

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockInstruction {
    /// Accounts:
    /// 0. `[writable, signer]` creator (pays rent)
    /// 1. `[writable]` lock, PDA ["lock", market, creator, lock_id LE]
    /// 2. `[]` vault, PDA ["vault", lock]
    /// 3. `[]` market (Manifest)
    /// 4. `[]` system program
    CreateLock = 0,
    /// Accounts:
    /// 0. `[signer]` creator
    /// 1. `[writable]` lock
    WriteLevels = 1,
    /// Accounts:
    /// 0. `[writable, signer]` creator (pays to grow the market if needed)
    /// 1. `[writable]` lock
    /// 2. `[writable]` vault
    /// 3. `[writable]` market
    /// 4. `[]` base mint
    /// 5. `[]` quote mint
    /// 6. `[writable]` vault's base token account (may be uninitialized if no asks)
    /// 7. `[writable]` vault's quote token account (may be uninitialized; any
    ///    balance it holds is deposited, bids or not)
    /// 8. `[writable]` market base vault
    /// 9. `[writable]` market quote vault
    /// 10. `[]` base mint's token program (SPL Token or Token-2022)
    /// 11. `[]` system program
    /// 12. `[]` Manifest program
    /// 13. `[]` quote mint's token program (SPL Token or Token-2022)
    Fund = 2,
    /// Accounts:
    /// 0. `[writable]` lock
    /// 1. `[writable]` vault
    /// 2. `[writable]` market
    /// 3. `[]` system program
    /// 4. `[]` Manifest program
    /// 5. `[writable, signer]` payer: covers Manifest's reverse-order fee
    ///    (and the vault's rent-exempt minimum on the first call), and grows
    ///    the market if it lacks free blocks for the orders
    ///
    /// Optional, up to once per side of the market, so levels can trade
    /// with Manifest global orders (without them, a level that crosses one
    /// fails the whole call):
    /// 6+5k. `[]` the side's mint (base or quote)
    /// 7+5k. `[writable]` its Manifest global, PDA ["global", mint]
    /// 8+5k. `[writable]` its global vault, PDA ["global-vault", mint]
    /// 9+5k. `[writable]` the market's vault for that mint
    /// 10+5k. `[]` the mint's token program
    PlaceLevels = 3,
    /// Accounts:
    /// 0. `[]` lock (SEALED)
    /// 1. `[writable]` vault
    /// 2. `[writable]` market
    /// 3. `[]` base mint (for its supply)
    /// 4. `[]` quote mint
    /// 5. `[writable]` vault's quote token account (owned by the vault)
    /// 6. `[writable]` market quote vault
    /// 7. `[writable]` creator's quote token account (half)
    /// 8. `[writable]` `FEE_WALLET`'s quote token account (half)
    /// 9. `[]` quote mint's token program
    /// 10. `[]` system program
    /// 11. `[]` Manifest program
    /// 12. `[writable, signer]` caller: the lock's creator or `FEE_WALLET`;
    ///     pays Manifest's fee when a bid is trimmed and re-placed
    Sweep = 4,
}

impl TryFrom<u8> for LockInstruction {
    type Error = ();
    fn try_from(tag: u8) -> Result<Self, ()> {
        match tag {
            0 => Ok(Self::CreateLock),
            1 => Ok(Self::WriteLevels),
            2 => Ok(Self::Fund),
            3 => Ok(Self::PlaceLevels),
            4 => Ok(Self::Sweep),
            _ => Err(()),
        }
    }
}

/// A level as it travels in instruction data.
#[derive(BorshSerialize, BorshDeserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelParams {
    pub base_atoms: u64,
    pub price_mantissa: u32,
    pub price_exponent: i8,
    pub is_bid: bool,
}

impl From<LevelParams> for Level {
    fn from(p: LevelParams) -> Self {
        Level {
            base_atoms: p.base_atoms,
            price_mantissa: p.price_mantissa,
            price_exponent: p.price_exponent,
            is_bid: p.is_bid as u8,
            _padding: [0; 2],
        }
    }
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone)]
pub struct CreateLockParams {
    pub lock_id: u64,
    /// Reverse spread, 1/100_000 units (1% = 1_000).
    pub spread: u32,
    pub num_levels: u16,
    /// The first levels; the rest follow in `WriteLevels`.
    pub levels: Vec<LevelParams>,
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone)]
pub struct WriteLevelsParams {
    /// Index of the first level written. May rewrite earlier levels, but may
    /// not leave a gap: `start <= levels_written`.
    pub start: u16,
    pub levels: Vec<LevelParams>,
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone)]
pub struct PlaceLevelsParams {
    pub count: u8,
}

fn data<T: BorshSerialize>(tag: LockInstruction, params: &T) -> Vec<u8> {
    let mut data: Vec<u8> = vec![tag as u8];
    params.serialize(&mut data).unwrap();
    data
}

pub fn create_lock_instruction(
    creator: &Pubkey,
    market: &Pubkey,
    params: CreateLockParams,
) -> Instruction {
    let (lock, _) = get_lock_address(market, creator, params.lock_id);
    let (vault, _) = get_vault_address(&lock);
    Instruction {
        program_id: crate::ID,
        accounts: vec![
            AccountMeta::new(*creator, true),
            AccountMeta::new(lock, false),
            AccountMeta::new_readonly(vault, false),
            AccountMeta::new_readonly(*market, false),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        ],
        data: data(LockInstruction::CreateLock, &params),
    }
}

pub fn write_levels_instruction(
    creator: &Pubkey,
    lock: &Pubkey,
    params: WriteLevelsParams,
) -> Instruction {
    Instruction {
        program_id: crate::ID,
        accounts: vec![
            AccountMeta::new_readonly(*creator, true),
            AccountMeta::new(*lock, false),
        ],
        data: data(LockInstruction::WriteLevels, &params),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn fund_instruction(
    creator: &Pubkey,
    lock: &Pubkey,
    market: &Pubkey,
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
    vault_base_token: &Pubkey,
    vault_quote_token: &Pubkey,
    base_token_program: &Pubkey,
    quote_token_program: &Pubkey,
) -> Instruction {
    let (vault, _) = get_vault_address(lock);
    let (market_base_vault, _) = manifest::validation::get_vault_address(market, base_mint);
    let (market_quote_vault, _) = manifest::validation::get_vault_address(market, quote_mint);
    Instruction {
        program_id: crate::ID,
        accounts: vec![
            AccountMeta::new(*creator, true),
            AccountMeta::new(*lock, false),
            AccountMeta::new(vault, false),
            AccountMeta::new(*market, false),
            AccountMeta::new_readonly(*base_mint, false),
            AccountMeta::new_readonly(*quote_mint, false),
            AccountMeta::new(*vault_base_token, false),
            AccountMeta::new(*vault_quote_token, false),
            AccountMeta::new(market_base_vault, false),
            AccountMeta::new(market_quote_vault, false),
            AccountMeta::new_readonly(*base_token_program, false),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
            AccountMeta::new_readonly(manifest::ID, false),
            AccountMeta::new_readonly(*quote_token_program, false),
        ],
        data: vec![LockInstruction::Fund as u8],
    }
}

pub fn place_levels_instruction(
    lock: &Pubkey,
    market: &Pubkey,
    payer: &Pubkey,
    count: u8,
) -> Instruction {
    place_levels_instruction_with_globals(lock, market, payer, count, &[])
}

/// `place_levels_instruction` plus Manifest's global accounts for each
/// `(mint, token program)` given: pass a side whose global exists, so a level
/// that crosses a global order trades with it instead of failing.
pub fn place_levels_instruction_with_globals(
    lock: &Pubkey,
    market: &Pubkey,
    payer: &Pubkey,
    count: u8,
    globals: &[(Pubkey, Pubkey)],
) -> Instruction {
    use manifest::validation::{
        get_global_address, get_global_vault_address, get_vault_address as market_vault,
    };
    let (vault, _) = get_vault_address(lock);
    let mut accounts: Vec<AccountMeta> = vec![
        AccountMeta::new(*lock, false),
        AccountMeta::new(vault, false),
        AccountMeta::new(*market, false),
        AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        AccountMeta::new_readonly(manifest::ID, false),
        AccountMeta::new(*payer, true),
    ];
    for (mint, token_program) in globals {
        accounts.extend([
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new(get_global_address(mint).0, false),
            AccountMeta::new(get_global_vault_address(mint).0, false),
            AccountMeta::new(market_vault(market, mint).0, false),
            AccountMeta::new_readonly(*token_program, false),
        ]);
    }
    Instruction {
        program_id: crate::ID,
        accounts,
        data: data(LockInstruction::PlaceLevels, &PlaceLevelsParams { count }),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn sweep_instruction(
    lock: &Pubkey,
    market: &Pubkey,
    base_mint: &Pubkey,
    quote_mint: &Pubkey,
    vault_quote_token: &Pubkey,
    creator_quote_token: &Pubkey,
    fee_wallet_quote_token: &Pubkey,
    quote_token_program: &Pubkey,
    caller: &Pubkey,
) -> Instruction {
    let (vault, _) = get_vault_address(lock);
    let (market_quote_vault, _) = manifest::validation::get_vault_address(market, quote_mint);
    Instruction {
        program_id: crate::ID,
        accounts: vec![
            AccountMeta::new_readonly(*lock, false),
            AccountMeta::new(vault, false),
            AccountMeta::new(*market, false),
            AccountMeta::new_readonly(*base_mint, false),
            AccountMeta::new_readonly(*quote_mint, false),
            AccountMeta::new(*vault_quote_token, false),
            AccountMeta::new(market_quote_vault, false),
            AccountMeta::new(*creator_quote_token, false),
            AccountMeta::new(*fee_wallet_quote_token, false),
            AccountMeta::new_readonly(*quote_token_program, false),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
            AccountMeta::new_readonly(manifest::ID, false),
            AccountMeta::new(*caller, true),
        ],
        data: vec![LockInstruction::Sweep as u8],
    }
}
