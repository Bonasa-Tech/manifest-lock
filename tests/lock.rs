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
        flags, get_lock_address, get_vault_address, status, LockHeader, LOCK_HEADER_SIZE,
    },
};
use solana_instruction::{error::InstructionError, AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_program::{program_pack::Pack, pubkey::Pubkey};
use solana_program_test::{BanksClientError, ProgramTest, ProgramTestContext};
use solana_signer::Signer;
use solana_system_interface::instruction::create_account;
use solana_transaction::{Transaction, TransactionError};
use spl_token_2022_interface::{
    self as t22,
    extension::{BaseStateWithExtensions, ExtensionType, StateWithExtensions},
    state::{Account as T22Account, Mint as T22Mint},
};

const BASE_DECIMALS: u8 = 6;
const QUOTE_DECIMALS: u8 = 9;
const SUPPLY: u64 = 1_000_000_000 * 1_000_000; // 1B tokens, 6 decimals
const SPREAD_1PCT: u32 = 1_000;

struct Env {
    ctx: ProgramTestContext,
    base_mint: Pubkey,
    quote_mint: Pubkey,
    base_program: Pubkey,
    quote_program: Pubkey,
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

/// A token account for `mint` owned by `owner` (works for PDAs too), under
/// whichever token program owns the mint, sized for its extensions.
#[allow(deprecated)] // get_required_init_account_extensions: fine for tests
async fn create_token_account(ctx: &mut ProgramTestContext, mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    let mint_account = ctx.banks_client.get_account(*mint).await.unwrap().unwrap();
    let program = mint_account.owner;
    let len = if program == spl_token::ID {
        spl_token::state::Account::LEN
    } else {
        let state = StateWithExtensions::<T22Mint>::unpack(&mint_account.data).unwrap();
        let needed = ExtensionType::get_required_init_account_extensions(
            &state.get_extension_types().unwrap(),
        );
        ExtensionType::try_calculate_account_len::<T22Account>(&needed).unwrap()
    };
    let account = Keypair::new();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let payer = ctx.payer.pubkey();
    let init = if program == spl_token::ID {
        spl_token::instruction::initialize_account3(&program, &account.pubkey(), mint, owner).unwrap()
    } else {
        t22::instruction::initialize_account3(&program, &account.pubkey(), mint, owner).unwrap()
    };
    send(
        ctx,
        &[create_account(&payer, &account.pubkey(), rent.minimum_balance(len), len as u64, &program), init],
        &[&account],
    )
    .await
    .unwrap();
    account.pubkey()
}

fn mint_to_ix(program: &Pubkey, mint: &Pubkey, to: &Pubkey, authority: &Pubkey, amount: u64) -> Instruction {
    if *program == spl_token::ID {
        spl_token::instruction::mint_to(program, mint, to, authority, &[], amount).unwrap()
    } else {
        t22::instruction::mint_to(program, mint, to, authority, &[], amount).unwrap()
    }
}

/// Amount of a token account of either program (same base layout).
async fn token_balance(ctx: &mut ProgramTestContext, account: &Pubkey) -> u64 {
    let data = ctx.banks_client.get_account(*account).await.unwrap().unwrap().data;
    u64::from_le_bytes(data[64..72].try_into().unwrap())
}

/// Token-2022 extensions for a test mint.
#[derive(Default, Clone, Copy)]
struct T22 {
    permanent_delegate: bool,
    transfer_fee_bps: Option<u16>,
    pausable: bool,
    /// Some(None): hook extension with no program (as PYUSD has).
    hook: Option<Option<Pubkey>>,
    non_transferable: bool,
}

#[derive(Clone, Copy)]
enum MintKind {
    Classic,
    Token2022(T22),
}

async fn create_t22_mint(ctx: &mut ProgramTestContext, decimals: u8, ext: T22) -> Pubkey {
    let mint = Keypair::new();
    let payer = ctx.payer.pubkey();
    let program = t22::ID;
    let mut types = vec![];
    let mut init = vec![];
    if ext.permanent_delegate {
        types.push(ExtensionType::PermanentDelegate);
        init.push(t22::instruction::initialize_permanent_delegate(&program, &mint.pubkey(), &payer).unwrap());
    }
    if let Some(bps) = ext.transfer_fee_bps {
        types.push(ExtensionType::TransferFeeConfig);
        init.push(
            t22::extension::transfer_fee::instruction::initialize_transfer_fee_config(
                &program,
                &mint.pubkey(),
                Some(&payer),
                Some(&payer),
                bps,
                u64::MAX,
            )
            .unwrap(),
        );
    }
    if ext.pausable {
        types.push(ExtensionType::Pausable);
        init.push(t22::extension::pausable::instruction::initialize(&program, &mint.pubkey(), &payer).unwrap());
    }
    if let Some(hook) = ext.hook {
        types.push(ExtensionType::TransferHook);
        init.push(
            t22::extension::transfer_hook::instruction::initialize(&program, &mint.pubkey(), Some(payer), hook)
                .unwrap(),
        );
    }
    if ext.non_transferable {
        types.push(ExtensionType::NonTransferable);
        init.push(t22::instruction::initialize_non_transferable_mint(&program, &mint.pubkey()).unwrap());
    }
    let len = ExtensionType::try_calculate_account_len::<T22Mint>(&types).unwrap();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let mut ixs = vec![create_account(&payer, &mint.pubkey(), rent.minimum_balance(len), len as u64, &program)];
    ixs.extend(init);
    ixs.push(t22::instruction::initialize_mint2(&program, &mint.pubkey(), &payer, None, decimals).unwrap());
    send(ctx, &ixs, &[&mint]).await.unwrap();
    mint.pubkey()
}

async fn make_mint(ctx: &mut ProgramTestContext, decimals: u8, kind: MintKind) -> (Pubkey, Pubkey) {
    match kind {
        MintKind::Classic => (create_mint(ctx, decimals).await, spl_token::ID),
        MintKind::Token2022(ext) => (create_t22_mint(ctx, decimals, ext).await, t22::ID),
    }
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
    setup_with(MintKind::Classic, MintKind::Classic).await
}

async fn setup_with(base: MintKind, quote: MintKind) -> Env {
    let mut program = ProgramTest::new("manifest_lock", manifest_lock::ID, None);
    program.add_program("manifest", manifest::ID, None);
    let mut ctx = program.start_with_context().await;

    let (base_mint, base_program) = make_mint(&mut ctx, BASE_DECIMALS, base).await;
    let (quote_mint, quote_program) = make_mint(&mut ctx, QUOTE_DECIMALS, quote).await;
    let market = Keypair::new();
    let payer = ctx.payer.pubkey();
    let ixs = create_market_instructions(&market.pubkey(), &base_mint, &quote_mint, &payer).unwrap();
    send(&mut ctx, &ixs, &[&market]).await.unwrap();
    send(&mut ctx, &[expand_ix(&market.pubkey(), &payer, 64)], &[]).await.unwrap();

    // The creator is the context payer's clone so it can pay rent directly.
    let creator = ctx.payer.insecure_clone();
    Env { ctx, base_mint, quote_mint, base_program, quote_program, market: market.pubkey(), creator }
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

/// Creates a lock over `levels` (written in one or two chunks) and leaves it
/// READY. Returns (lock, vault).
async fn create_ready(env: &mut Env, lock_id: u64, levels: &[LevelParams]) -> (Pubkey, Pubkey) {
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
    (lock, vault)
}

/// Quote atoms the bids in `levels` need (rounded up per level).
fn quote_needed(levels: &[LevelParams]) -> u64 {
    levels
        .iter()
        .filter(|l| l.is_bid)
        .map(|l| (l.base_atoms as u128 * l.price_mantissa as u128 / 100) as u64 + 1)
        .sum()
}

/// Mints `base` and `quote` atoms to the vault's token accounts and sends
/// `Fund`. Returns the result plus (vault base account, vault quote account).
async fn fund(
    env: &mut Env,
    lock: &Pubkey,
    vault: &Pubkey,
    base: u64,
    quote: u64,
) -> (Result<(), BanksClientError>, Pubkey, Pubkey) {
    let creator = env.creator.pubkey();
    let vault_base = create_token_account(&mut env.ctx, &env.base_mint, vault).await;
    let vault_quote = create_token_account(&mut env.ctx, &env.quote_mint, vault).await;
    let mut ixs = vec![];
    if base > 0 {
        ixs.push(mint_to_ix(&env.base_program, &env.base_mint, &vault_base, &creator, base));
    }
    if quote > 0 {
        ixs.push(mint_to_ix(&env.quote_program, &env.quote_mint, &vault_quote, &creator, quote));
    }
    ixs.push(fund_instruction(
        &creator,
        lock,
        &env.market,
        &env.base_mint,
        &env.quote_mint,
        &vault_base,
        &vault_quote,
        &env.base_program,
        &env.quote_program,
    ));
    let result = send(&mut env.ctx, &ixs, &[]).await;
    (result, vault_base, vault_quote)
}

/// Creates a lock over `levels`, funds the vault with exactly what it needs,
/// and returns (lock, vault, vault base account, vault quote account).
async fn create_and_fund(env: &mut Env, lock_id: u64, levels: Vec<LevelParams>) -> (Pubkey, Pubkey, Pubkey, Pubkey) {
    let (lock, vault) = create_ready(env, lock_id, &levels).await;
    let base_needed: u64 = levels.iter().filter(|l| !l.is_bid).map(|l| l.base_atoms).sum();
    let (result, vault_base, vault_quote) = fund(env, &lock, &vault, base_needed, quote_needed(&levels)).await;
    result.unwrap();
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

    // A PlaceLevels whose payer didn't sign is refused. (Not the creator:
    // in these tests it is the transaction's fee payer, so it always signs.)
    let mut unsigned = place_levels_instruction(&lock, &env.market, &Pubkey::new_unique(), 25);
    unsigned.accounts[5].is_signer = false;
    assert!(send(&mut env.ctx, &[unsigned], &[]).await.is_err());

    // 45 levels: 25 then 20. Each call pays Manifest's reverse-order fee.
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 25)], &[&env.creator])
        .await
        .unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.levels_placed, 25);
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 20)], &[&env.creator])
        .await
        .unwrap();
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::SEALED);
    assert_eq!(h.levels_placed, 45);

    // The vault holds exactly its rent-exempt minimum: the fees went to the
    // market, and nothing else ever lands there.
    let rent = env.ctx.banks_client.get_rent().await.unwrap();
    let vault_lamports = env.ctx.banks_client.get_balance(vault).await.unwrap();
    assert_eq!(vault_lamports, rent.minimum_balance(0));

    // Nothing more to place.
    let err = send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 1)], &[&env.creator]).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidStatus as u32);
}

#[tokio::test]
async fn a_taker_buys_from_the_lock() {
    let mut env = setup().await;
    let (lock, _, _, _) = create_and_fund(&mut env, 7, asks(10, 1_000_000_000)).await;
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 10)], &[&env.creator]).await.unwrap();

    let taker = env.ctx.payer.pubkey();
    let taker_base = create_token_account(&mut env.ctx, &env.base_mint, &taker).await;
    let taker_quote = create_token_account(&mut env.ctx, &env.quote_mint, &taker).await;
    send(&mut env.ctx, &[mint_to_ix(&env.quote_program, &env.quote_mint, &taker_quote, &taker, 10_000_000_000)], &[])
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
            mint_to_ix(&env.base_program, &env.base_mint, &vault_base, &creator, 1_999),
            fund_instruction(
                &creator,
                &lock,
                &env.market,
                &env.base_mint,
                &env.quote_mint,
                &vault_base,
                &vault_quote,
                &env.base_program,
                &env.quote_program,
            ),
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
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 5)], &[&env.creator]).await.unwrap();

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

// ---- Token-2022 ------------------------------------------------------------

/// A PYUSD / tokenized-stock style quote: Token-2022 with a permanent
/// delegate, pausable, a hook extension with no program and a 0% transfer
/// fee. Allowed as the quote (flagged), with bids funded in it, and the whole
/// ladder places and seals.
fn pyusd_like() -> T22 {
    T22 {
        permanent_delegate: true,
        transfer_fee_bps: Some(0),
        pausable: true,
        hook: Some(None),
        non_transferable: false,
    }
}

#[tokio::test]
async fn token_2022_quote_with_bids_locks_and_seals() {
    let mut env = setup_with(MintKind::Classic, MintKind::Token2022(pyusd_like())).await;
    let mut levels = asks(10, SUPPLY / 100);
    levels.extend(bids(5, 1_000_000));
    let (lock, vault, _, vault_quote) = create_and_fund(&mut env, 1, levels).await;

    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::LOCKED);
    assert!(h.quote_locked > 0);
    assert_eq!(token_balance(&mut env.ctx, &vault_quote).await, 0);
    // The test quote mint keeps its mint authority, so that bit is set too.
    assert_eq!(
        h.quote_flags,
        flags::MINT_AUTHORITY_LIVE
            | flags::TOKEN_2022
            | flags::TRANSFER_FEE
            | flags::PAUSABLE
            | flags::PERMANENT_DELEGATE
            | flags::HOOK_AUTHORITY_LIVE
    );
    // Classic base whose test mint authority is still live.
    assert_eq!(h.flags, flags::MINT_AUTHORITY_LIVE);

    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 15)], &[&env.creator])
        .await
        .unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.status, status::SEALED);
    let _ = vault;
}

/// Asks-only over a Token-2022 quote: the quote account is never read, but
/// the quote mint's policy and flags still apply (filled asks become quote).
#[tokio::test]
async fn token_2022_quote_asks_only() {
    let mut env = setup_with(MintKind::Classic, MintKind::Token2022(pyusd_like())).await;
    let (lock, _, _, _) = create_and_fund(&mut env, 2, asks(5, 1_000_000)).await;
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::LOCKED);
    assert_eq!(h.quote_locked, 0);
    assert_ne!(h.quote_flags & flags::PERMANENT_DELEGATE, 0);
}

/// A real transfer fee: the lock records what the seat was credited (net of
/// the fee), and refuses funding that only covers the ladder before the fee.
#[tokio::test]
async fn token_2022_quote_transfer_fee_is_netted() {
    let fee = T22 { transfer_fee_bps: Some(100), ..T22::default() };
    let mut env = setup_with(MintKind::Classic, MintKind::Token2022(fee)).await;
    let levels = bids(3, 1_000_000);
    let need = quote_needed(&levels);

    // Exactly the ladder's need, before the 1% fee: not enough.
    let (lock, vault) = create_ready(&mut env, 3, &levels).await;
    let (result, _, _) = fund(&mut env, &lock, &vault, 0, need).await;
    assert_eq!(custom_error(result.unwrap_err()), LockError::Underfunded as u32);

    // With headroom for the fee it funds, and records the net amount.
    let (lock, vault) = create_ready(&mut env, 4, &levels).await;
    let gross = need * 2;
    let (result, _, _) = fund(&mut env, &lock, &vault, 0, gross).await;
    result.unwrap();
    let h = header(&mut env.ctx, &lock).await;
    // Token-2022 rounds the fee up: ceil(gross × 1%).
    assert_eq!(h.quote_locked, gross - (gross * 100).div_ceil(10_000));
    assert_ne!(h.quote_flags & flags::TRANSFER_FEE, 0);
}

/// Extensions that would break the lock or the market are refused.
#[tokio::test]
async fn token_2022_breaking_extensions_are_refused() {
    let cases: [(MintKind, MintKind); 3] = [
        // A permanent delegate could pull the locked supply out of the market.
        (MintKind::Token2022(T22 { permanent_delegate: true, ..T22::default() }), MintKind::Classic),
        // A hook program: Manifest's transfers can't run hooks.
        (MintKind::Classic, MintKind::Token2022(T22 { hook: Some(Some(Pubkey::new_unique())), ..T22::default() })),
        // Non-transferable quote: nothing could trade.
        (MintKind::Classic, MintKind::Token2022(T22 { non_transferable: true, ..T22::default() })),
    ];
    for (i, (base, quote)) in cases.into_iter().enumerate() {
        let mut env = setup_with(base, quote).await;
        let levels = asks(2, 1_000_000);
        let (lock, vault) = create_ready(&mut env, 10 + i as u64, &levels).await;
        let (result, _, _) = fund(&mut env, &lock, &vault, 2_000_000, 0).await;
        assert_eq!(
            custom_error(result.unwrap_err()),
            LockError::MintExtensionNotAllowed as u32,
            "case {i}"
        );
    }
}

/// A plain Token-2022 base (no risky extensions) locks like a classic one.
#[tokio::test]
async fn token_2022_base_without_risky_extensions() {
    let mut env = setup_with(MintKind::Token2022(T22::default()), MintKind::Classic).await;
    let (lock, _, _, _) = create_and_fund(&mut env, 5, asks(5, 1_000_000)).await;
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::LOCKED);
    assert_eq!(h.flags, flags::TOKEN_2022 | flags::MINT_AUTHORITY_LIVE);
    send(&mut env.ctx, &[place_levels_instruction(&lock, &env.market, &env.creator.pubkey(), 5)], &[&env.creator])
        .await
        .unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.status, status::SEALED);
}

/// Anyone can predict a lock's address and send it lamports before
/// `CreateLock`. That must not block the lock.
#[tokio::test]
async fn prefunded_lock_address_still_creates() {
    let mut env = setup().await;
    let creator = env.creator.pubkey();
    let (lock, _) = get_lock_address(&env.market, &creator, 9);
    // An attacker's front-run: the cheapest transfer the runtime allows to a
    // new address is the rent-exempt minimum for 0 bytes (~0.00089 SOL).
    let payer = env.ctx.payer.pubkey();
    let rent = env.ctx.banks_client.get_rent().await.unwrap();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(&payer, &lock, rent.minimum_balance(0))],
        &[],
    )
    .await
    .unwrap();

    let (lock2, _, _, _) = create_and_fund(&mut env, 9, asks(3, 1_000_000)).await;
    assert_eq!(lock2, lock);
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::LOCKED);
    let account = env.ctx.banks_client.get_account(lock).await.unwrap().unwrap();
    assert_eq!(account.owner, manifest_lock::ID);
}
