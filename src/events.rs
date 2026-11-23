//! Events, emitted with `sol_log_data` as `Program data:` lines: an 8 byte
//! discriminator (sha256("event:<Name>")[..8]) followed by the `Pod` struct.

use bytemuck::{Pod, Zeroable};
use solana_program::pubkey::Pubkey;

pub trait Event: Pod {
    const DISCRIMINATOR: [u8; 8];
}

/// A lock account was created (levels may still be being written).
#[repr(C)]
#[derive(Clone, Copy, Zeroable, Pod)]
pub struct LockCreated {
    pub lock: Pubkey,
    pub market: Pubkey,
    pub creator: Pubkey,
    pub vault: Pubkey,
    pub lock_id: u64,
    pub spread: u32,
    pub num_levels: u16,
    pub _padding: [u8; 2],
}
impl Event for LockCreated {
    const DISCRIMINATOR: [u8; 8] = [244, 216, 59, 77, 83, 47, 61, 196];
}

/// The vault claimed its seat and the funds were deposited. From here on
/// they can never leave the vault's seat.
#[repr(C)]
#[derive(Clone, Copy, Zeroable, Pod)]
pub struct LockFunded {
    pub lock: Pubkey,
    pub market: Pubkey,
    pub vault: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub base_locked: u64,
    pub quote_locked: u64,
    pub base_supply: u64,
    /// `flags::*` bits for the base mint at funding.
    pub flags: u8,
    /// `flags::*` bits for the quote mint at funding.
    pub quote_flags: u8,
    pub _padding: [u8; 6],
}
impl Event for LockFunded {
    const DISCRIMINATOR: [u8; 8] = [203, 142, 117, 101, 170, 64, 161, 123];
}

/// Levels `[from, from + count)` were placed. `sealed` is 1 on the last call.
#[repr(C)]
#[derive(Clone, Copy, Zeroable, Pod)]
pub struct LevelsPlaced {
    pub lock: Pubkey,
    pub market: Pubkey,
    pub vault: Pubkey,
    pub from: u16,
    pub count: u16,
    pub levels_placed: u16,
    pub sealed: u8,
    pub _padding: u8,
}
impl Event for LevelsPlaced {
    const DISCRIMINATOR: [u8; 8] = [12, 151, 138, 211, 243, 28, 229, 197];
}

pub fn emit<E: Event>(event: &E) {
    let body: &[u8] = bytemuck::bytes_of(event);
    let mut data: Vec<u8> = Vec::with_capacity(8 + body.len());
    data.extend_from_slice(&E::DISCRIMINATOR);
    data.extend_from_slice(body);
    solana_program::log::sol_log_data(&[&data]);
}
