//! End-to-end tests against the compiled Manifest and lock programs.
//!
//! Needs `tests/fixtures/manifest.so` (scripts/fetch-manifest.sh). Run with
//! `cargo test-sbf --tools-version v1.57`, which builds the lock first.

use manifest::program::{create_market_instructions, swap_instruction, ManifestInstruction};
use manifest_lock::{
    error::LockError,
    instruction::{
        create_lock_instruction, fund_instruction, place_levels_instruction, sweep_instruction,
        write_levels_instruction, CreateLockParams, LevelParams, WriteLevelsParams,
    },
    state::{
        flags, get_lock_address, get_vault_address, status, LockHeader, FEE_WALLET,
        LOCK_HEADER_SIZE,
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
async fn create_token_account(
    ctx: &mut ProgramTestContext,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Pubkey {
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
        spl_token::instruction::initialize_account3(&program, &account.pubkey(), mint, owner)
            .unwrap()
    } else {
        t22::instruction::initialize_account3(&program, &account.pubkey(), mint, owner).unwrap()
    };
    send(
        ctx,
        &[
            create_account(
                &payer,
                &account.pubkey(),
                rent.minimum_balance(len),
                len as u64,
                &program,
            ),
            init,
        ],
        &[&account],
    )
    .await
    .unwrap();
    account.pubkey()
}

fn mint_to_ix(
    program: &Pubkey,
    mint: &Pubkey,
    to: &Pubkey,
    authority: &Pubkey,
    amount: u64,
) -> Instruction {
    if *program == spl_token::ID {
        spl_token::instruction::mint_to(program, mint, to, authority, &[], amount).unwrap()
    } else {
        t22::instruction::mint_to(program, mint, to, authority, &[], amount).unwrap()
    }
}

/// Amount of a token account of either program (same base layout).
async fn token_balance(ctx: &mut ProgramTestContext, account: &Pubkey) -> u64 {
    let data = ctx
        .banks_client
        .get_account(*account)
        .await
        .unwrap()
        .unwrap()
        .data;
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
        init.push(
            t22::instruction::initialize_permanent_delegate(&program, &mint.pubkey(), &payer)
                .unwrap(),
        );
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
        init.push(
            t22::extension::pausable::instruction::initialize(&program, &mint.pubkey(), &payer)
                .unwrap(),
        );
    }
    if let Some(hook) = ext.hook {
        types.push(ExtensionType::TransferHook);
        init.push(
            t22::extension::transfer_hook::instruction::initialize(
                &program,
                &mint.pubkey(),
                Some(payer),
                hook,
            )
            .unwrap(),
        );
    }
    if ext.non_transferable {
        types.push(ExtensionType::NonTransferable);
        init.push(
            t22::instruction::initialize_non_transferable_mint(&program, &mint.pubkey()).unwrap(),
        );
    }
    let len = ExtensionType::try_calculate_account_len::<T22Mint>(&types).unwrap();
    let rent = ctx.banks_client.get_rent().await.unwrap();
    let mut ixs = vec![create_account(
        &payer,
        &mint.pubkey(),
        rent.minimum_balance(len),
        len as u64,
        &program,
    )];
    ixs.extend(init);
    ixs.push(
        t22::instruction::initialize_mint2(&program, &mint.pubkey(), &payer, None, decimals)
            .unwrap(),
    );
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
    let ixs =
        create_market_instructions(&market.pubkey(), &base_mint, &quote_mint, &payer).unwrap();
    send(&mut ctx, &ixs, &[&market]).await.unwrap();
    send(&mut ctx, &[expand_ix(&market.pubkey(), &payer, 64)], &[])
        .await
        .unwrap();

    // The creator is the context payer's clone so it can pay rent directly.
    let creator = ctx.payer.insecure_clone();
    Env {
        ctx,
        base_mint,
        quote_mint,
        base_program,
        quote_program,
        market: market.pubkey(),
        creator,
    }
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
    let data = ctx
        .banks_client
        .get_account(*lock)
        .await
        .unwrap()
        .unwrap()
        .data;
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
            CreateLockParams {
                lock_id,
                spread: SPREAD_1PCT,
                num_levels: n,
                levels: first.to_vec(),
            },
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
                WriteLevelsParams {
                    start: (first.len() + i * 20) as u16,
                    levels: chunk.to_vec(),
                },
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
        ixs.push(mint_to_ix(
            &env.base_program,
            &env.base_mint,
            &vault_base,
            &creator,
            base,
        ));
    }
    if quote > 0 {
        ixs.push(mint_to_ix(
            &env.quote_program,
            &env.quote_mint,
            &vault_quote,
            &creator,
            quote,
        ));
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
async fn create_and_fund(
    env: &mut Env,
    lock_id: u64,
    levels: Vec<LevelParams>,
) -> (Pubkey, Pubkey, Pubkey, Pubkey) {
    let (lock, vault) = create_ready(env, lock_id, &levels).await;
    let base_needed: u64 = levels
        .iter()
        .filter(|l| !l.is_bid)
        .map(|l| l.base_atoms)
        .sum();
    let (result, vault_base, vault_quote) =
        fund(env, &lock, &vault, base_needed, quote_needed(&levels)).await;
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
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            25,
        )],
        &[&env.creator],
    )
    .await
    .unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.levels_placed, 25);
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            20,
        )],
        &[&env.creator],
    )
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
    let err = send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            1,
        )],
        &[&env.creator],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidStatus as u32);
}

#[tokio::test]
async fn a_taker_buys_from_the_lock() {
    let mut env = setup().await;
    let (lock, _, _, _) = create_and_fund(&mut env, 7, asks(10, 1_000_000_000)).await;
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            10,
        )],
        &[&env.creator],
    )
    .await
    .unwrap();

    let taker = env.ctx.payer.pubkey();
    let taker_base = create_token_account(&mut env.ctx, &env.base_mint, &taker).await;
    let taker_quote = create_token_account(&mut env.ctx, &env.quote_mint, &taker).await;
    send(
        &mut env.ctx,
        &[mint_to_ix(
            &env.quote_program,
            &env.quote_mint,
            &taker_quote,
            &taker,
            10_000_000_000,
        )],
        &[],
    )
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
            CreateLockParams {
                lock_id: 2,
                spread: SPREAD_1PCT,
                num_levels: 4,
                levels: asks(2, 1_000),
            },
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
            WriteLevelsParams {
                start: 2,
                levels: asks(2, 1_000),
            },
        )],
        &[&stranger],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::NotCreator as u32);

    // A gap is refused.
    let err = send(
        &mut env.ctx,
        &[write_levels_instruction(
            &creator,
            &lock,
            WriteLevelsParams {
                start: 3,
                levels: asks(1, 1_000),
            },
        )],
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
    levels.push(LevelParams {
        base_atoms: 1_000,
        price_mantissa: 200,
        price_exponent: -2,
        is_bid: true,
    });
    let err = send(
        &mut env.ctx,
        &[create_lock_instruction(
            &creator,
            &env.market,
            CreateLockParams {
                lock_id: 3,
                spread: SPREAD_1PCT,
                num_levels: 3,
                levels,
            },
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
        (
            CreateLockParams {
                lock_id: 4,
                spread: 50,
                num_levels: 1,
                levels: asks(1, 1),
            },
            LockError::InvalidSpread,
        ),
        (
            CreateLockParams {
                lock_id: 4,
                spread: 20_000,
                num_levels: 1,
                levels: asks(1, 1),
            },
            LockError::InvalidSpread,
        ),
        (
            CreateLockParams {
                lock_id: 4,
                spread: SPREAD_1PCT,
                num_levels: 0,
                levels: vec![],
            },
            LockError::InvalidLevelCount,
        ),
        (
            CreateLockParams {
                lock_id: 4,
                spread: SPREAD_1PCT,
                num_levels: 129,
                levels: vec![],
            },
            LockError::InvalidLevelCount,
        ),
        (
            CreateLockParams {
                lock_id: 4,
                spread: SPREAD_1PCT,
                num_levels: 1,
                levels: vec![LevelParams {
                    base_atoms: 1,
                    price_mantissa: 1,
                    price_exponent: 4,
                    is_bid: false,
                }],
            },
            LockError::InvalidLevel,
        ),
        (
            CreateLockParams {
                lock_id: 4,
                spread: SPREAD_1PCT,
                num_levels: 1,
                levels: vec![LevelParams {
                    base_atoms: 0,
                    price_mantissa: 1,
                    price_exponent: 0,
                    is_bid: false,
                }],
            },
            LockError::InvalidLevel,
        ),
    ] {
        let err = send(
            &mut env.ctx,
            &[create_lock_instruction(&creator, &env.market, params)],
            &[],
        )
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
            CreateLockParams {
                lock_id: 5,
                spread: SPREAD_1PCT,
                num_levels: 2,
                levels: asks(2, 1_000),
            },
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
            mint_to_ix(
                &env.base_program,
                &env.base_mint,
                &vault_base,
                &creator,
                1_999,
            ),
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
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            5,
        )],
        &[&env.creator],
    )
    .await
    .unwrap();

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
            accounts: vec![
                AccountMeta::new(lock, false),
                AccountMeta::new(vault, false),
            ],
            data: vec![tag],
        };
        assert!(
            send(&mut env.ctx, &[ix], &[]).await.is_err(),
            "tag {tag} accepted"
        );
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

    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            15,
        )],
        &[&env.creator],
    )
    .await
    .unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.status, status::SEALED);
    let _ = vault;
}

/// Asks-only over a Token-2022 quote: the (empty) quote account is read
/// under the Token-2022 program, and the quote mint's policy and flags apply
/// (filled asks become quote).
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
    let fee = T22 {
        transfer_fee_bps: Some(100),
        ..T22::default()
    };
    let mut env = setup_with(MintKind::Classic, MintKind::Token2022(fee)).await;
    let levels = bids(3, 1_000_000);
    let need = quote_needed(&levels);

    // Exactly the ladder's need, before the 1% fee: not enough.
    let (lock, vault) = create_ready(&mut env, 3, &levels).await;
    let (result, _, _) = fund(&mut env, &lock, &vault, 0, need).await;
    assert_eq!(
        custom_error(result.unwrap_err()),
        LockError::Underfunded as u32
    );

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
        (
            MintKind::Token2022(T22 {
                permanent_delegate: true,
                ..T22::default()
            }),
            MintKind::Classic,
        ),
        // A hook program: Manifest's transfers can't run hooks.
        (
            MintKind::Classic,
            MintKind::Token2022(T22 {
                hook: Some(Some(Pubkey::new_unique())),
                ..T22::default()
            }),
        ),
        // Non-transferable quote: nothing could trade.
        (
            MintKind::Classic,
            MintKind::Token2022(T22 {
                non_transferable: true,
                ..T22::default()
            }),
        ),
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
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            5,
        )],
        &[&env.creator],
    )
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
        &[solana_system_interface::instruction::transfer(
            &payer,
            &lock,
            rent.minimum_balance(0),
        )],
        &[],
    )
    .await
    .unwrap();

    let (lock2, _, _, _) = create_and_fund(&mut env, 9, asks(3, 1_000_000)).await;
    assert_eq!(lock2, lock);
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.status, status::LOCKED);
    let account = env
        .ctx
        .banks_client
        .get_account(lock)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.owner, manifest_lock::ID);
}

// ---- Randomized property tests ---------------------------------------------
//
// Deterministic (seeded) so any failure reproduces. Raise ROUNDS locally to
// search harder: `LOCK_FUZZ_ROUNDS=200 cargo test-sbf ...`.

use hypertree::HyperTreeValueIteratorTrait;
use manifest::{
    program::get_dynamic_value_or,
    quantities::{QuoteAtomsPerBaseAtom, WrapperU64},
    state::{MarketValue, RestingOrder},
};

/// xorshift64*: tiny, dependency-free and good enough for test inputs.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [lo, hi].
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.range(1, 100) <= percent
    }
}

fn rounds(default: u64) -> u64 {
    std::env::var("LOCK_FUZZ_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

async fn load_market(ctx: &mut ProgramTestContext, market: &Pubkey) -> MarketValue {
    let account = ctx
        .banks_client
        .get_account(*market)
        .await
        .unwrap()
        .unwrap();
    get_dynamic_value_or(account.data.as_slice()).unwrap()
}

/// The vault's resting orders: (is_bid, base atoms, price, reverse spread).
fn vault_orders(
    market: &MarketValue,
    vault: &Pubkey,
) -> Vec<(bool, u64, QuoteAtomsPerBaseAtom, u16)> {
    let index = market.get_trader_index(vault);
    let mut out = vec![];
    for (is_bid, side) in [(true, market.get_bids()), (false, market.get_asks())] {
        for (_, order) in side.iter::<RestingOrder>() {
            if order.get_trader_index() == index {
                out.push((
                    is_bid,
                    order.get_num_base_atoms().as_u64(),
                    order.get_price(),
                    order.get_reverse_spread(),
                ));
            }
        }
    }
    out.sort_by(|a, b| (a.0, a.1, a.2).partial_cmp(&(b.0, b.1, b.2)).unwrap());
    out
}

/// A random, valid ladder: asks priced 1.000..9.999 and bids 0.100..0.999
/// (mantissa × 10^-3), so bids are always below asks.
fn random_ladder(rng: &mut Rng) -> Vec<LevelParams> {
    let n_asks = rng.range(0, 60) as u16;
    let n_bids = rng.range(if n_asks == 0 { 1 } else { 0 }, 12) as u16;
    let mut levels = vec![];
    for _ in 0..n_asks {
        levels.push(LevelParams {
            base_atoms: rng.range(1, 1_000_000_000),
            price_mantissa: rng.range(1_000, 9_999) as u32,
            price_exponent: -3,
            is_bid: false,
        });
    }
    for _ in 0..n_bids {
        levels.push(LevelParams {
            base_atoms: rng.range(1, 1_000_000),
            price_mantissa: rng.range(100, 999) as u32,
            price_exponent: -3,
            is_bid: true,
        });
    }
    // Shuffle so asks and bids interleave in storage.
    for i in (1..levels.len()).rev() {
        let j = rng.range(0, i as u64) as usize;
        levels.swap(i, j);
    }
    levels
}

/// Random ladders, random spreads, random surplus funding and random
/// placement batch sizes. Every lock must seal with exactly its stored levels
/// resting on the book as reverse orders owned by the vault, and every atom
/// it was funded with must stay in the vault's seat.
#[tokio::test]
async fn fuzz_random_ladders_place_exactly_the_stored_levels() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..rounds(12) {
        let mut env = setup().await;
        let levels = random_ladder(&mut rng);
        let spread = rng.range(100, 10_000) as u32;
        let creator = env.creator.pubkey();
        let lock_id = round;
        let (lock, _) = get_lock_address(&env.market, &creator, lock_id);
        let (vault, _) = get_vault_address(&lock);

        // Create (random first chunk), then write the rest in random chunks.
        let first = (rng.range(0, levels.len().min(20) as u64) as usize).min(levels.len());
        send(
            &mut env.ctx,
            &[create_lock_instruction(
                &creator,
                &env.market,
                CreateLockParams {
                    lock_id,
                    spread,
                    num_levels: levels.len() as u16,
                    levels: levels[..first].to_vec(),
                },
            )],
            &[],
        )
        .await
        .unwrap();
        let mut written = first;
        while written < levels.len() {
            let n = rng.range(1, 20).min((levels.len() - written) as u64) as usize;
            send(
                &mut env.ctx,
                &[write_levels_instruction(
                    &creator,
                    &lock,
                    WriteLevelsParams {
                        start: written as u16,
                        levels: levels[written..written + n].to_vec(),
                    },
                )],
                &[],
            )
            .await
            .unwrap();
            written += n;
        }
        assert_eq!(
            header(&mut env.ctx, &lock).await.status,
            status::READY,
            "round {round}"
        );

        let base_needed: u64 = levels
            .iter()
            .filter(|l| !l.is_bid)
            .map(|l| l.base_atoms)
            .sum();
        // Fund with a random surplus on top of what the ladder needs.
        let base = base_needed
            + if rng.chance(50) {
                0
            } else {
                rng.range(1, 1_000)
            };
        // Exactly what the program requires (Manifest's own rounding), with a
        // random surplus only half the time, so the exact edge is exercised.
        let exact_quote: u64 = levels
            .iter()
            .filter(|l| l.is_bid)
            .map(|l| {
                QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(
                    l.price_mantissa,
                    l.price_exponent,
                )
                .unwrap()
                .checked_quote_for_base(manifest::quantities::BaseAtoms::new(l.base_atoms), true)
                .unwrap()
                .as_u64()
            })
            .sum();
        let quote = exact_quote
            + if rng.chance(50) {
                0
            } else {
                rng.range(1, 1_000)
            };
        let (result, _, _) = fund(&mut env, &lock, &vault, base, quote).await;
        result.unwrap();
        let h = header(&mut env.ctx, &lock).await;
        assert_eq!(
            (h.status, h.base_locked),
            (status::LOCKED, base),
            "round {round}"
        );

        // Place in random batch sizes until sealed.
        loop {
            let h = header(&mut env.ctx, &lock).await;
            if h.status == status::SEALED {
                break;
            }
            let remaining = (h.num_levels - h.levels_placed) as u64;
            let count = rng.range(1, remaining.min(25)) as u8;
            send(
                &mut env.ctx,
                &[place_levels_instruction(
                    &lock,
                    &env.market,
                    &env.creator.pubkey(),
                    count,
                )],
                &[&env.creator],
            )
            .await
            .unwrap();
        }

        // The book holds exactly the stored levels, as reverse orders with
        // the lock's spread, all owned by the vault.
        let market = load_market(&mut env.ctx, &env.market).await;
        let mut expected: Vec<_> = levels
            .iter()
            .map(|l| {
                (
                    l.is_bid,
                    l.base_atoms,
                    QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(
                        l.price_mantissa,
                        l.price_exponent,
                    )
                    .unwrap(),
                    spread as u16,
                )
            })
            .collect();
        expected.sort_by(|a, b| (a.0, a.1, a.2).partial_cmp(&(b.0, b.1, b.2)).unwrap());
        assert_eq!(
            vault_orders(&market, &vault),
            expected,
            "round {round}: book != stored ladder"
        );

        // Funds: what isn't resting in asks stays withdrawable-in-seat (and
        // can never be withdrawn, since the vault never signs a withdraw).
        let (free_base, _) = market.get_trader_balance(&vault);
        assert_eq!(
            free_base.as_u64(),
            base - base_needed,
            "round {round}: base accounting"
        );
    }
}

/// An attacker throws random and mutated instructions at the lock program
/// around a sealed lock. Nothing about the lock, the vault's seat, its orders
/// or the market's token vaults may change.
#[tokio::test]
async fn fuzz_attacker_instructions_change_nothing() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut env = setup().await;
    let mut levels = asks(10, 1_000_000);
    levels.extend(bids(3, 1_000_000));
    let (lock, vault, vault_base, vault_quote) = create_and_fund(&mut env, 1, levels).await;
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            13,
        )],
        &[&env.creator],
    )
    .await
    .unwrap();

    // A funded attacker, distinct from the creator.
    let attacker = Keypair::new();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &attacker.pubkey(),
            10_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();

    let (market_base_vault, _) =
        manifest::validation::get_vault_address(&env.market, &env.base_mint);
    let (market_quote_vault, _) =
        manifest::validation::get_vault_address(&env.market, &env.quote_mint);
    let pool = [
        lock,
        vault,
        env.market,
        env.base_mint,
        env.quote_mint,
        vault_base,
        vault_quote,
        market_base_vault,
        market_quote_vault,
        spl_token::ID,
        solana_system_interface::program::ID,
        manifest::ID,
        manifest_lock::ID,
        attacker.pubkey(),
        env.creator.pubkey(),
    ];

    let snapshot = |m: &MarketValue| (vault_orders(m, &vault), m.get_trader_balance(&vault));
    let lock_before = env
        .ctx
        .banks_client
        .get_account(lock)
        .await
        .unwrap()
        .unwrap()
        .data;
    let market_before = snapshot(&load_market(&mut env.ctx, &env.market).await);
    let vaults_before = (
        token_balance(&mut env.ctx, &market_base_vault).await,
        token_balance(&mut env.ctx, &market_quote_vault).await,
    );

    let well_formed = |rng: &mut Rng| -> Instruction {
        let a = attacker.pubkey();
        match rng.range(0, 4) {
            0 => place_levels_instruction(&lock, &env.market, &a, rng.range(0, 30) as u8),
            1 => fund_instruction(
                &a,
                &lock,
                &env.market,
                &env.base_mint,
                &env.quote_mint,
                &vault_base,
                &vault_quote,
                &spl_token::ID,
                &spl_token::ID,
            ),
            2 => write_levels_instruction(
                &a,
                &lock,
                WriteLevelsParams {
                    start: 0,
                    levels: asks(1, 1),
                },
            ),
            3 => create_lock_instruction(
                &a,
                &env.market,
                CreateLockParams {
                    lock_id: rng.next(),
                    spread: 1_000,
                    num_levels: 1,
                    levels: asks(1, 1),
                },
            ),
            _ => {
                // A Manifest Withdraw naming the vault, unsigned.
                let mut data = vec![3u8];
                data.extend_from_slice(&1u64.to_le_bytes());
                data.push(0);
                Instruction {
                    program_id: manifest::ID,
                    accounts: vec![
                        AccountMeta::new(vault, false),
                        AccountMeta::new(env.market, false),
                        AccountMeta::new(vault_base, false),
                        AccountMeta::new(market_base_vault, false),
                        AccountMeta::new_readonly(spl_token::ID, false),
                        AccountMeta::new_readonly(env.base_mint, false),
                    ],
                    data,
                }
            }
        }
    };

    let mut landed = 0;
    let attempts = rounds(300);
    for _ in 0..attempts {
        let ix = if rng.chance(50) {
            // Well-formed, then maybe mutated: swap an account, flip a byte.
            let mut ix = well_formed(&mut rng);
            if !ix.accounts.is_empty() && rng.chance(50) {
                let i = rng.range(0, ix.accounts.len() as u64 - 1) as usize;
                ix.accounts[i].pubkey = pool[rng.range(0, pool.len() as u64 - 1) as usize];
                ix.accounts[i].is_signer = ix.accounts[i].pubkey == attacker.pubkey();
            }
            if !ix.data.is_empty() && rng.chance(30) {
                let i = rng.range(0, ix.data.len() as u64 - 1) as usize;
                ix.data[i] = rng.next() as u8;
            }
            ix
        } else {
            // Pure garbage: random tag, data and accounts.
            let mut data = vec![if rng.chance(70) {
                rng.range(0, 4) as u8
            } else {
                rng.next() as u8
            }];
            for _ in 0..rng.range(0, 64) {
                data.push(rng.next() as u8);
            }
            let accounts = (0..rng.range(0, 14))
                .map(|_| {
                    let key = pool[rng.range(0, pool.len() as u64 - 1) as usize];
                    let signer = key == attacker.pubkey();
                    if rng.chance(50) {
                        AccountMeta::new(key, signer)
                    } else {
                        AccountMeta::new_readonly(key, signer)
                    }
                })
                .collect();
            Instruction {
                program_id: manifest_lock::ID,
                accounts,
                data,
            }
        };
        // Only the attacker signs (and pays).
        if ix
            .accounts
            .iter()
            .any(|m| m.is_signer && m.pubkey != attacker.pubkey())
        {
            continue;
        }
        let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&attacker.pubkey()),
            &[&attacker],
            blockhash,
        );
        if env.ctx.banks_client.process_transaction(tx).await.is_ok() {
            landed += 1;
        }
    }

    // Some attacker transactions may land (e.g. creating their own lock);
    // none may touch ours.
    let lock_after = env
        .ctx
        .banks_client
        .get_account(lock)
        .await
        .unwrap()
        .unwrap()
        .data;
    assert_eq!(lock_after, lock_before, "lock account changed");
    let market_after = snapshot(&load_market(&mut env.ctx, &env.market).await);
    assert_eq!(
        market_after, market_before,
        "vault orders or seat balance changed"
    );
    assert_eq!(
        (
            token_balance(&mut env.ctx, &market_base_vault).await,
            token_balance(&mut env.ctx, &market_quote_vault).await,
        ),
        vaults_before,
        "market token vaults changed"
    );
    println!("attacker transactions: {attempts}, landed: {landed}");
}

/// Only the creator may make the first placement right after funding, so a
/// dev buy in the creator's first placement can't be front-run by someone
/// placing the levels first. After the window, anyone may.
#[tokio::test]
async fn first_placement_is_reserved_for_the_creator() {
    let mut env = setup().await;
    let (lock, _, _, _) = create_and_fund(&mut env, 1, asks(30, 1_000_000)).await;

    let stranger = Keypair::new();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &stranger.pubkey(),
            1_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[place_levels_instruction(
            &lock,
            &env.market,
            &stranger.pubkey(),
            5,
        )],
        Some(&stranger.pubkey()),
        &[&stranger],
        blockhash,
    );
    let err = env
        .ctx
        .banks_client
        .process_transaction(tx)
        .await
        .unwrap_err();
    assert_eq!(custom_error(err), LockError::NotCreator as u32);

    // The creator can.
    send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            5,
        )],
        &[&env.creator],
    )
    .await
    .unwrap();
    // After the first placement, anyone may continue.
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[place_levels_instruction(
            &lock,
            &env.market,
            &stranger.pubkey(),
            5,
        )],
        Some(&stranger.pubkey()),
        &[&stranger],
        blockhash,
    );
    env.ctx.banks_client.process_transaction(tx).await.unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.levels_placed, 10);
}

/// If the creator funds and walks away, anyone can place after the window.
#[tokio::test]
async fn anyone_places_after_the_creator_window() {
    let mut env = setup().await;
    let (lock, _, _, _) = create_and_fund(&mut env, 1, asks(5, 1_000_000)).await;
    let funded = header(&mut env.ctx, &lock).await.funded_slot;
    env.ctx
        .warp_to_slot(funded + manifest_lock::processor::CREATOR_FIRST_PLACE_SLOTS + 2)
        .unwrap();

    let stranger = Keypair::new();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &stranger.pubkey(),
            1_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[place_levels_instruction(
            &lock,
            &env.market,
            &stranger.pubkey(),
            5,
        )],
        Some(&stranger.pubkey()),
        &[&stranger],
        blockhash,
    );
    env.ctx.banks_client.process_transaction(tx).await.unwrap();
    assert_eq!(header(&mut env.ctx, &lock).await.status, status::SEALED);
}

// ---- Orders resting before the ladder --------------------------------------

/// Calls PlaceLevels (asking for as many as allowed) until the lock seals.
/// When levels could fill against the book the program places fewer per
/// call, so callers loop on the lock's state like this.
async fn place_all(env: &mut Env, lock: &Pubkey) {
    for _ in 0..200 {
        let h = header(&mut env.ctx, lock).await;
        if h.status == status::SEALED {
            return;
        }
        let count = (h.num_levels - h.levels_placed).min(25) as u8;
        send(
            &mut env.ctx,
            &[place_levels_instruction(
                lock,
                &env.market,
                &env.creator.pubkey(),
                count,
            )],
            &[&env.creator],
        )
        .await
        .unwrap();
    }
    panic!("lock never sealed");
}

/// Someone else's funded seat on the market, for resting their own orders.
async fn rest_order(
    env: &mut Env,
    who: &Keypair,
    is_bid: bool,
    base_atoms: u64,
    mantissa: u32,
    exponent: i8,
) {
    rest_order_typed(env, who, is_bid, base_atoms, mantissa, exponent, false).await
}

/// `rest_order`, optionally as the bot's own reverse order (1% spread).
async fn rest_order_typed(
    env: &mut Env,
    who: &Keypair,
    is_bid: bool,
    base_atoms: u64,
    mantissa: u32,
    exponent: i8,
    reverse: bool,
) {
    use manifest::program::{
        batch_update::PlaceOrderParams, batch_update_instruction, claim_seat_instruction,
        deposit_instruction,
    };
    use manifest::state::OrderType;
    let (order_type, last_valid) = if reverse {
        (OrderType::Reverse, 1_000)
    } else {
        (OrderType::Limit, 0)
    };
    let trader = who.pubkey();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &trader,
            1_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();
    let (mint, program) = if is_bid {
        (env.quote_mint, env.quote_program)
    } else {
        (env.base_mint, env.base_program)
    };
    let token = create_token_account(&mut env.ctx, &mint, &trader).await;
    // Enough quote for any test bid (well below any supply limit across many
    // bots); asks need exactly their base.
    let amount = if is_bid {
        1_000_000_000_000_000
    } else {
        base_atoms
    };
    let ixs = vec![
        mint_to_ix(&program, &mint, &token, &env.creator.pubkey(), amount),
        claim_seat_instruction(&env.market, &trader),
        deposit_instruction(&env.market, &trader, &mint, amount, &token, program, None),
        batch_update_instruction(
            &env.market,
            &trader,
            None,
            vec![],
            vec![PlaceOrderParams::new(
                base_atoms, mantissa, exponent, is_bid, order_type, last_valid,
            )],
            // Both globals, so crossing another bot's global order trades
            // (Manifest skips a global that was never created).
            Some(env.base_mint),
            Some(env.base_program),
            Some(env.quote_mint),
            Some(env.quote_program),
        ),
    ];
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx =
        Transaction::new_signed_with_payer(&ixs, Some(&trader), &[who, &env.creator], blockhash);
    env.ctx.banks_client.process_transaction(tx).await.unwrap();
}

/// A bid resting at or above the ladder's ask prices before the levels go
/// up. Placing the asks fills it immediately (the vault is the taker), and
/// the quote received must still end up as the floor: a reverse bid at the
/// level's flip price, exactly as if a buyer had taken the resting ask. It
/// must not sit idle in the vault's seat.
#[tokio::test]
async fn ask_crossing_a_resting_bid_still_builds_the_floor() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(10, 1_000_000)).await;
    // Bot bids 1.20 for three levels' worth, before the ladder is placed.
    let bot = Keypair::new();
    rest_order(&mut env, &bot, true, 3_000_000, 120, -2).await;

    place_all(&mut env, &lock).await;

    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, free_quote) = market.get_trader_balance(&vault);
    let orders = vault_orders(&market, &vault);
    let bids: Vec<_> = orders.iter().filter(|o| o.0).collect();
    println!(
        "free base {} free quote {} vault bids {:?}",
        free_base.as_u64(),
        free_quote.as_u64(),
        bids
    );
    // What the bot paid is on the book as floor bids, not idle (dust aside).
    assert!(
        free_quote.as_u64() < 1_000,
        "quote left idle in the seat: {}",
        free_quote.as_u64()
    );
    assert!(!bids.is_empty(), "no floor bid for the crossed levels");
    assert_eq!(free_base.as_u64(), 0);
}

/// Review P2: quote already sitting in the vault's quote account of an
/// asks-only lock is deposited and recorded at funding, not stranded in a
/// token account the vault will never sign for again.
#[tokio::test]
async fn asks_only_fund_deposits_stray_quote() {
    let mut env = setup().await;
    let levels = asks(5, 1_000_000);
    let (lock, vault) = create_ready(&mut env, 1, &levels).await;
    let (result, _, vault_quote) = fund(&mut env, &lock, &vault, 5_000_000, 7_000_000).await;
    result.unwrap();
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.quote_locked, 7_000_000);
    assert_eq!(token_balance(&mut env.ctx, &vault_quote).await, 0);
    let market = load_market(&mut env.ctx, &env.market).await;
    let (_, free_quote) = market.get_trader_balance(&vault);
    assert_eq!(
        free_quote.as_u64(),
        7_000_000,
        "stray quote not in the seat"
    );
}

/// Review P1: a wall of very cheap asks resting below the lock's bids. Each
/// bid level must spend its whole quote budget on the book in one go (the
/// cheap tokens it buys are offered back as asks), so that once sealed no
/// quote sits idle in the seat. Sizing bids by their stored base alone left
/// almost all of it idle: each re-bid hit the cheap wall again until the
/// correction cap.
#[tokio::test]
async fn cheap_ask_wall_cannot_strand_a_bid_budget() {
    let mut env = setup().await;
    let levels = bids(4, 1_000_000);
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, levels.clone()).await;
    // 1B tokens offered at 0.01, far below the lock's bids (0.90 ... 0.75),
    // plus a second, slightly dearer wall so fills span prices.
    let seller = Keypair::new();
    rest_order(&mut env, &seller, false, 1_000_000_000, 1, -2).await;
    let seller2 = Keypair::new();
    rest_order(&mut env, &seller2, false, 50_000_000, 2, -2).await;

    place_all(&mut env, &lock).await;

    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, free_quote) = market.get_trader_balance(&vault);
    let orders = vault_orders(&market, &vault);
    println!(
        "free base {} free quote {} vault orders {}",
        free_base.as_u64(),
        free_quote.as_u64(),
        orders.len()
    );
    assert!(
        free_quote.as_u64() < 1_000,
        "quote left idle in the seat: {} of {}",
        free_quote.as_u64(),
        quote_needed(&levels)
    );
    assert_eq!(free_base.as_u64(), 0, "bought tokens left idle");
    assert!(
        orders.iter().any(|o| !o.0),
        "bought tokens not offered back"
    );
}

/// A bid level placed into a resting ask (a general lock with a floor):
/// what the vault buys as a taker must come back as an ask at the flip
/// price, not sit idle.
#[tokio::test]
async fn bid_crossing_a_resting_ask_offers_the_tokens_back() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, bids(4, 1_000_000)).await;
    // Someone sells at 0.50, below the lock's bids (0.90, 0.85, ...).
    let seller = Keypair::new();
    rest_order(&mut env, &seller, false, 2_500_000, 50, -2).await;

    place_all(&mut env, &lock).await;
    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, _) = market.get_trader_balance(&vault);
    let asks: Vec<_> = vault_orders(&market, &vault)
        .into_iter()
        .filter(|o| !o.0)
        .collect();
    assert_eq!(free_base.as_u64(), 0, "bought tokens left idle");
    assert!(!asks.is_empty(), "bought tokens not offered back");
}

/// Global orders resting on either side of the book.
fn count_globals(m: &MarketValue) -> u64 {
    [m.get_bids(), m.get_asks()]
        .into_iter()
        .map(|side| {
            side.iter::<RestingOrder>()
                .filter(|(_, o)| o.is_global())
                .count() as u64
        })
        .sum()
}

/// Random ladders placed into a market where a bot keeps resting its own
/// orders (limit and reverse, both sides, random prices that often cross
/// the ladder) before every placement batch. Once sealed, nothing the lock
/// took in may sit idle in the vault's seat: only its funding surplus and
/// rounding dust.
#[tokio::test]
async fn fuzz_ladders_against_an_opponent_leave_nothing_idle() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let mut worst_remainder: u64 = 0;
    let mut globals_rested: u64 = 0;
    let mut globals_hit: u64 = 0;
    for round in 0..rounds(12) {
        let mut env = setup().await;
        let levels = random_ladder(&mut rng);
        let (lock, vault) = create_ready(&mut env, round, &levels).await;
        let base_needed: u64 = levels
            .iter()
            .filter(|l| !l.is_bid)
            .map(|l| l.base_atoms)
            .sum();
        let quote = quote_needed(&levels);
        let (result, _, _) = fund(&mut env, &lock, &vault, base_needed, quote).await;
        result.unwrap();
        // The lock's highest bid price, to tell whether the bot ever offered
        // tokens below it (the only way quote can legitimately end up off the
        // book: the bid buys them cheaper than its price and keeps the rest).
        let top_bid: Option<QuoteAtomsPerBaseAtom> = levels
            .iter()
            .filter(|l| l.is_bid)
            .map(|l| {
                QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(
                    l.price_mantissa,
                    l.price_exponent,
                )
                .unwrap()
            })
            .max_by(|a, b| a.partial_cmp(b).unwrap());
        let mut sold_below_bids = false;

        loop {
            let h = header(&mut env.ctx, &lock).await;
            if h.status == status::SEALED {
                break;
            }
            // The bot rests 0-3 orders at prices around the ladder's range
            // (asks priced 1.000-9.999, bids 0.100-0.999).
            for _ in 0..rng.range(0, 3) {
                let bot = Keypair::new();
                let is_bid = rng.chance(50);
                let mantissa = rng.range(100, 12_000) as u32;
                if !is_bid
                    && top_bid.is_some_and(|top| {
                        QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(mantissa, -3).unwrap()
                            < top
                    })
                {
                    sold_below_bids = true;
                }
                if rng.chance(30) {
                    // Global orders: 1-3 for one maker sharing one balance,
                    // fully, partly or not at all backed.
                    let orders: Vec<(u64, u32, i8)> = (0..rng.range(1, 3))
                        .map(|_| {
                            (
                                rng.range(1, 3_000_000),
                                (mantissa as u64 + rng.range(0, 500)).min(12_000) as u32,
                                -3,
                            )
                        })
                        .collect();
                    let keep = [100, 100, 60, 30, 0][rng.range(0, 4) as usize];
                    // Crossing ones are refused (global orders are post-only).
                    if rest_global_orders(&mut env, &bot, is_bid, &orders, keep).await {
                        globals_rested += 1;
                    }
                } else {
                    rest_order_typed(
                        &mut env,
                        &bot,
                        is_bid,
                        rng.range(1, 3_000_000),
                        mantissa,
                        -3,
                        rng.chance(40),
                    )
                    .await;
                }
            }
            let remaining = (h.num_levels - h.levels_placed) as u64;
            let count = rng.range(1, remaining.min(25)) as u8;
            let before = load_market(&mut env.ctx, &env.market).await;
            let globals_before = count_globals(&before);
            let best_bid = before
                .get_bids()
                .iter::<RestingOrder>()
                .next()
                .map(|(_, o)| o.get_price());
            let best_ask = before
                .get_asks()
                .iter::<RestingOrder>()
                .next()
                .map(|(_, o)| o.get_price());
            // As a client would: both sides' globals (Manifest skips one
            // that was never created) and a raised compute limit.
            let globals = [
                (env.base_mint, env.base_program),
                (env.quote_mint, env.quote_program),
            ];
            // Clients placing into a crossing book also request the full
            // 256KB heap: the careful path's CPIs can outgrow the default
            // 32KB (the bump allocator never frees).
            let ixs = [
                solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                    1_400_000,
                ),
                solana_compute_budget_interface::ComputeBudgetInstruction::request_heap_frame(
                    256 * 1024,
                ),
                manifest_lock::instruction::place_levels_instruction_with_globals(
                    &lock,
                    &env.market,
                    &env.creator.pubkey(),
                    count,
                    &globals,
                ),
            ];
            if let Err(e) = send(&mut env.ctx, &ixs, &[&env.creator]).await {
                // Replay it as a simulation for the program logs.
                let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
                let tx = Transaction::new_signed_with_payer(
                    &ixs,
                    Some(&env.ctx.payer.pubkey()),
                    &[&env.ctx.payer, &env.creator],
                    blockhash,
                );
                let sim = env.ctx.banks_client.simulate_transaction(tx).await.unwrap();
                let logs = sim
                    .simulation_details
                    .map(|d| d.logs.join("\n"))
                    .unwrap_or_default();
                let book = |side: &str, m: &MarketValue| -> String {
                    let tree = if side == "bids" {
                        m.get_bids()
                    } else {
                        m.get_asks()
                    };
                    tree.iter::<RestingOrder>()
                        .map(|(_, o)| {
                            format!(
                                "{}{} {}@{:?}",
                                if o.is_global() { "G " } else { "" },
                                if o.get_trader_index() == m.get_trader_index(&vault) {
                                    "vault"
                                } else {
                                    "other"
                                },
                                o.get_num_base_atoms().as_u64(),
                                o.get_price()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let batch = &levels[h.levels_placed as usize..];
                panic!(
                    "round {round}: placement of {count} from {} failed: {e:?}\nlevels {:?}\nbids: {}\nasks: {}\nlogs:\n{logs}",
                    h.levels_placed,
                    batch.iter().take(count as usize).map(|l| (l.is_bid, l.base_atoms, l.price_mantissa, l.price_exponent)).collect::<Vec<_>>(),
                    book("bids", &before),
                    book("asks", &before),
                );
            }
            let after = load_market(&mut env.ctx, &env.market).await;
            globals_hit += globals_before.saturating_sub(count_globals(&after));
            // Invariant after every call: idle intake stays at dust. Free
            // balances may also hold not-yet-placed levels' funds and surplus.
            let h2 = header(&mut env.ctx, &lock).await;
            let unplaced = &levels[h2.levels_placed as usize..];
            let unplaced_base: u64 = unplaced
                .iter()
                .filter(|l| !l.is_bid)
                .map(|l| l.base_atoms)
                .sum();
            let m = load_market(&mut env.ctx, &env.market).await;
            let (fb, fq) = m.get_trader_balance(&vault);
            let all_quote = quote_needed(&levels);
            if fb.as_u64() > unplaced_base + 20 * levels.len() as u64
                || fq.as_u64() > all_quote + 20 * levels.len() as u64
            {
                let batch = &levels[h.levels_placed as usize..h2.levels_placed as usize];
                panic!(
                    "round {round}: idle after placing {}..{} (asked {count}): free base {} (unplaced {unplaced_base}), free quote {} (all bid quote {all_quote})\nbest bid {:?} best ask {:?}\nbatch {:?}",
                    h.levels_placed, h2.levels_placed, fb.as_u64(), fq.as_u64(), best_bid, best_ask,
                    batch.iter().map(|l| (l.is_bid, l.base_atoms, l.price_mantissa, l.price_exponent)).collect::<Vec<_>>()
                );
            }
        }

        // Funding was exact for base, so any free base is idle intake; free
        // quote beyond the bids' requirement is idle intake. Allow rounding
        // dust: under one atom of price per corrective order.
        let market = load_market(&mut env.ctx, &env.market).await;
        let (free_base, free_quote) = market.get_trader_balance(&vault);
        let dust: u64 = 20 * levels.len() as u64;
        let quote_extra: u64 = quote.saturating_sub(
            levels
                .iter()
                .filter(|l| l.is_bid)
                .map(|l| {
                    QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(
                        l.price_mantissa,
                        l.price_exponent,
                    )
                    .unwrap()
                    .checked_quote_for_base(
                        manifest::quantities::BaseAtoms::new(l.base_atoms),
                        true,
                    )
                    .unwrap()
                    .as_u64()
                })
                .sum(),
        );
        // When someone sells to the lock below its bid price, the quote the
        // bid saves is rested as more bid at that price, which can buy more
        // and save again; the program stops after a few rounds, so a share of
        // that windfall can stay locked off the book. Nothing else may.
        let exact_bid_quote: u64 = levels
            .iter()
            .filter(|l| l.is_bid)
            .map(|l| {
                QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(
                    l.price_mantissa,
                    l.price_exponent,
                )
                .unwrap()
                .checked_quote_for_base(manifest::quantities::BaseAtoms::new(l.base_atoms), true)
                .unwrap()
                .as_u64()
            })
            .sum();
        // Off-book quote is only allowed when the bot sold below the lock's
        // bids, and never more than the lock's own bid quote.
        // Since bids are sized by quote budget (review P1), even that case
        // leaves only dust: no allowance.
        let _ = (sold_below_bids, exact_bid_quote);
        let remainder_allowance: u64 = 0;
        assert!(
            free_base.as_u64() <= dust,
            "round {round}: idle base {}",
            free_base.as_u64()
        );
        let idle_quote = free_quote.as_u64().saturating_sub(quote_extra);
        worst_remainder = worst_remainder.max(idle_quote);
        assert!(
            idle_quote <= dust + remainder_allowance,
            "round {round}: idle quote {idle_quote} beyond surplus (allowance {remainder_allowance} + dust {dust})"
        );
    }
    println!("opponent fuzz: worst idle quote remainder {worst_remainder} atoms");
    println!(
        "opponent fuzz: {globals_rested} global order groups rested, {globals_hit} global orders filled or removed by placements"
    );
}

/// A level whose flip price would fall outside Manifest's reverse-order price
/// range (here a bid at the top of the range, which would flip to an ask above
/// it) is refused when the ladder is completed, not discovered at placement.
#[tokio::test]
async fn levels_that_cannot_flip_are_refused() {
    let mut env = setup().await;
    let creator = env.creator.pubkey();
    let levels = vec![LevelParams {
        base_atoms: 1,
        price_mantissa: u32::MAX,
        price_exponent: 3,
        is_bid: true,
    }];
    let err = send(
        &mut env.ctx,
        &[create_lock_instruction(
            &creator,
            &env.market,
            CreateLockParams {
                lock_id: 1,
                spread: SPREAD_1PCT,
                num_levels: 1,
                levels,
            },
        )],
        &[],
    )
    .await
    .unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidLevel as u32);
}

// ---- Sweep ------------------------------------------------------------------

/// Token accounts a sweep pays through and into.
#[derive(Clone, Copy)]
struct SweepAccounts {
    vault_quote: Pubkey,
    creator_quote: Pubkey,
    fee_quote: Pubkey,
}

async fn sweep_accounts(env: &mut Env, vault: &Pubkey) -> SweepAccounts {
    let creator = env.creator.pubkey();
    SweepAccounts {
        vault_quote: create_token_account(&mut env.ctx, &env.quote_mint, vault).await,
        creator_quote: create_token_account(&mut env.ctx, &env.quote_mint, &creator).await,
        fee_quote: create_token_account(&mut env.ctx, &env.quote_mint, &FEE_WALLET).await,
    }
}

async fn sweep(env: &mut Env, lock: &Pubkey, a: &SweepAccounts) -> Result<(), BanksClientError> {
    let creator = env.creator.insecure_clone();
    sweep_as(env, lock, a, &creator).await
}

/// Sweep sent and paid for by `caller`.
async fn sweep_as(
    env: &mut Env,
    lock: &Pubkey,
    a: &SweepAccounts,
    caller: &Keypair,
) -> Result<(), BanksClientError> {
    let payer = env.ctx.payer.pubkey();
    if caller.pubkey() != payer {
        send(
            &mut env.ctx,
            &[solana_system_interface::instruction::transfer(
                &payer,
                &caller.pubkey(),
                100_000_000,
            )],
            &[],
        )
        .await
        .unwrap();
    }
    let ix = sweep_instruction(
        lock,
        &env.market,
        &env.base_mint,
        &env.quote_mint,
        &a.vault_quote,
        &a.creator_quote,
        &a.fee_quote,
        &env.quote_program,
        &caller.pubkey(),
    );
    // A fresh blockhash each time: two identical sweeps under one blockhash
    // are the same transaction, and the bank would answer the second from its
    // status cache instead of running it.
    let blockhash = env.ctx.get_new_latest_blockhash().await.unwrap();
    let tx =
        Transaction::new_signed_with_payer(&[ix], Some(&caller.pubkey()), &[caller], blockhash);
    env.ctx.banks_client.process_transaction(tx).await
}

/// A sweep may leave holders' exit unchanged or a hair better (the trimmed
/// bid is re-placed at its price rounded up), never worse.
fn assert_exit_kept(before: u64, after: u64, what: &str) {
    assert!(
        after >= before && after <= before + before / 10_000_000 + 2,
        "{what}: exit {before} -> {after}"
    );
}

/// Removes the base mint's authority (tests mint with the creator as
/// authority): sweeps refuse while more supply could be minted.
async fn revoke_mint_authority(env: &mut Env) {
    let creator = env.creator.pubkey();
    let ix = spl_token::instruction::set_authority(
        &env.base_program,
        &env.base_mint,
        None,
        spl_token::instruction::AuthorityType::MintTokens,
        &creator,
        &[],
    )
    .unwrap();
    send(&mut env.ctx, &[ix], &[]).await.unwrap();
}

/// Sweeps until there's nothing left; returns the number of successful calls.
async fn sweep_all(env: &mut Env, lock: &Pubkey, a: &SweepAccounts) -> u32 {
    for calls in 0..50 {
        if let Err(e) = sweep(env, lock, a).await {
            assert_eq!(custom_error(e), LockError::NothingToSweep as u32);
            return calls;
        }
    }
    panic!("sweep never finished");
}

/// A trader with base and quote accounts on the market's mints.
struct Trader {
    key: Keypair,
    base: Pubkey,
    quote: Pubkey,
}

async fn trader(env: &mut Env, quote: u64) -> Trader {
    let key = Keypair::new();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &key.pubkey(),
            1_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();
    let base = create_token_account(&mut env.ctx, &env.base_mint, &key.pubkey()).await;
    let quote_account = create_token_account(&mut env.ctx, &env.quote_mint, &key.pubkey()).await;
    if quote > 0 {
        let creator = env.creator.pubkey();
        let ix = mint_to_ix(
            &env.quote_program,
            &env.quote_mint,
            &quote_account,
            &creator,
            quote,
        );
        send(&mut env.ctx, &[ix], &[]).await.unwrap();
    }
    Trader {
        key,
        base,
        quote: quote_account,
    }
}

/// Market swap: spend `quote_in` on base, or sell `base_in` for quote.
async fn swap(env: &mut Env, t: &Trader, is_base_in: bool, amount: u64) {
    let ix = swap_instruction(
        &env.market,
        &t.key.pubkey(),
        &env.base_mint,
        &env.quote_mint,
        &t.base,
        &t.quote,
        amount,
        0,
        is_base_in,
        true,
        env.base_program,
        env.quote_program,
        false,
    );
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(&[ix], Some(&t.key.pubkey()), &[&t.key], blockhash);
    env.ctx.banks_client.process_transaction(tx).await.unwrap();
}

/// `t` burns `amount` base: supply that can never sell into the lock again,
/// which is what turns floor bids into surplus.
async fn burn(env: &mut Env, t: &Trader, amount: u64) {
    let ix = spl_token::instruction::burn(
        &env.base_program,
        &t.base,
        &env.base_mint,
        &t.key.pubkey(),
        &[],
        amount,
    )
    .unwrap();
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(&[ix], Some(&t.key.pubkey()), &[&t.key], blockhash);
    env.ctx.banks_client.process_transaction(tx).await.unwrap();
}

/// Base atoms outside the lock: supply less its free base and resting asks.
async fn circulating(env: &mut Env, vault: &Pubkey) -> u64 {
    let mint = env
        .ctx
        .banks_client
        .get_account(env.base_mint)
        .await
        .unwrap()
        .unwrap();
    let supply = u64::from_le_bytes(mint.data[36..44].try_into().unwrap());
    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, _) = market.get_trader_balance(vault);
    let asks: u64 = vault_orders(&market, vault)
        .iter()
        .filter(|o| !o.0)
        .map(|o| o.1)
        .sum();
    supply - free_base.as_u64() - asks
}

/// Quote atoms selling `base` into the vault's bids would raise, best bid
/// first: what holders of that much can exit for through the lock.
fn exit_value(market: &MarketValue, vault: &Pubkey, mut base: u64) -> u64 {
    let index = market.get_trader_index(vault);
    let mut quote: u64 = 0;
    for (_, order) in market.get_bids().iter::<RestingOrder>() {
        if base == 0 {
            break;
        }
        if order.get_trader_index() != index {
            continue;
        }
        let take = base.min(order.get_num_base_atoms().as_u64());
        quote += order
            .get_price()
            .checked_quote_for_base(manifest::quantities::BaseAtoms::new(take), false)
            .unwrap()
            .as_u64();
        base -= take;
    }
    quote
}

/// Quote the lock holds: in its bids (what Manifest locked for each) plus
/// free in its seat. A sweep never takes it below `quote_locked`.
fn lock_quote(market: &MarketValue, vault: &Pubkey) -> u64 {
    let index = market.get_trader_index(vault);
    let mut quote: u64 = market.get_trader_balance(vault).1.as_u64();
    for (_, order) in market.get_bids().iter::<RestingOrder>() {
        if order.get_trader_index() == index {
            quote += order
                .get_price()
                .checked_quote_for_base(order.get_num_base_atoms(), true)
                .unwrap()
                .as_u64();
        }
    }
    quote
}

async fn vault_asks(env: &mut Env, vault: &Pubkey) -> Vec<(bool, u64, QuoteAtomsPerBaseAtom, u16)> {
    let market = load_market(&mut env.ctx, &env.market).await;
    vault_orders(&market, vault)
        .into_iter()
        .filter(|o| !o.0)
        .collect()
}

/// The core promise: a sweep never makes what the circulating supply can
/// sell into the lock for worse, never touches asks, and splits what it
/// takes 50/50. A holder then sells everything at the pre-sweep exit value.
#[tokio::test]
async fn sweep_keeps_every_holders_exit() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(10, 1_000_000)).await;
    let accounts = sweep_accounts(&mut env, &vault).await;
    revoke_mint_authority(&mut env).await;

    // Sealed but nothing traded: no bids, nothing to sweep.
    place_all(&mut env, &lock).await;
    let err = sweep(&mut env, &lock, &accounts).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::NothingToSweep as u32);

    // Buy ~6 levels: each fill flips into a floor bid one spread lower,
    // holding the whole purchase price, so the bids buy back ~1% more than
    // was sold. Selling some back keeps that surplus; burning (supply gone
    // for good) adds more.
    let t = trader(&mut env, 10_000_000).await;
    swap(&mut env, &t, false, 6_500_000).await;
    let bought = token_balance(&mut env.ctx, &t.base).await;
    swap(&mut env, &t, true, bought / 10).await;
    let mut paid: u64 = 0;
    for step in ["after a partial sell-back", "after a burn"] {
        if step == "after a burn" {
            let left = token_balance(&mut env.ctx, &t.base).await;
            burn(&mut env, &t, left / 2).await;
        }
        let held = circulating(&mut env, &vault).await;
        assert_eq!(held, token_balance(&mut env.ctx, &t.base).await);
        let before = load_market(&mut env.ctx, &env.market).await;
        let exit_before = exit_value(&before, &vault, held);
        let asks_before = vault_asks(&mut env, &vault).await;

        assert!(
            sweep_all(&mut env, &lock, &accounts).await >= 1,
            "{step}: nothing swept"
        );

        let after = load_market(&mut env.ctx, &env.market).await;
        assert_exit_kept(exit_before, exit_value(&after, &vault, held), step);
        assert_eq!(
            vault_asks(&mut env, &vault).await,
            asks_before,
            "{step}: asks touched"
        );
        // The bids left cover the circulating supply and no more (to the atom).
        let bid_base: u64 = vault_orders(&after, &vault)
            .iter()
            .filter(|o| o.0)
            .map(|o| o.1)
            .sum();
        assert_eq!(
            bid_base, held,
            "{step}: bids should cover exactly what circulates"
        );
        let to_creator = token_balance(&mut env.ctx, &accounts.creator_quote).await;
        let to_fee = token_balance(&mut env.ctx, &accounts.fee_quote).await;
        assert!(
            to_fee == to_creator || to_fee == to_creator + 1,
            "{step}: split"
        );
        assert!(to_creator + to_fee > paid, "{step}: nothing paid");
        paid = to_creator + to_fee;
        let (_, free_quote) = after.get_trader_balance(&vault);
        assert_eq!(free_quote.as_u64(), 0);
        assert_eq!(token_balance(&mut env.ctx, &accounts.vault_quote).await, 0);
        println!("{step}: swept {paid} in total with {held} base circulating");
    }

    // The holder sells the rest into the lock: at least the old exit value.
    let held = token_balance(&mut env.ctx, &t.base).await;
    let exit = exit_value(&load_market(&mut env.ctx, &env.market).await, &vault, held);
    let quote_before = token_balance(&mut env.ctx, &t.quote).await;
    swap(&mut env, &t, true, held).await;
    assert_eq!(token_balance(&mut env.ctx, &t.base).await, 0);
    let raised = token_balance(&mut env.ctx, &t.quote).await - quote_before;
    assert!(
        raised + 10 >= exit,
        "holder raised {raised}, expected {exit}"
    );
}

/// A full round trip leaves nothing circulating: every bid is surplus and
/// the whole spread is paid out.
#[tokio::test]
async fn sweep_after_a_round_trip_pays_the_spread() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(10, 1_000_000)).await;
    let accounts = sweep_accounts(&mut env, &vault).await;
    revoke_mint_authority(&mut env).await;
    place_all(&mut env, &lock).await;
    let t = trader(&mut env, 10_000_000).await;
    swap(&mut env, &t, false, 5_000_000).await;
    let bought = token_balance(&mut env.ctx, &t.base).await;
    swap(&mut env, &t, true, bought).await;
    let lost = 10_000_000 - token_balance(&mut env.ctx, &t.quote).await;
    assert_eq!(circulating(&mut env, &vault).await, 0);

    sweep_all(&mut env, &lock, &accounts).await;
    let paid = token_balance(&mut env.ctx, &accounts.creator_quote).await
        + token_balance(&mut env.ctx, &accounts.fee_quote).await;
    // The trader's round-trip cost (the 1% spread) is what was swept.
    assert!(
        paid <= lost && lost - paid < 50,
        "paid {paid}, trader lost {lost}"
    );
    let market = load_market(&mut env.ctx, &env.market).await;
    assert!(
        vault_orders(&market, &vault).iter().all(|o| !o.0),
        "bids left"
    );
}

/// More excess bids than one call cancels: it takes several calls. The
/// buyer clears the ladder and burns everything, so all 60 floor bids are
/// beyond any supply that could sell into them.
#[tokio::test]
async fn sweep_works_through_many_bids() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(60, 100_000)).await;
    let accounts = sweep_accounts(&mut env, &vault).await;
    revoke_mint_authority(&mut env).await;
    place_all(&mut env, &lock).await;
    let t = trader(&mut env, 1_000_000_000).await;
    swap(&mut env, &t, false, 100_000_000).await;
    let bought = token_balance(&mut env.ctx, &t.base).await;
    assert_eq!(bought, 6_000_000, "should clear the ladder");
    burn(&mut env, &t, bought).await;
    assert_eq!(circulating(&mut env, &vault).await, 0);
    assert_eq!(sweep_all(&mut env, &lock, &accounts).await, 3);
    let market = load_market(&mut env.ctx, &env.market).await;
    assert!(vault_orders(&market, &vault).iter().all(|o| !o.0));
}

/// Refusals: not sealed, payouts to the wrong owners, a vault account the
/// vault doesn't own.
#[tokio::test]
async fn sweep_refuses_bad_accounts() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(5, 1_000_000)).await;
    let good = sweep_accounts(&mut env, &vault).await;
    let err = sweep(&mut env, &lock, &good).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidStatus as u32);
    place_all(&mut env, &lock).await;

    let stranger = Keypair::new().pubkey();
    let theirs = create_token_account(&mut env.ctx, &env.quote_mint, &stranger).await;
    for (bad, expected) in [
        (
            SweepAccounts {
                creator_quote: theirs,
                ..good
            },
            LockError::InvalidRecipient,
        ),
        (
            SweepAccounts {
                fee_quote: theirs,
                ..good
            },
            LockError::InvalidRecipient,
        ),
        (
            SweepAccounts {
                vault_quote: theirs,
                ..good
            },
            LockError::InvalidTokenAccount,
        ),
    ] {
        let err = sweep(&mut env, &lock, &bad).await.unwrap_err();
        assert_eq!(custom_error(err), expected as u32);
    }

    // Only the creator (or the fee wallet) may sweep.
    let outsider = Keypair::new();
    let err = sweep_as(&mut env, &lock, &good, &outsider)
        .await
        .unwrap_err();
    assert_eq!(custom_error(err), LockError::NotSweeper as u32);
}

/// While the base mint can still mint, nothing is surplus: future supply
/// could sell into the floor. Once the authority is revoked, sweeps work.
#[tokio::test]
async fn sweep_waits_for_the_mint_authority_to_go() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(10, 1_000_000)).await;
    let accounts = sweep_accounts(&mut env, &vault).await;
    place_all(&mut env, &lock).await;
    let t = trader(&mut env, 10_000_000).await;
    swap(&mut env, &t, false, 5_000_000).await;
    let bought = token_balance(&mut env.ctx, &t.base).await;
    swap(&mut env, &t, true, bought).await;

    let err = sweep(&mut env, &lock, &accounts).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::MintAuthorityLive as u32);

    revoke_mint_authority(&mut env).await;
    assert!(sweep_all(&mut env, &lock, &accounts).await >= 1);
    assert!(token_balance(&mut env.ctx, &accounts.creator_quote).await > 0);
}

/// A ladder with bid levels: the quote the creator locked as a floor is
/// never surplus. With nothing circulating, a sweep finds nothing; after
/// heavy two-way trading it pays out only what trading added, and the lock
/// still holds at least the quote it was funded with.
#[tokio::test]
async fn sweep_keeps_the_creators_floor() {
    let mut env = setup().await;
    let mut levels = asks(5, 1_000_000);
    levels.extend(bids(5, 1_000_000));
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, levels).await;
    let accounts = sweep_accounts(&mut env, &vault).await;
    revoke_mint_authority(&mut env).await;
    place_all(&mut env, &lock).await;
    let reserve = header(&mut env.ctx, &lock).await.quote_locked;
    assert!(reserve > 0);

    // Nothing circulates, so no holder needs any bid: only the reserve
    // keeps them, and all of it is kept.
    assert_eq!(circulating(&mut env, &vault).await, 0);
    let err = sweep(&mut env, &lock, &accounts).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::NothingToSweep as u32);

    // Round trips through the asks add spread on top of the floor.
    let t = trader(&mut env, 100_000_000).await;
    for _ in 0..5 {
        swap(&mut env, &t, false, 4_000_000).await;
        let bought = token_balance(&mut env.ctx, &t.base).await;
        swap(&mut env, &t, true, bought).await;
    }
    let before = lock_quote(&load_market(&mut env.ctx, &env.market).await, &vault);
    assert!(before > reserve, "trading added nothing");
    sweep_all(&mut env, &lock, &accounts).await;
    let after = lock_quote(&load_market(&mut env.ctx, &env.market).await, &vault);
    let paid = token_balance(&mut env.ctx, &accounts.creator_quote).await
        + token_balance(&mut env.ctx, &accounts.fee_quote).await;
    assert!(after >= reserve, "floor taken: {after} < {reserve}");
    assert!(
        paid > 0 && before - after == paid,
        "paid {paid}, lock {before} -> {after}"
    );
    assert!(
        after - reserve < 1_000_000,
        "left {} beyond the reserve",
        after - reserve
    );
    println!("floor kept: reserve {reserve}, lock {before} -> {after}, paid {paid}");
}

/// Random asks ladders, random buys, sells and burns by several holders (one
/// stands in for the fee wallet's 1%), and sweeps at random moments. Every
/// sweep must leave the circulating supply's exit value unchanged (or a hair
/// better) and asks untouched; at the end holders sell out for at least what
/// the lock's bids were worth to them.
#[tokio::test]
async fn fuzz_sweeps_never_reduce_what_holders_can_exit_for() {
    let mut rng = Rng(0x5EED_5EED_1234_5678);
    let mut total_swept: u64 = 0;
    for round in 0..rounds(10) {
        let mut env = setup().await;
        let n = rng.range(3, 40) as u16;
        let mut levels: Vec<LevelParams> = (0..n)
            .map(|i| LevelParams {
                base_atoms: rng.range(10_000, 2_000_000),
                price_mantissa: 1_000 + 37 * i as u32 + rng.range(0, 30) as u32,
                price_exponent: -3,
                is_bid: false,
            })
            .collect();
        // Sometimes a creator's floor of bids below the asks too.
        if rng.chance(40) {
            for i in 0..rng.range(1, 10) as u32 {
                levels.push(LevelParams {
                    base_atoms: rng.range(10_000, 2_000_000),
                    price_mantissa: 900 - 41 * i - rng.range(0, 30) as u32,
                    price_exponent: -3,
                    is_bid: true,
                });
            }
        }
        let (lock, vault, _, _) = create_and_fund(&mut env, round, levels).await;
        let reserve = header(&mut env.ctx, &lock).await.quote_locked;
        let accounts = sweep_accounts(&mut env, &vault).await;
        place_all(&mut env, &lock).await;

        // A holder outside the lock from the start, like the fee wallet.
        let fee_holder = trader(&mut env, 0).await;
        let share = rng.range(0, 500_000);
        if share > 0 {
            let creator = env.creator.pubkey();
            let ix = mint_to_ix(
                &env.base_program,
                &env.base_mint,
                &fee_holder.base,
                &creator,
                share,
            );
            send(&mut env.ctx, &[ix], &[]).await.unwrap();
        }
        // Sweeps need a fixed supply: no more minting from here.
        revoke_mint_authority(&mut env).await;
        let mut holders = vec![fee_holder];
        for _ in 0..3 {
            holders.push(trader(&mut env, 1_000_000_000).await);
        }

        for _ in 0..rng.range(5, 25) {
            let who = rng.range(1, 3) as usize;
            let base = token_balance(&mut env.ctx, &holders[who].base).await;
            if base > 0 && rng.chance(15) {
                // Supply that leaves for good (lost keys, burns).
                let amount = rng.range(1, base);
                burn(&mut env, &holders[who], amount).await;
            } else if base > 0 && rng.chance(45) {
                let amount = rng.range(1, base);
                swap(&mut env, &holders[who], true, amount).await;
            } else {
                let amount = rng.range(10_000, 5_000_000);
                swap(&mut env, &holders[who], false, amount).await;
            }
            if rng.chance(35) {
                let held = circulating(&mut env, &vault).await;
                let before = load_market(&mut env.ctx, &env.market).await;
                let exit_before = exit_value(&before, &vault, held);
                let asks_before = vault_asks(&mut env, &vault).await;
                sweep_all(&mut env, &lock, &accounts).await;
                let after = load_market(&mut env.ctx, &env.market).await;
                assert_exit_kept(
                    exit_before,
                    exit_value(&after, &vault, held),
                    &format!("round {round}, {held} circulating"),
                );
                assert_eq!(
                    vault_asks(&mut env, &vault).await,
                    asks_before,
                    "round {round}: asks"
                );
                // The creator's floor stays, unless trading already spent it
                // (then a sweep takes nothing from it).
                let quote_before = lock_quote(&before, &vault);
                let quote_after = lock_quote(&after, &vault);
                assert!(
                    quote_after >= reserve.min(quote_before),
                    "round {round}: lock quote {quote_before} -> {quote_after}, reserve {reserve}"
                );
            }
        }

        // Everyone sells everything into the book. The lock's bids may not
        // cover all of it (the fee holder's share was never paid for), but
        // holders must raise at least what the lock's bids were worth to them.
        let pre_exit_market = load_market(&mut env.ctx, &env.market).await;
        let held = circulating(&mut env, &vault).await;
        let lock_exit = exit_value(&pre_exit_market, &vault, held);
        let mut raised: u64 = 0;
        for h in &holders {
            let base = token_balance(&mut env.ctx, &h.base).await;
            if base > 0 {
                let q = token_balance(&mut env.ctx, &h.quote).await;
                swap(&mut env, h, true, base).await;
                raised += token_balance(&mut env.ctx, &h.quote).await - q;
            }
        }
        assert!(
            raised + 10 * holders.len() as u64 >= lock_exit,
            "round {round}: holders raised {raised}, lock exit {lock_exit}"
        );
        sweep_all(&mut env, &lock, &accounts).await;
        total_swept += token_balance(&mut env.ctx, &accounts.creator_quote).await
            + token_balance(&mut env.ctx, &accounts.fee_quote).await;
    }
    println!("sweep fuzz: {total_swept} quote atoms swept in total");
}

/// Sweeping a Token-2022 quote (PYUSD-like, and one with a transfer fee):
/// payouts go through `transfer_checked`, and with a fee each side receives
/// its half net of it.
#[tokio::test]
async fn sweep_token_2022_quote() {
    for quote in [
        pyusd_like(),
        T22 {
            transfer_fee_bps: Some(100),
            ..T22::default()
        },
    ] {
        let mut env = setup_with(MintKind::Classic, MintKind::Token2022(quote)).await;
        let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(10, 1_000_000)).await;
        let accounts = sweep_accounts(&mut env, &vault).await;
        revoke_mint_authority(&mut env).await;
        place_all(&mut env, &lock).await;
        let t = trader(&mut env, 10_000_000).await;
        swap(&mut env, &t, false, 5_000_000).await;
        let bought = token_balance(&mut env.ctx, &t.base).await;
        burn(&mut env, &t, bought).await;
        assert!(sweep_all(&mut env, &lock, &accounts).await >= 1);
        let to_creator = token_balance(&mut env.ctx, &accounts.creator_quote).await;
        let to_fee = token_balance(&mut env.ctx, &accounts.fee_quote).await;
        assert!(to_creator > 0 && to_fee > 0);
        assert!(
            to_creator.abs_diff(to_fee) <= 1 + to_fee / 50,
            "{to_creator} vs {to_fee}"
        );
        assert_eq!(token_balance(&mut env.ctx, &accounts.vault_quote).await, 0);
    }
}

// ---- Global orders --------------------------------------------------------

/// `place_all`, passing Manifest's global accounts for `globals`
/// (`(mint, token program)` per side).
async fn place_all_with(env: &mut Env, lock: &Pubkey, globals: &[(Pubkey, Pubkey)]) {
    use manifest_lock::instruction::place_levels_instruction_with_globals;
    for _ in 0..200 {
        let h = header(&mut env.ctx, lock).await;
        if h.status == status::SEALED {
            return;
        }
        let count = (h.num_levels - h.levels_placed).min(25) as u8;
        // Placing into global orders costs more than the default 200k CU:
        // clients raise the limit (any value up to 1.4M) or place fewer.
        send(
            &mut env.ctx,
            &[
                solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                    1_400_000,
                ),
                place_levels_instruction_with_globals(
                    lock,
                    &env.market,
                    &env.creator.pubkey(),
                    count,
                    globals,
                ),
            ],
            &[&env.creator],
        )
        .await
        .unwrap();
    }
    panic!("lock never sealed");
}

/// Rests a Manifest global order for `who` (a bid is backed by the quote
/// mint's global, an ask by the base mint's). With `backed` false the
/// backing is withdrawn right after, leaving the order on the book unbacked.
#[allow(clippy::too_many_arguments)]
async fn rest_global_order(
    env: &mut Env,
    who: &Keypair,
    is_bid: bool,
    base_atoms: u64,
    mantissa: u32,
    exponent: i8,
    backed: bool,
) {
    let keep = if backed { 100 } else { 0 };
    let placed =
        rest_global_orders(env, who, is_bid, &[(base_atoms, mantissa, exponent)], keep).await;
    assert!(placed, "global order refused");
}

/// Several global orders on one side for one maker, sharing one global
/// balance. Asks are backed by exactly their base; then all but `keep_pct`
/// percent of the backing is withdrawn (100 keeps it all, 0 none). Global
/// orders are post-only: false if Manifest refused them for crossing.
async fn rest_global_orders(
    env: &mut Env,
    who: &Keypair,
    is_bid: bool,
    orders: &[(u64, u32, i8)],
    keep_pct: u64,
) -> bool {
    use manifest::program::{
        batch_update::PlaceOrderParams, batch_update_instruction, claim_seat_instruction,
        create_global_instruction, global_add_trader_instruction, global_deposit_instruction,
        global_withdraw_instruction,
    };
    use manifest::state::OrderType;
    use manifest::validation::get_global_address;
    let trader = who.pubkey();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &trader,
            1_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();
    let (mint, program) = if is_bid {
        (env.quote_mint, env.quote_program)
    } else {
        (env.base_mint, env.base_program)
    };
    let (global, _) = get_global_address(&mint);
    if env
        .ctx
        .banks_client
        .get_account(global)
        .await
        .unwrap()
        .is_none()
    {
        send(
            &mut env.ctx,
            &[create_global_instruction(&mint, &payer, &program)],
            &[],
        )
        .await
        .unwrap();
    }
    let token = create_token_account(&mut env.ctx, &mint, &trader).await;
    let amount: u64 = if is_bid {
        orders
            .iter()
            .map(|&(base, m, e)| {
                QuoteAtomsPerBaseAtom::try_from_mantissa_and_exponent(m, e)
                    .unwrap()
                    .checked_quote_for_base(manifest::quantities::BaseAtoms::new(base), true)
                    .unwrap()
                    .as_u64()
            })
            .sum()
    } else {
        orders.iter().map(|o| o.0).sum()
    };
    let (base_opt, base_program_opt, quote_opt, quote_program_opt) = if is_bid {
        (None, None, Some(mint), Some(program))
    } else {
        (Some(mint), Some(program), None, None)
    };
    let ixs = vec![
        mint_to_ix(&program, &mint, &token, &env.creator.pubkey(), amount),
        global_add_trader_instruction(&global, &trader),
        global_deposit_instruction(&mint, &trader, &token, &program, amount),
        claim_seat_instruction(&env.market, &trader),
        batch_update_instruction(
            &env.market,
            &trader,
            None,
            vec![],
            orders
                .iter()
                .map(|&(base, m, e)| {
                    PlaceOrderParams::new(base, m, e, is_bid, OrderType::Global, 0)
                })
                .collect(),
            base_opt,
            base_program_opt,
            quote_opt,
            quote_program_opt,
        ),
    ];
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx =
        Transaction::new_signed_with_payer(&ixs, Some(&trader), &[who, &env.creator], blockhash);
    if env.ctx.banks_client.process_transaction(tx).await.is_err() {
        return false;
    }
    let withdraw = amount - amount * keep_pct / 100;
    if withdraw > 0 {
        send(
            &mut env.ctx,
            &[global_withdraw_instruction(
                &mint, &trader, &token, &program, withdraw,
            )],
            &[who],
        )
        .await
        .unwrap();
    }
    true
}

/// Orders on the market that aren't the vault's: (is_bid, base atoms).
fn other_orders(market: &MarketValue, vault: &Pubkey) -> Vec<(bool, u64)> {
    let index = market.get_trader_index(vault);
    let mut out = vec![];
    for (is_bid, side) in [(true, market.get_bids()), (false, market.get_asks())] {
        for (_, order) in side.iter::<RestingOrder>() {
            if order.get_trader_index() != index {
                out.push((is_bid, order.get_num_base_atoms().as_u64()));
            }
        }
    }
    out
}

/// Review M2, the launch case: before the ladder goes up, someone rests a
/// global bid (backed by the quote's global) at or above the first ask.
/// Without the global accounts every placement fails with Manifest's
/// MissingGlobal; with them the asks sell into it like any resting bid, and
/// the proceeds become the floor.
#[tokio::test]
async fn global_bid_crossing_the_first_ask_is_traded() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, asks(10, 1_000_000)).await;
    let bot = Keypair::new();
    rest_global_order(&mut env, &bot, true, 3_000_000, 120, -2, true).await;

    let without = send(
        &mut env.ctx,
        &[place_levels_instruction(
            &lock,
            &env.market,
            &env.creator.pubkey(),
            10,
        )],
        &[&env.creator],
    )
    .await;
    assert!(
        without.is_err(),
        "placement crossed a global without its accounts"
    );

    let quote = (env.quote_mint, env.quote_program);
    place_all_with(&mut env, &lock, &[quote]).await;

    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, free_quote) = market.get_trader_balance(&vault);
    assert!(
        free_quote.as_u64() < 1_000,
        "quote left idle in the seat: {}",
        free_quote.as_u64()
    );
    assert_eq!(free_base.as_u64(), 0);
    assert!(
        vault_orders(&market, &vault).iter().any(|o| o.0),
        "no floor bid for the filled levels"
    );
    assert!(
        other_orders(&market, &vault).is_empty(),
        "the global bid should be filled"
    );
}

/// The cheap version of the same block: the global bid's backing is
/// withdrawn, so it stays on the book unbacked. With the global accounts
/// Manifest removes it, nothing trades, and the ladder seals untouched.
#[tokio::test]
async fn unbacked_global_bid_cannot_block_placement() {
    let mut env = setup().await;
    let levels = asks(10, 1_000_000);
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, levels.clone()).await;
    let bot = Keypair::new();
    rest_global_order(&mut env, &bot, true, 3_000_000, 120, -2, false).await;

    let quote = (env.quote_mint, env.quote_program);
    place_all_with(&mut env, &lock, &[quote]).await;

    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, free_quote) = market.get_trader_balance(&vault);
    assert_eq!((free_base.as_u64(), free_quote.as_u64()), (0, 0));
    let orders = vault_orders(&market, &vault);
    assert_eq!(orders.len(), levels.len());
    assert!(orders.iter().all(|o| !o.0 && o.1 == 1_000_000));
    assert!(
        other_orders(&market, &vault).is_empty(),
        "unbacked bid left"
    );
}

/// A general lock with bid levels, and a global ask (backed by the base's
/// global) below them: the bid buys from it and offers the tokens back.
/// Both sides' globals are passed, as a client does when both exist.
#[tokio::test]
async fn bid_crossing_a_global_ask_offers_the_tokens_back() {
    let mut env = setup().await;
    let (lock, vault, _, _) = create_and_fund(&mut env, 1, bids(4, 1_000_000)).await;
    let seller = Keypair::new();
    rest_global_order(&mut env, &seller, false, 2_500_000, 50, -2, true).await;

    let both = [
        (env.base_mint, env.base_program),
        (env.quote_mint, env.quote_program),
    ];
    place_all_with(&mut env, &lock, &both).await;

    let market = load_market(&mut env.ctx, &env.market).await;
    let (free_base, free_quote) = market.get_trader_balance(&vault);
    assert_eq!(free_base.as_u64(), 0, "bought tokens left idle");
    assert!(
        free_quote.as_u64() < 1_000,
        "quote left idle in the seat: {}",
        free_quote.as_u64()
    );
    assert!(
        vault_orders(&market, &vault).iter().any(|o| !o.0),
        "bought tokens not offered back"
    );
}

/// Puts `amount` of `mint` in `who`'s balance in that mint's Manifest
/// global (created if needed): no market seat, no orders.
async fn global_deposit(env: &mut Env, who: &Keypair, mint: Pubkey, program: Pubkey, amount: u64) {
    use manifest::program::{
        create_global_instruction, global_add_trader_instruction, global_deposit_instruction,
    };
    use manifest::validation::get_global_address;
    let trader = who.pubkey();
    let payer = env.ctx.payer.pubkey();
    send(
        &mut env.ctx,
        &[solana_system_interface::instruction::transfer(
            &payer,
            &trader,
            1_000_000_000,
        )],
        &[],
    )
    .await
    .unwrap();
    let (global, _) = get_global_address(&mint);
    if env
        .ctx
        .banks_client
        .get_account(global)
        .await
        .unwrap()
        .is_none()
    {
        send(
            &mut env.ctx,
            &[create_global_instruction(&mint, &payer, &program)],
            &[],
        )
        .await
        .unwrap();
    }
    let token = create_token_account(&mut env.ctx, &mint, &trader).await;
    let ixs = vec![
        mint_to_ix(&program, &mint, &token, &env.creator.pubkey(), amount),
        global_add_trader_instruction(&global, &trader),
        global_deposit_instruction(&mint, &trader, &token, &program, amount),
    ];
    let blockhash = env.ctx.banks_client.get_latest_blockhash().await.unwrap();
    let tx =
        Transaction::new_signed_with_payer(&ixs, Some(&trader), &[who, &env.creator], blockhash);
    env.ctx.banks_client.process_transaction(tx).await.unwrap();
}

/// External audit, Dec 2026 (bid sized from the wrong global). A lock with
/// two bids: the first buys 1_000_000 at 0.90 (a 900_000 quote budget), the
/// second 20_000_000 at 0.85 (17_000_000). Below them a maker rests a global
/// ask for 10_000_000 at 0.09, which costs exactly the first bid's budget,
/// and withdraws its base backing; the same maker keeps 10_000_000 quote
/// atoms in the quote global. Returns (lock, vault, first bid's budget,
/// quote funded).
async fn audit_global_swap_setup(env: &mut Env) -> (Pubkey, Pubkey, u64, u64) {
    let levels = vec![
        LevelParams {
            base_atoms: 1_000_000,
            price_mantissa: 90,
            price_exponent: -2,
            is_bid: true,
        },
        LevelParams {
            base_atoms: 20_000_000,
            price_mantissa: 85,
            price_exponent: -2,
            is_bid: true,
        },
    ];
    let funded = quote_needed(&levels);
    let (lock, vault, _, _) = create_and_fund(env, 1, levels).await;
    let maker = Keypair::new();
    rest_global_order(env, &maker, false, 10_000_000, 9, -2, false).await;
    let (quote_mint, quote_program) = (env.quote_mint, env.quote_program);
    global_deposit(env, &maker, quote_mint, quote_program, 10_000_000).await;
    (lock, vault, 900_000, funded)
}

/// One `PlaceLevels` of `count` with both sides' global groups, after
/// `mutate` has had a go at the instruction's accounts.
async fn place_with_both_globals(
    env: &mut Env,
    lock: &Pubkey,
    count: u8,
    mutate: impl FnOnce(&mut Vec<AccountMeta>),
) -> Result<(), BanksClientError> {
    use manifest_lock::instruction::place_levels_instruction_with_globals;
    let both = [
        (env.base_mint, env.base_program),
        (env.quote_mint, env.quote_program),
    ];
    let mut ix = place_levels_instruction_with_globals(
        lock,
        &env.market,
        &env.creator.pubkey(),
        count,
        &both,
    );
    mutate(&mut ix.accounts);
    send(
        &mut env.ctx,
        &[
            solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                1_400_000,
            ),
            ix,
        ],
        &[&env.creator],
    )
    .await
}

/// Trailing account positions: 6 fixed accounts, then per group mint,
/// global, global vault, market vault, token program.
const BASE_GROUP: usize = 6;
const QUOTE_GROUP: usize = 11;

/// Quote atoms the vault's resting bids hold.
fn vault_bid_quote(market: &MarketValue, vault: &Pubkey) -> u64 {
    vault_orders(market, vault)
        .iter()
        .filter(|o| o.0)
        .map(|o| {
            o.2.checked_quote_for_base(manifest::quantities::BaseAtoms::new(o.1), true)
                .unwrap()
                .as_u64()
        })
        .sum()
}

/// The audit's attack: the base and quote globals swapped between their
/// groups. Every account the CPI needs is still there, so only the lock's
/// own check can catch it; nothing may change.
#[tokio::test]
async fn swapped_globals_cannot_oversize_a_bid() {
    let mut env = setup().await;
    let (lock, vault, budget, funded) = audit_global_swap_setup(&mut env).await;

    let result = place_with_both_globals(&mut env, &lock, 1, |a| {
        a.swap(BASE_GROUP + 1, QUOTE_GROUP + 1)
    })
    .await;
    let market = load_market(&mut env.ctx, &env.market).await;
    let locked = vault_bid_quote(&market, &vault);
    let h = header(&mut env.ctx, &lock).await;
    assert!(
        result.is_err(),
        "swapped globals accepted: the first bid (budget {budget}) locked {locked} quote atoms; \
         levels placed {}",
        h.levels_placed
    );
    assert_eq!(
        custom_error(result.unwrap_err()),
        LockError::InvalidGlobalAccounts as u32
    );
    assert_eq!(h.levels_placed, 0);
    assert!(vault_orders(&market, &vault).is_empty());
    assert_eq!(market.get_trader_balance(&vault).1.as_u64(), funded);
}

/// The same book with the right accounts: Manifest removes the unbacked ask
/// and the first bid rests at exactly its budget, leaving the second bid's
/// quote alone.
#[tokio::test]
async fn unbacked_global_ask_leaves_a_bid_at_its_budget() {
    let mut env = setup().await;
    let (lock, vault, budget, funded) = audit_global_swap_setup(&mut env).await;

    place_with_both_globals(&mut env, &lock, 1, |_| {})
        .await
        .unwrap();
    let market = load_market(&mut env.ctx, &env.market).await;
    assert_eq!(header(&mut env.ctx, &lock).await.levels_placed, 1);
    assert_eq!(
        vault_orders(&market, &vault)
            .iter()
            .map(|o| (o.0, o.1))
            .collect::<Vec<_>>(),
        vec![(true, 1_000_000)]
    );
    assert_eq!(vault_bid_quote(&market, &vault), budget);
    assert_eq!(
        market.get_trader_balance(&vault).1.as_u64(),
        funded - budget
    );
    assert!(
        other_orders(&market, &vault).iter().all(|o| o.0),
        "the unbacked ask is still on the book"
    );
}

/// Trailing accounts must be whole groups for the market's own mints.
#[tokio::test]
async fn bad_global_accounts_are_refused() {
    use manifest_lock::instruction::place_levels_instruction_with_globals;
    let mut env = setup().await;
    let (lock, _, _, _) = create_and_fund(&mut env, 1, asks(4, 1_000_000)).await;
    let other_mint = Pubkey::new_unique();
    let quote = (env.quote_mint, env.quote_program);
    let cases: Vec<Vec<(Pubkey, Pubkey)>> =
        vec![vec![(other_mint, env.quote_program)], vec![quote, quote]];
    for globals in cases {
        let err = send(
            &mut env.ctx,
            &[place_levels_instruction_with_globals(
                &lock,
                &env.market,
                &env.creator.pubkey(),
                4,
                &globals,
            )],
            &[&env.creator],
        )
        .await
        .unwrap_err();
        assert_eq!(custom_error(err), LockError::InvalidGlobalAccounts as u32);
    }
    // A partial group.
    let mut ix = place_levels_instruction_with_globals(
        &lock,
        &env.market,
        &env.creator.pubkey(),
        4,
        &[quote],
    );
    ix.accounts.pop();
    let err = send(&mut env.ctx, &[ix], &[&env.creator])
        .await
        .unwrap_err();
    assert_eq!(custom_error(err), LockError::InvalidGlobalAccounts as u32);

    // Whole groups for the right mints, but not the accounts Manifest derives
    // for them. In the swaps every account the CPI needs is still there, so
    // only the lock's own check can catch them.
    type Mutation = Box<dyn FnOnce(&mut Vec<AccountMeta>)>;
    let replace = |at: usize, key: Pubkey| -> Mutation { Box::new(move |a| a[at].pubkey = key) };
    let swap =
        |at: usize| -> Mutation { Box::new(move |a| a.swap(BASE_GROUP + at, QUOTE_GROUP + at)) };
    let cases: Vec<(&str, Mutation)> = vec![
        ("globals swapped", swap(1)),
        ("global vaults swapped", swap(2)),
        ("market vaults swapped", swap(3)),
        ("base global", replace(BASE_GROUP + 1, Pubkey::new_unique())),
        (
            "base global vault",
            replace(BASE_GROUP + 2, Pubkey::new_unique()),
        ),
        (
            "base market vault",
            replace(BASE_GROUP + 3, Pubkey::new_unique()),
        ),
        (
            "quote global",
            replace(QUOTE_GROUP + 1, Pubkey::new_unique()),
        ),
        (
            "quote global vault",
            replace(QUOTE_GROUP + 2, Pubkey::new_unique()),
        ),
        (
            "quote market vault",
            replace(QUOTE_GROUP + 3, Pubkey::new_unique()),
        ),
        ("base token program", replace(BASE_GROUP + 4, t22::ID)),
        (
            "quote token program",
            replace(QUOTE_GROUP + 4, solana_system_interface::program::ID),
        ),
    ];
    for (what, mutate) in cases {
        let err = place_with_both_globals(&mut env, &lock, 4, mutate)
            .await
            .unwrap_err();
        assert_eq!(
            custom_error(err),
            LockError::InvalidGlobalAccounts as u32,
            "{what}"
        );
    }
    assert_eq!(header(&mut env.ctx, &lock).await.levels_placed, 0);
}

/// The right groups in every shape a client may send still work: one side
/// or both, in either order, a global that was never created, and Token-2022
/// mints (whose groups name Token-2022).
#[tokio::test]
async fn canonical_global_groups_in_any_shape_are_accepted() {
    // A backed global ask below the bids, so the base group is what lets
    // them trade with it; the quote global was never created.
    for quote_first in [false, true] {
        let mut env = setup().await;
        let (lock, vault, _, _) = create_and_fund(&mut env, 1, bids(4, 1_000_000)).await;
        let seller = Keypair::new();
        rest_global_order(&mut env, &seller, false, 2_500_000, 50, -2, true).await;
        let base = (env.base_mint, env.base_program);
        let quote = (env.quote_mint, env.quote_program);
        let globals = if quote_first {
            vec![quote, base]
        } else {
            vec![base]
        };
        place_all_with(&mut env, &lock, &globals).await;
        let market = load_market(&mut env.ctx, &env.market).await;
        assert_eq!(market.get_trader_balance(&vault).0.as_u64(), 0);
        assert!(
            vault_orders(&market, &vault).iter().any(|o| !o.0),
            "bought tokens not offered back"
        );
    }

    // Token-2022 base and quote, neither global created.
    let mut env = setup_with(
        MintKind::Token2022(T22::default()),
        MintKind::Token2022(T22::default()),
    )
    .await;
    let mut levels = asks(10, SUPPLY / 100);
    levels.extend(bids(5, 1_000_000));
    let (lock, _, _, _) = create_and_fund(&mut env, 1, levels).await;
    let both = [
        (env.base_mint, env.base_program),
        (env.quote_mint, env.quote_program),
    ];
    assert_eq!(env.quote_program, t22::ID);
    place_all_with(&mut env, &lock, &both).await;
    assert_eq!(header(&mut env.ctx, &lock).await.status, status::SEALED);
}

// ---- Wrapped SOL base ---------------------------------------------------------

/// `setup`, but the market's base mint is wrapped SOL. The native mint
/// reports `supply = 0` and has no mint authority, on mainnet as here.
async fn setup_sol_base() -> Env {
    let mut program = ProgramTest::new("manifest_lock", manifest_lock::ID, None);
    program.add_program("manifest", manifest::ID, None);
    // Mint layout: authority tag 0, supply 0, decimals 9, initialized, no
    // freeze authority.
    let mut mint_data = vec![0u8; spl_token::state::Mint::LEN];
    mint_data[44] = 9;
    mint_data[45] = 1;
    program.add_account(
        spl_token::native_mint::ID,
        solana_account::Account {
            lamports: 1_000_000_000,
            data: mint_data,
            owner: spl_token::ID,
            executable: false,
            rent_epoch: 0,
        },
    );
    let mut ctx = program.start_with_context().await;

    let base_mint = spl_token::native_mint::ID;
    let quote_mint = create_mint(&mut ctx, QUOTE_DECIMALS).await;
    let market = Keypair::new();
    let payer = ctx.payer.pubkey();
    let ixs =
        create_market_instructions(&market.pubkey(), &base_mint, &quote_mint, &payer).unwrap();
    send(&mut ctx, &ixs, &[&market]).await.unwrap();
    send(&mut ctx, &[expand_ix(&market.pubkey(), &payer, 64)], &[])
        .await
        .unwrap();
    let creator = ctx.payer.insecure_clone();
    Env {
        ctx,
        base_mint,
        quote_mint,
        base_program: spl_token::ID,
        quote_program: spl_token::ID,
        market: market.pubkey(),
        creator,
    }
}

/// Wrapped SOL's mint reports a supply of 0 with no mint authority, so a
/// sweep would count nothing as circulating and pay out every floor bid
/// while buyers still held the SOL to sell into them. (Before the fix, a
/// buyer's 1,999,999 quote atoms of floor were swept in full and their exit
/// through the lock went from 1,980,475 to 0.) Its supply is unbounded
/// (anyone can wrap more), so it counts as a live mint authority: such a lock
/// locks, seals and trades, is flagged at funding, and is never swept.
#[tokio::test]
async fn wrapped_sol_base_locks_but_never_sweeps() {
    let mut env = setup_sol_base().await;
    let levels = asks(3, 1_000_000);
    let (lock, vault) = create_ready(&mut env, 1, &levels).await;
    let creator = env.creator.pubkey();
    let vault_base = create_token_account(&mut env.ctx, &env.base_mint, &vault).await;
    let vault_quote = create_token_account(&mut env.ctx, &env.quote_mint, &vault).await;
    // Wrap the ladder's SOL into the vault's base account, then fund.
    send(
        &mut env.ctx,
        &[
            solana_system_interface::instruction::transfer(&creator, &vault_base, 3_000_000),
            spl_token::instruction::sync_native(&spl_token::ID, &vault_base).unwrap(),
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
    .unwrap();
    let h = header(&mut env.ctx, &lock).await;
    assert_eq!(h.base_locked, 3_000_000);
    assert_ne!(
        h.flags & flags::MINT_AUTHORITY_LIVE,
        0,
        "SOL base not flagged"
    );
    place_all(&mut env, &lock).await;

    // Someone buys, so the floor holds their exit; the sweep must refuse.
    let buyer = trader(&mut env, 2_000_000).await;
    swap(&mut env, &buyer, false, 2_000_000).await;
    let a = sweep_accounts(&mut env, &vault).await;
    let err = sweep(&mut env, &lock, &a).await.unwrap_err();
    assert_eq!(custom_error(err), LockError::MintAuthorityLive as u32);
}
