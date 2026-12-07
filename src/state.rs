//! The lock account: one per locked ladder.
//!
//! Layout is a fixed `LockHeader` followed by `num_levels` `Level`s, all
//! `repr(C)` and `Pod` so indexers can read it with a plain byte cast.

use bytemuck::{Pod, Zeroable};
use solana_program::pubkey::Pubkey;
use static_assertions::const_assert_eq;

/// First 8 bytes of every lock account: sha256("account:LockState")[..8], LE.
pub const LOCK_DISCRIMINANT: u64 = 6200244660972238220;
pub const LOCK_VERSION: u8 = 1;

/// Manifest's fee wallet: receives half of every `Sweep` (the creator gets
/// the other half). Also holds Launchbook's 1% launch share, which counts as
/// circulating supply, so it can always be sold into the lock's bids.
pub const FEE_WALLET: Pubkey =
    solana_program::pubkey!("LBKQ5db8PtZD9SiMqa5khZTCUo6fUKXtTtV7TCCuWiv");

/// Most levels one lock can hold. A market can carry several locks.
pub const MAX_LEVELS: u16 = 128;

/// Reverse spread bounds, in Manifest's units of 1/100_000 (1% = 1_000).
pub const MIN_SPREAD: u32 = 100; // 0.1%
pub const MAX_SPREAD: u32 = 10_000; // 10%

/// Highest price exponent a `Reverse` order accepts (Manifest MAX_EXP - 5).
pub const MAX_REVERSE_PRICE_EXPONENT: i8 = 3;

/// Lock lifecycle. Funds only ever move in, and only in `Fund`.
pub mod status {
    /// Levels are being written by the creator. Nothing is locked yet.
    pub const WRITING: u8 = 0;
    /// All levels written. Nothing is locked yet.
    pub const READY: u8 = 1;
    /// Seat claimed and funds deposited; levels are being placed.
    pub const LOCKED: u8 = 2;
    /// Every level placed. Final.
    pub const SEALED: u8 = 3;
}

/// Bits of `LockHeader::flags`, recorded at funding so readers can judge how
/// meaningful "share of supply locked" is.
/// `flags` describes the base mint, `quote_flags` the quote mint.
pub mod flags {
    pub const MINT_AUTHORITY_LIVE: u8 = 1 << 0;
    pub const FREEZE_AUTHORITY_LIVE: u8 = 1 << 1;
    /// The mint is a Token-2022 mint.
    pub const TOKEN_2022: u8 = 1 << 2;
    /// Token-2022 transfer fee: amounts locked are net of it, and every
    /// trade pays it.
    pub const TRANSFER_FEE: u8 = 1 << 3;
    /// Token-2022 pausable: its authority can halt transfers (and so trading).
    pub const PAUSABLE: u8 = 1 << 4;
    /// Token-2022 permanent delegate (quote only; refused on the base): the
    /// delegate could move quote out of the market, floor included.
    pub const PERMANENT_DELEGATE: u8 = 1 << 5;
    /// Token-2022 transfer hook extension with a live authority but no hook
    /// program yet. The authority can set one at any time; Manifest's
    /// transfers carry no hook accounts, so trading would halt (like a pause).
    pub const HOOK_AUTHORITY_LIVE: u8 = 1 << 6;
}

#[repr(C)]
#[derive(Clone, Copy, Zeroable, Pod, Debug)]
pub struct LockHeader {
    pub discriminant: u64,
    pub version: u8,
    pub status: u8,
    pub bump: u8,
    pub vault_bump: u8,
    /// `flags::*` for the base mint, recorded at funding.
    pub flags: u8,
    /// `flags::*` for the quote mint, recorded at funding.
    pub quote_flags: u8,
    pub _padding0: [u8; 2],
    /// Reverse spread for every level, 1/100_000 units.
    pub spread: u32,
    pub num_levels: u16,
    /// Levels written so far (WRITING) or `num_levels` afterwards.
    pub levels_written: u16,
    pub levels_placed: u16,
    pub _padding1: [u8; 6],
    pub lock_id: u64,
    pub market: Pubkey,
    pub creator: Pubkey,
    /// The Manifest trader: PDA ["vault", lock]. Only this program can sign
    /// for it, and it cancels and withdraws only in `Sweep`: surplus bids
    /// no circulating supply could reach, quote only, paid to the creator and
    /// `FEE_WALLET`.
    pub vault: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    /// Amounts deposited into the vault's seat at funding.
    pub base_locked: u64,
    pub quote_locked: u64,
    /// Base mint supply at funding, for "share of supply locked".
    pub base_supply: u64,
    pub created_slot: u64,
    pub funded_slot: u64,
    pub sealed_slot: u64,
}
pub const LOCK_HEADER_SIZE: usize = 248;
const_assert_eq!(core::mem::size_of::<LockHeader>(), LOCK_HEADER_SIZE);

/// One rung of the ladder, placed as a Manifest `Reverse` order.
#[repr(C)]
#[derive(Clone, Copy, Zeroable, Pod, Debug, PartialEq, Eq)]
pub struct Level {
    pub base_atoms: u64,
    pub price_mantissa: u32,
    pub price_exponent: i8,
    /// 0 = ask (sells base), 1 = bid (buys base with quote).
    pub is_bid: u8,
    pub _padding: [u8; 2],
}
pub const LEVEL_SIZE: usize = 16;
const_assert_eq!(core::mem::size_of::<Level>(), LEVEL_SIZE);

pub const fn lock_account_size(num_levels: u16) -> usize {
    LOCK_HEADER_SIZE + LEVEL_SIZE * num_levels as usize
}

#[macro_export]
macro_rules! lock_seeds {
    ($market:expr, $creator:expr, $lock_id_le:expr) => {
        &[b"lock", $market.as_ref(), $creator.as_ref(), $lock_id_le]
    };
}

#[macro_export]
macro_rules! vault_seeds {
    ($lock:expr) => {
        &[b"vault", $lock.as_ref()]
    };
}

/// The lock account for (market, creator, lock_id).
pub fn get_lock_address(market: &Pubkey, creator: &Pubkey, lock_id: u64) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        lock_seeds!(market, creator, &lock_id.to_le_bytes()),
        &crate::ID,
    )
}

/// The vault (Manifest trader) for a lock.
pub fn get_vault_address(lock: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(vault_seeds!(lock), &crate::ID)
}
