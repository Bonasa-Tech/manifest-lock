//! Manifest Lock: permanently locked liquidity ladders on Manifest.
//!
//! A lock owns a Manifest seat through a PDA that this program signs only seat
//! claims, deposits, order placements and `Sweep` for. Whatever is deposited
//! stays on the market as `Reverse` orders forever, except floor bids beyond
//! what all circulating supply could ever sell into (and beyond the quote
//! locked at funding), which `Sweep` pays out. See
//! `processor.rs` for the guarantee and `README.md` for integrators.

pub mod error;
pub mod events;
pub mod instruction;
pub mod processor;
pub mod state;

use instruction::LockInstruction;
use pinocchio::{account::AccountView, error::ProgramError, ProgramResult};
use solana_program::{declare_id, pubkey::Pubkey};

#[cfg(not(feature = "no-entrypoint"))]
use solana_security_txt::security_txt;

#[cfg(not(feature = "no-entrypoint"))]
security_txt! {
    name: "manifest-lock",
    project_url: "https://manifest.trade",
    contacts: "email:dev@manifest.trade",
    policy: "",
    preferred_languages: "en",
    source_code: "https://github.com/Bonasa-Tech/manifest-lock",
    auditors: ""
}

declare_id!("mLCzffjGP4UsUKEhfHND16dZUdJLwZv3LWAR55SwU6D");

#[cfg(not(feature = "no-entrypoint"))]
pinocchio::program_entrypoint!(process_instruction);
// See the wrapper: without a global allocator the toolchain links one that
// calls a syscall SBPF v2 does not register.
#[cfg(not(feature = "no-entrypoint"))]
pinocchio::default_allocator!();

pub fn process_instruction(
    program_id_raw: &pinocchio::address::Address,
    accounts: &[AccountView],
    instruction_data: &[u8],
) -> ProgramResult {
    let program_id: &Pubkey = manifest::validation::as_pubkey(program_id_raw);
    let (tag, data) = instruction_data
        .split_first()
        .ok_or(ProgramError::InvalidInstructionData)?;
    match LockInstruction::try_from(*tag).map_err(|_| ProgramError::InvalidInstructionData)? {
        LockInstruction::CreateLock => processor::process_create_lock(program_id, accounts, data),
        LockInstruction::WriteLevels => processor::process_write_levels(program_id, accounts, data),
        LockInstruction::Fund => {
            if !data.is_empty() {
                return Err(ProgramError::InvalidInstructionData);
            }
            processor::process_fund(program_id, accounts)
        }
        LockInstruction::PlaceLevels => processor::process_place_levels(program_id, accounts, data),
        LockInstruction::Sweep => {
            if !data.is_empty() {
                return Err(ProgramError::InvalidInstructionData);
            }
            processor::process_sweep(program_id, accounts)
        }
    }
}
