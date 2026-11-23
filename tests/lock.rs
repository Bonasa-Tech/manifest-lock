//! End-to-end tests against the compiled Manifest and lock programs.
//!
//! Needs `tests/fixtures/manifest.so` (scripts/fetch-manifest.sh). Run with
//! `cargo test-sbf --tools-version v1.57`, which builds the lock first.

use manifest::program::{create_market_instructions, swap_instruction, ManifestInstruction};
use manifest_lock::{
    error::LockError,
    instruction::{
        create_lock_instruction, fund_instruction, place_levels_instruction,
        write_levels_instruction, CreateLockParams, LevelParams, WriteLevelsParams,
    },
    state::{
        get_lock_address, get_vault_address, status, LockHeader, LOCK_HEADER_SIZE,
    },
};
use solana_instruction::{error::InstructionError, AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_program::{program_pack::Pack, pubkey::Pubkey};
use solana_program_test::{BanksClientError, ProgramTest, ProgramTestContext};
use solana_signer::Signer;
use solana_system_interface::instruction::create_account;
use solana_transaction::{Transaction, TransactionError};

const BASE_DECIMALS: u8 = 6;
const QUOTE_DECIMALS: u8 = 9;
const SUPPLY: u64 = 1_000_000_000 * 1_000_000; // 1B tokens, 6 decimals
const SPREAD_1PCT: u32 = 1_000;

struct Env {
    ctx: ProgramTestContext,
    base_mint: Pubkey,
    quote_mint: Pubkey,
    market: Pubkey,
    creator: Keypair,
}

async fn send(
    ctx: &mut ProgramTestContext,
    ixs: &[Instruction],
    signers: &[&Keypair],
) -> Result<(), BanksClientError> {
    let blockhash = ctx.banks_client.get_latest_blockhash().await.unwrap();
    let mut all: Vec<&Keypair> = vec![&ctx.payer];
    all.extend_from_slice(signers);
    let tx = Transaction::new_signed_with_payer(ixs, Some(&ctx.payer.pubkey()), &all, blockhash);
    ctx.banks_client.process_transaction(tx).await
}

async fn create_mint(ctx: &mut ProgramTestContext, decimals: u8) -> Pubkey {
    let mint = Keypair::new();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let payer = ctx.payer.pubkey();
    send(
        ctx,
        &[
            create_account(
                &payer,
                &mint.pubkey(),
                rent.minimum_balance(spl_token::state::Mint::LEN),
                spl_token::state::Mint::LEN as u64,
                &spl_token::ID,
            ),
            spl_token::instruction::initialize_mint2(
                &spl_token::ID,
                &mint.pubkey(),
                &payer,
                None,
                decimals,
            )
            .unwrap(),
        ],
        &[&mint],
    )
    .await
    .unwrap();
    mint.pubkey()
}

/// A token account for `mint` owned by `owner` (works for PDAs too).
async fn create_token_account(ctx: &mut ProgramTestContext, mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    let account = Keypair::new();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let payer = ctx.payer.pubkey();
    send(
        ctx,
        &[
            create_account(
                &payer,
                &account.pubkey(),
                rent.minimum_balance(spl_token::state::Account::LEN),
                spl_token::state::Account::LEN as u64,
                &spl_token::ID,
            ),
            spl_token::instruction::initialize_account3(&spl_token::ID, &account.pubkey(), mint, owner)
                .unwrap(),
        ],
        &[&account],
    )
    .await
    .unwrap();
    account.pubkey()
}

fn mint_to_ix(mint: &Pubkey, to: &Pubkey, authority: &Pubkey, amount: u64) -> Instruction {
    spl_token::instruction::mint_to(&spl_token::ID, mint, to, authority, &[], amount).unwrap()
}

async fn token_balance(ctx: &mut ProgramTestContext, account: &Pubkey) -> u64 {
    let data = ctx.banks_client.get_account(*account).await.unwrap().unwrap().data;
    spl_token::state::Account::unpack(&data).unwrap().amount
}

/// Pre-pays `blocks` free market blocks, so the PDA never has to.
fn expand_ix(market: &Pubkey, payer: &Pubkey, blocks: u32) -> Instruction {
    let mut data = ManifestInstruction::Expand.to_vec();
    data.extend_from_slice(&blocks.to_le_bytes());
    Instruction {
        program_id: manifest::ID,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(*market, false),
            AccountMeta::new_readonly(solana_system_interface::program::ID, false),
        ],
        data,
    }
}

async fn setup() -> Env {
    let mut program = ProgramTest::new("manifest_lock", manifest_lock::ID, None);
    program.add_program("manifest", manifest::ID, None);
    let mut ctx = program.start_with_context().await;

    let base_mint = create_mint(&mut ctx, BASE_DECIMALS).await;
    let quote_mint = create_mint(&mut ctx, QUOTE_DECIMALS).await;
    let market = Keypair::new();
    let payer = ctx.payer.pubkey();
    let ixs = create_market_instructions(&market.pubkey(), &base_mint, &quote_mint, &payer).unwrap();
    send(&mut ctx, &ixs, &[&market]).await.unwrap();
    send(&mut ctx, &[expand_ix(&market.pubkey(), &payer, 64)], &[]).await.unwrap();

    // The creator is the context payer's clone so it can pay rent directly.
    let creator = ctx.payer.insecure_clone();
    Env { ctx, base_mint, quote_mint, market: market.pubkey(), creator }
}

/// `n` asks of `size` base atoms, prices 1.00, 1.05, 1.10 ... quote atoms per
/// base atom expressed as mantissa × 10^exponent.
fn asks(n: u16, size: u64) -> Vec<LevelParams> {
    (0..n)
        .map(|i| LevelParams {
            base_atoms: size,
            price_mantissa: 100 + 5 * i as u32,
            price_exponent: -2,
            is_bid: false,
        })
        .collect()
}

fn bids(n: u16, size: u64) -> Vec<LevelParams> {
    (0..n)
        .map(|i| LevelParams {
            base_atoms: size,
            price_mantissa: 90 - 5 * i as u32,
            price_exponent: -2,
            is_bid: true,
        })
        .collect()
}

async fn header(ctx: &mut ProgramTestContext, lock: &Pubkey) -> LockHeader {
    let data = ctx.banks_client.get_account(*lock).await.unwrap().unwrap().data;
    bytemuck::pod_read_unaligned(&data[..LOCK_HEADER_SIZE])
}

fn custom_error(err: BanksClientError) -> u32 {
    match err.unwrap() {
        TransactionError::InstructionError(_, InstructionError::Custom(code)) => code,
        other => panic!("expected a custom error, got {other:?}"),
    }
}

/// Creates a lock over `levels` (written in one or two chunks), funds the
/// vault with exactly what it needs, and returns (lock, vault, vault base
/// account, vault quote account).
async fn create_and_fund(env: &mut Env, lock_id: u64, levels: Vec<LevelParams>) -> (Pubkey, Pubkey, Pubkey, Pubkey) {
    let creator = env.creator.pubkey();
    let (lock, _) = get_lock_address(&env.market, &creator, lock_id);
    let (vault, _) = get_vault_address(&lock);
    let n = levels.len() as u16;
    let (first, rest) = levels.split_at(levels.len().min(20));

    send(
        &mut env.ctx,
        &[create_lock_instruction(
            &creator,
            &env.market,
            CreateLockParams { lock_id, spread: SPREAD_1PCT, num_levels: n, levels: first.to_vec() },
        )],
        &[],
    )
    .await
    .unwrap();
    for (i, chunk) in rest.chunks(20).enumerate() {
        send(
            &mut env.ctx,
            &[write_levels_instruction(
                &creator,
                &lock,
                WriteLevelsParams { start: (first.len() + i * 20) as u16, levels: chunk.to_vec() },
            )],
            &[],
        )
        .await
        .unwrap();
    }
    assert_eq!(header(&mut env.ctx, &lock).await.status, status::READY);

    let base_needed: u64 = levels.iter().filter(|l| !l.is_bid).map(|l| l.base_atoms).sum();
    let quote_needed: u64 = levels
        .iter()
        .filter(|l| l.is_bid)
        .map(|l| (l.base_atoms as u128 * l.price_mantissa as u128 / 100) as u64 + 1)
        .sum();
    let vault_base = create_token_account(&mut env.ctx, &env.base_mint, &vault).await;
    let vault_quote = create_token_account(&mut env.ctx, &env.quote_mint, &vault).await;
    send(
        &mut env.ctx,
        &[
            mint_to_ix(&env.base_mint, &vault_base, &creator, base_needed),
            mint_to_ix(&env.quote_mint, &vault_quote, &creator, quote_needed),
            fund_instruction(&creator, &lock, &env.market, &env.base_mint, &env.quote_mint, &vault_base, &vault_quote),
        ],
        &[],
    )
    .await
    .unwrap();
    (lock, vault, vault_base, vault_quote)
}

#[tokio::test]
async fn happy_path_asks_and_bids_seal() {
    let mut env = setup().await;
    let mut levels = asks(40, SUPPLY / 100);
    levels.extend(bids(5, 1_000_000));
    let (lock, vault, vault_base, vault_quote) = create_and_fund(&mut env, 1, levels).await;

    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::LOCKED);
    assert_eq!(h.vault, vault);
    assert_eq!(h.base_locked, 40 * (SUPPLY / 100));
    assert!(h.quote_locked > 0);
    // Everything left the vault's token accounts for its seat.
    assert_eq!(token_balance(&mut env.ctx, &vault_base).await, 0);
    assert_eq!(token_balance(&mut env.ctx, &vault_quote).await, 0);

    for _ in 0..2 {
        send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, 25)], &[]).await.ok();
    }
    // 45 levels: 25 then 20.
    let h = header(&mut env.ctx, &lock).await;
    if h.status != status::SEALED {
        send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, (h.num_levels - h.levels_placed) as u8)], &[])
            .await
            .unwrap();
    }
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::SEALED);
    assert_eq!(h.levels_placed, 45);

    // Nothing more to place.
    let err = send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, 1)], &[]).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidStatus as u32);
}

#[tokio::test]
async fn a_taker_buys_from_the_lock() {
    let mut env = setup().await;
    let (lock, _, _, _) = create_and_fund(&mut env, 7, asks(10, 1_000_000_000)).await;
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, 10)], &[]).await.unwrap();

    let taker = env.ctx.payer.pubkey();
    let taker_base = create_token_account(&mut env.ctx, &env.base_mint, &taker).await;
    let taker_quote = create_token_account(&mut env.ctx, &env.quote_mint, &taker).await;
    send(&mut env.ctx, &[mint_to_ix(&env.quote_mint, &taker_quote, &taker, 10_000_000_000)], &[])
        .await
        .unwrap();
    send(
        &mut env.ctx,
        &[swap_instruction(
            &env.market,
            &taker,
            &env.base_mint,
            &env.quote_mint,
            &taker_base,
            &taker_quote,
            1_000_000_000,
            0,
            false,
            true,
            spl_token::ID,
            spl_token::ID,
            false,
        )],
        &[],
    )
    .await
    .unwrap();
    assert!(token_balance(&mut env.ctx, &taker_base).await > 0);
}

#[tokio::test]
async fn only_the_creator_writes_and_funds() {
    let mut env = setup().await;
    let creator = env.creator.pubkey();
    let (lock, _) = get_lock_address(&env.market, &creator, 2);
    send(
        &mut env.ctx,
        &[create_lock_instruction(
            &creator,
            &env.market,
            CreateLockParams { lock_id: 2, spread: SPREAD_1PCT, num_levels: 4, levels: asks(2, 1_000) },
        )],
        &[],
    )
    .await
    .unwrap();

    let stranger = Keypair::new();
    let err = send(
        &mut env.ctx,
        &[write_levels_instruction(
            &stranger.pubkey(),
            &lock,
            WriteLevelsParams { start: 2, levels: asks(2, 1_000) },
        )],
        &[&stranger],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::NotCreator as u32);

    // A gap is refused.
    let err = send(
        &mut env.ctx,
        &[write_levels_instruction(&creator, &lock, WriteLevelsParams { start: 3, levels: asks(1, 1_000) })],
        &[],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidWriteRange as u32);
}

#[tokio::test]
async fn crossed_ladder_is_refused() {
    let mut env = setup().await;
    let creator = env.creator.pubkey();
    let mut levels = asks(2, 1_000);
    levels.push(LevelParams { base_atoms: 1_000, price_mantissa: 200, price_exponent: -2, is_bid: true });
    let err = send(
        &mut env.ctx,
        &[create_lock_instruction(
            &creator,
            &env.market,
            CreateLockParams { lock_id: 3, spread: SPREAD_1PCT, num_levels: 3, levels },
        )],
        &[],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::CrossedLadder as u32);
}

#[tokio::test]
async fn bad_params_are_refused() {
    let mut env = setup().await;
    let creator = env.creator.pubkey();
    for (params, code) in [
        (CreateLockParams { lock_id: 4, spread: 50, num_levels: 1, levels: asks(1, 1) }, LockError::InvalidSpread),
        (CreateLockParams { lock_id: 4, spread: 20_000, num_levels: 1, levels: asks(1, 1) }, LockError::InvalidSpread),
        (CreateLockParams { lock_id: 4, spread: SPREAD_1PCT, num_levels: 0, levels: vec![] }, LockError::InvalidLevelCount),
        (CreateLockParams { lock_id: 4, spread: SPREAD_1PCT, num_levels: 129, levels: vec![] }, LockError::InvalidLevelCount),
        (
            CreateLockParams {
                lock_id: 4,
                spread: SPREAD_1PCT,
                num_levels: 1,
                levels: vec![LevelParams { base_atoms: 1, price_mantissa: 1, price_exponent: 4, is_bid: false }],
            },
            LockError::InvalidLevel,
        ),
        (
            CreateLockParams {
                lock_id: 4,
                spread: SPREAD_1PCT,
                num_levels: 1,
                levels: vec![LevelParams { base_atoms: 0, price_mantissa: 1, price_exponent: 0, is_bid: false }],
            },
            LockError::InvalidLevel,
        ),
    ] {
        let err = send(&mut env.ctx, &[create_lock_instruction(&creator, &env.market, params)], &[])
            .await
            .unwrap_err();
        assert_eq!(custom_error(err), code as u32);
    }
}

#[tokio::test]
async fn underfunded_lock_does_not_fund() {
    let mut env = setup().await;
    let creator = env.creator.pubkey();
    let (lock, _) = get_lock_address(&env.market, &creator, 5);
    let (vault, _) = get_vault_address(&lock);
    send(
        &mut env.ctx,
        &[create_lock_instruction(
            &creator,
            &env.market,
            CreateLockParams { lock_id: 5, spread: SPREAD_1PCT, num_levels: 2, levels: asks(2, 1_000) },
        )],
        &[],
    )
    .await
    .unwrap();
    let vault_base = create_token_account(&mut env.ctx, &env.base_mint, &vault).await;
    let vault_quote = create_token_account(&mut env.ctx, &env.quote_mint, &vault).await;
    let err = send(
        &mut env.ctx,
        &[
            mint_to_ix(&env.base_mint, &vault_base, &creator, 1_999),
            fund_instruction(&creator, &lock, &env.market, &env.base_mint, &env.quote_mint, &vault_base, &vault_quote),
        ],
        &[],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::Underfunded as u32);
}

/// The point of the program: nobody can get funds out of a locked seat.
/// The vault is a PDA of the lock program, so a direct Manifest Withdraw or
/// cancel naming it cannot be signed by anyone, and the lock program has no
/// instruction that signs one. Unknown instruction tags are refused.
#[tokio::test]
async fn nothing_can_withdraw_or_cancel() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 6, asks(5, 1_000_000)).await;
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, 5)], &[]).await.unwrap();

    // Manifest Withdraw naming the vault as trader, without its signature.
    let attacker = env.ctx.payer.pubkey();
    let attacker_base = create_token_account(&mut env.ctx, &env.base_mint, &attacker).await;
    let mut withdraw = manifest::program::withdraw_instruction(
        &env.market,
        &vault,
        &env.base_mint,
        1,
        &attacker_base,
        spl_token::ID,
        None,
    );
    withdraw.accounts[0].is_signer = false;
    assert!(send(&mut env.ctx, &[withdraw], &[]).await.is_err());

    // Every tag past PlaceLevels is refused.
    for tag in 4u8..=255 {
        let ix = Instruction {
            program_id: manifest_lock::ID,
            accounts: vec![AccountMeta::new(lock, false), AccountMeta::new(vault, false)],
            data: vec![tag],
        };
        assert!(send(&mut env.ctx, &[ix], &[]).await.is_err(), "tag {tag} accepted");
    }
}
