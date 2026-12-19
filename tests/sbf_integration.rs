use std::path::PathBuf;

use mollusk_svm::{
    program::{keyed_account_for_system_program, loader_keys::LOADER_V3},
    result::ProgramResult as MolluskProgramResult,
    Mollusk,
};
use mollusk_svm_programs_token::{token, token2022};
use solana_account::Account;
use solana_instruction::{AccountMeta, Instruction};
use solana_program_error::ProgramError;
use solana_pubkey::Pubkey;
use spl_token_interface::state::{Account as SplTokenAccount, AccountState};

const PROGRAM_ID: Pubkey = Pubkey::new_from_array([0xA5; 32]);
const DISC_EXECUTE_ARB: u8 = 0x01;
const NONE_U8: u8 = 0xFF;
const NO_PATCH_U16: u16 = 0xFFFF;
const FLAG_START_IS_WSOL: u8 = 1;

struct HopSpec<'a> {
    program_idx: u8,
    out_ata_idx: u8,
    amount_patch_offset: u16,
    writable_mask: u64,
    signer_mask: u64,
    acct_indices: &'a [u8],
    ix_data: &'a [u8],
}

#[allow(clippy::too_many_arguments)]
fn encode_execute_arb(
    start_ata_idx: u8,
    tip_account_idx: u8,
    min_gross_profit_raw: u64,
    surplus_tip_bps: u16,
    system_program_idx: u8,
    flags: u8,
    hops: &[HopSpec<'_>],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128);
    buf.push(DISC_EXECUTE_ARB);
    buf.push(start_ata_idx);
    buf.push(tip_account_idx);
    buf.push(hops.len() as u8);
    buf.extend_from_slice(&min_gross_profit_raw.to_le_bytes());
    buf.extend_from_slice(&surplus_tip_bps.to_le_bytes());
    buf.push(system_program_idx);
    buf.push(flags);

    for hop in hops {
        buf.push(hop.program_idx);
        buf.push(hop.out_ata_idx);
        buf.extend_from_slice(&hop.amount_patch_offset.to_le_bytes());
        buf.extend_from_slice(&hop.writable_mask.to_le_bytes());
        buf.extend_from_slice(&hop.signer_mask.to_le_bytes());
        buf.push(hop.acct_indices.len() as u8);
        buf.extend_from_slice(hop.acct_indices);
        buf.extend_from_slice(&(hop.ix_data.len() as u16).to_le_bytes());
        buf.extend_from_slice(hop.ix_data);
    }

    buf
}

fn spl_transfer_data(amount: u64) -> [u8; 9] {
    let mut data = [0u8; 9];
    data[0] = 3; // SPL Token Transfer instruction discriminant
    data[1..9].copy_from_slice(&amount.to_le_bytes());
    data
}

fn system_transfer_data(lamports: u64) -> [u8; 12] {
    let mut data = [0u8; 12];
    data[0] = 2; // SystemInstruction::Transfer
    data[4..12].copy_from_slice(&lamports.to_le_bytes());
    data
}

fn load_mollusk() -> Mollusk {
    let so_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("deploy")
        .join("sol_arb_exec.so");
    let elf = std::fs::read(&so_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read SBF binary at {} (run cargo-build-sbf first): {e}",
            so_path.display()
        )
    });

    let mut mollusk = Mollusk::default();
    mollusk.add_program_with_loader_and_elf(&PROGRAM_ID, &LOADER_V3, &elf);
    token::add_program(&mut mollusk);
    token2022::add_program(&mut mollusk);
    mollusk
}

fn make_token_account(mint: Pubkey, owner: Pubkey, amount: u64) -> Account {
    token::create_account_for_token_account(SplTokenAccount {
        mint: solana_pubkey::Pubkey::new_from_array(mint.to_bytes()),
        owner: solana_pubkey::Pubkey::new_from_array(owner.to_bytes()),
        amount,
        state: AccountState::Initialized,
        ..Default::default()
    })
}

fn make_token2022_account(mint: Pubkey, owner: Pubkey, amount: u64) -> Account {
    let mut acct = make_token_account(mint, owner, amount);
    acct.owner = token2022::ID;
    acct
}

fn read_amount(acct: &Account) -> u64 {
    u64::from_le_bytes(acct.data[64..72].try_into().unwrap())
}

fn assert_custom_err(res: &MolluskProgramResult, expected_code: u32) {
    match res {
        MolluskProgramResult::Failure(err) => {
            assert_eq!(
                *err,
                ProgramError::Custom(expected_code),
                "expected Custom({expected_code}), got {err:?}"
            );
        }
        other => panic!("expected Custom({expected_code}), got {other:?}"),
    }
}

#[test]
fn test_sbf_2hop_dynamic_patch_profit_pass_and_surplus_tip() {
    let mollusk = load_mollusk();

    let payer = Pubkey::new_unique();
    let mint_wsol = Pubkey::new_unique();
    let mint_usdc = Pubkey::new_unique();
    let start_ata = Pubkey::new_unique();
    let mid_ata = Pubkey::new_unique();
    let pool_mid = Pubkey::new_unique();
    let pool_start = Pubkey::new_unique();
    let tip_recipient = Pubkey::new_unique();

    let (token_key, token_acct) = token::keyed_account();
    let (sys_key, sys_acct) = keyed_account_for_system_program();

    let pre_payer_lamports = 1_000_000_000u64;
    let pre_tip_lamports = 1_000_000u64;
    let pre_start_tokens = 1_000_000u64;
    let pre_mid_tokens = 500u64;
    let hop0_delta = 250_000u64;
    let min_gross_profit = 100_000u64;
    let surplus_tip_bps = 5_000u16; // 50% of (250_000 - 100_000) = 75_000 lamports

    let hop0_data = spl_transfer_data(hop0_delta);
    // Intentionally bogus input amount (999_999_999 > pool balance); MUST be overwritten by 250_000.
    let hop1_data = spl_transfer_data(999_999_999);

    // Outer accounts order:
    // 0: payer (w, s)
    // 1: start_ata (w)
    // 2: mid_ata (w)
    // 3: pool_mid (w)
    // 4: pool_start (w)
    // 5: tip_recipient (w)
    // 6: token_program
    // 7: system_program
    let ix_data = encode_execute_arb(
        1,
        5,
        min_gross_profit,
        surplus_tip_bps,
        7,
        FLAG_START_IS_WSOL,
        &[
            // Hop 0: pool_mid (3) -> mid_ata (2), auth payer (0), track out_ata = 2
            HopSpec {
                program_idx: 6,
                out_ata_idx: 2,
                amount_patch_offset: NO_PATCH_U16,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[3, 2, 0],
                ix_data: &hop0_data,
            },
            // Hop 1: pool_start (4) -> start_ata (1), auth payer (0), patch offset 1 with prev_hop_delta
            HopSpec {
                program_idx: 6,
                out_ata_idx: NONE_U8,
                amount_patch_offset: 1,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[4, 1, 0],
                ix_data: &hop1_data,
            },
        ],
    );

    let ix = Instruction::new_with_bytes(
        PROGRAM_ID,
        &ix_data,
        vec![
            AccountMeta::new(payer, true),
            AccountMeta::new(start_ata, false),
            AccountMeta::new(mid_ata, false),
            AccountMeta::new(pool_mid, false),
            AccountMeta::new(pool_start, false),
            AccountMeta::new(tip_recipient, false),
            AccountMeta::new_readonly(token_key, false),
            AccountMeta::new_readonly(sys_key, false),
        ],
    );

    let accounts = vec![
        (payer, Account::new(pre_payer_lamports, 0, &sys_key)),
        (start_ata, make_token_account(mint_wsol, payer, pre_start_tokens)),
        (mid_ata, make_token_account(mint_usdc, payer, pre_mid_tokens)),
        (pool_mid, make_token_account(mint_usdc, payer, 50_000_000)),
        (pool_start, make_token_account(mint_wsol, payer, 50_000_000)),
        (tip_recipient, Account::new(pre_tip_lamports, 0, &sys_key)),
        (token_key, token_acct),
        (sys_key, sys_acct),
    ];

    let result = mollusk.process_instruction(&ix, &accounts);
    assert!(
        result.program_result.is_ok(),
        "expected success, got {:?}",
        result.program_result
    );

    let post_start = read_amount(result.get_account(&start_ata).unwrap());
    let post_mid = read_amount(result.get_account(&mid_ata).unwrap());
    let post_payer_lamports = result.get_account(&payer).unwrap().lamports;
    let post_tip_lamports = result.get_account(&tip_recipient).unwrap().lamports;

    assert_eq!(post_mid, pre_mid_tokens + hop0_delta);
    assert_eq!(post_start, pre_start_tokens + hop0_delta);
    assert_eq!(post_payer_lamports, pre_payer_lamports - 75_000);
    assert_eq!(post_tip_lamports, pre_tip_lamports + 75_000);

    println!(
        "[CU] 2-hop SPL Token arb (dynamic patch + surplus CPI tip): {} CUs total",
        result.compute_units_consumed
    );
}

#[test]
fn test_sbf_3hop_roundtrip_net_loss_and_profit_below_min_revert_custom_1() {
    let mollusk = load_mollusk();

    let payer = Pubkey::new_unique();
    let mint_wsol = Pubkey::new_unique();
    let mint_usdc = Pubkey::new_unique();
    let start_ata = Pubkey::new_unique();
    let mid_ata = Pubkey::new_unique();
    let pool_mid = Pubkey::new_unique();
    let pool_start = Pubkey::new_unique();
    let (token_key, token_acct) = token::keyed_account();
    let (sys_key, _sys_acct) = keyed_account_for_system_program();

    let base_accounts = || {
        vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint_wsol, payer, 1_000_000)),
            (mid_ata, make_token_account(mint_usdc, payer, 0)),
            (pool_mid, make_token_account(mint_usdc, payer, 50_000_000)),
            (pool_start, make_token_account(mint_wsol, payer, 50_000_000)),
            (token_key, token_acct.clone()),
        ]
    };

    let metas = vec![
        AccountMeta::new(payer, true),
        AccountMeta::new(start_ata, false),
        AccountMeta::new(mid_ata, false),
        AccountMeta::new(pool_mid, false),
        AccountMeta::new(pool_start, false),
        AccountMeta::new_readonly(token_key, false),
    ];

    // Case 1: Net loss (spend 1_000_000, receive 950_000 -> -50_000) -> Custom(1)
    let h0 = spl_transfer_data(1_000_000);
    let h1 = spl_transfer_data(950_000);
    let h2 = spl_transfer_data(1); // patched to 950_000
    let ix_loss = Instruction::new_with_bytes(
        PROGRAM_ID,
        &encode_execute_arb(
            1,
            NONE_U8,
            0,
            0,
            NONE_U8,
            0,
            &[
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[1, 4, 0],
                    ix_data: &h0,
                },
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: 2,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[3, 2, 0],
                    ix_data: &h1,
                },
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: 1,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[4, 1, 0],
                    ix_data: &h2,
                },
            ],
        ),
        metas.clone(),
    );
    let res = mollusk.process_instruction(&ix_loss, &base_accounts());
    assert_custom_err(&res.program_result, 1);

    // Case 2: Positive profit (+99_999) but below min_gross_profit_raw (100_000) -> Custom(1)
    let h1_low = spl_transfer_data(1_099_999);
    let ix_low = Instruction::new_with_bytes(
        PROGRAM_ID,
        &encode_execute_arb(
            1,
            NONE_U8,
            100_000,
            0,
            NONE_U8,
            0,
            &[
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[1, 4, 0],
                    ix_data: &h0,
                },
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: 2,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[3, 2, 0],
                    ix_data: &h1_low,
                },
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: 1,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[4, 1, 0],
                    ix_data: &h2,
                },
            ],
        ),
        metas.clone(),
    );
    let res = mollusk.process_instruction(&ix_low, &base_accounts());
    assert_custom_err(&res.program_result, 1);

    // Case 3: Exact minimum profit (+100_000 == min_gross_profit_raw) -> Pass!
    let h1_exact = spl_transfer_data(1_100_000);
    let ix_exact = Instruction::new_with_bytes(
        PROGRAM_ID,
        &encode_execute_arb(
            1,
            NONE_U8,
            100_000,
            0,
            NONE_U8,
            0,
            &[
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[1, 4, 0],
                    ix_data: &h0,
                },
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: 2,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[3, 2, 0],
                    ix_data: &h1_exact,
                },
                HopSpec {
                    program_idx: 5,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: 1,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[4, 1, 0],
                    ix_data: &h2,
                },
            ],
        ),
        metas,
    );
    let res = mollusk.process_instruction(&ix_exact, &base_accounts());
    assert!(res.program_result.is_ok(), "{:?}", res.program_result);
    assert_eq!(read_amount(res.get_account(&start_ata).unwrap()), 1_100_000);
}

#[test]
fn test_sbf_surplus_tip_reserve_cap_and_guards() {
    let mollusk = load_mollusk();

    let payer = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let start_ata = Pubkey::new_unique();
    let pool_start = Pubkey::new_unique();
    let tip_recipient = Pubkey::new_unique();
    let (token_key, token_acct) = token::keyed_account();
    let (sys_key, sys_acct) = keyed_account_for_system_program();

    let h0 = spl_transfer_data(300_000); // actual_gross = 300_000, min = 100_000 => extra = 200_000

    let run = |payer_lamports: u64, bps: u16, flags: u8, sys_idx: u8| {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                3,
                100_000,
                bps,
                sys_idx,
                flags,
                &[HopSpec {
                    program_idx: 4,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[2, 1, 0],
                    ix_data: &h0,
                }],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(pool_start, false),
                AccountMeta::new(tip_recipient, false),
                AccountMeta::new_readonly(token_key, false),
                AccountMeta::new_readonly(sys_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(payer_lamports, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000_000)),
            (pool_start, make_token_account(mint, payer, 50_000_000)),
            (tip_recipient, Account::new(1_000_000, 0, &sys_key)),
            (token_key, token_acct.clone()),
            (sys_key, sys_acct.clone()),
        ];
        mollusk.process_instruction(&ix, &accounts)
    };

    // Case A: Reserve cap: raw_tip = 50% * 200_000 = 100_000, payer has 10_020_000 => capped to 20_000
    let res = run(10_020_000, 5_000, FLAG_START_IS_WSOL, 5);
    assert!(res.program_result.is_ok(), "{:?}", res.program_result);
    assert_eq!(res.get_account(&payer).unwrap().lamports, 10_000_000);
    assert_eq!(
        res.get_account(&tip_recipient).unwrap().lamports,
        1_020_000
    );

    // Case B: Payer at reserve floor (10_000_000) => tip = 0, arb still succeeds
    let res = run(10_000_000, 5_000, FLAG_START_IS_WSOL, 5);
    assert!(res.program_result.is_ok(), "{:?}", res.program_result);
    assert_eq!(res.get_account(&payer).unwrap().lamports, 10_000_000);
    assert_eq!(res.get_account(&tip_recipient).unwrap().lamports, 1_000_000);

    // Case C: flags = 0 (USDC start) => tip = 0
    let res = run(1_000_000_000, 5_000, 0, 5);
    assert!(res.program_result.is_ok(), "{:?}", res.program_result);
    assert_eq!(res.get_account(&payer).unwrap().lamports, 1_000_000_000);
    assert_eq!(res.get_account(&tip_recipient).unwrap().lamports, 1_000_000);

    // Case D: surplus_tip_bps = 9_501 (> 9_500 max) => tip = 0
    let res = run(1_000_000_000, 9_501, FLAG_START_IS_WSOL, 5);
    assert!(res.program_result.is_ok(), "{:?}", res.program_result);
    assert_eq!(res.get_account(&tip_recipient).unwrap().lamports, 1_000_000);

    // Case E: Non-system program passed as system_program_idx (idx 4 = SPL Token) => IncorrectProgramId
    let res = run(1_000_000_000, 5_000, FLAG_START_IS_WSOL, 4);
    assert_eq!(
        res.program_result,
        MolluskProgramResult::Failure(ProgramError::IncorrectProgramId)
    );
}

#[test]
fn test_sbf_4hop_chain_with_token_2022() {
    let mollusk = load_mollusk();

    let payer = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let start_ata = Pubkey::new_unique();
    let hop1_ata = Pubkey::new_unique();
    let hop2_ata = Pubkey::new_unique();
    let hop3_ata = Pubkey::new_unique();
    let vault = Pubkey::new_unique();

    let (t22_key, t22_acct) = token2022::keyed_account();
    let (sys_key, _sys_acct) = keyed_account_for_system_program();

    let d0 = spl_transfer_data(123_456);
    let dummy = spl_transfer_data(7);

    // 4-hop chain with 3 consecutive dynamic patches:
    // Hop 0: vault (5) -> hop1_ata (2), delta = 123_456
    // Hop 1: hop1_ata (2) -> hop2_ata (3), patched to 123_456, delta = 123_456
    // Hop 2: hop2_ata (3) -> hop3_ata (4), patched to 123_456, delta = 123_456
    // Hop 3: hop3_ata (4) -> start_ata (1), patched to 123_456 => post_start = pre + 123_456
    let ix_data = encode_execute_arb(
        1,
        NONE_U8,
        123_456,
        0,
        NONE_U8,
        0,
        &[
            HopSpec {
                program_idx: 6,
                out_ata_idx: 2,
                amount_patch_offset: NO_PATCH_U16,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[5, 2, 0],
                ix_data: &d0,
            },
            HopSpec {
                program_idx: 6,
                out_ata_idx: 3,
                amount_patch_offset: 1,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[2, 3, 0],
                ix_data: &dummy,
            },
            HopSpec {
                program_idx: 6,
                out_ata_idx: 4,
                amount_patch_offset: 1,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[3, 4, 0],
                ix_data: &dummy,
            },
            HopSpec {
                program_idx: 6,
                out_ata_idx: NONE_U8,
                amount_patch_offset: 1,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[4, 1, 0],
                ix_data: &dummy,
            },
        ],
    );

    let ix = Instruction::new_with_bytes(
        PROGRAM_ID,
        &ix_data,
        vec![
            AccountMeta::new(payer, true),
            AccountMeta::new(start_ata, false),
            AccountMeta::new(hop1_ata, false),
            AccountMeta::new(hop2_ata, false),
            AccountMeta::new(hop3_ata, false),
            AccountMeta::new(vault, false),
            AccountMeta::new_readonly(t22_key, false),
        ],
    );

    let accounts = vec![
        (payer, Account::new(1_000_000_000, 0, &sys_key)),
        (start_ata, make_token2022_account(mint, payer, 500_000)),
        (hop1_ata, make_token2022_account(mint, payer, 0)),
        (hop2_ata, make_token2022_account(mint, payer, 0)),
        (hop3_ata, make_token2022_account(mint, payer, 0)),
        (vault, make_token2022_account(mint, payer, 10_000_000)),
        (t22_key, t22_acct),
    ];

    let res = mollusk.process_instruction(&ix, &accounts);
    assert!(res.program_result.is_ok(), "{:?}", res.program_result);
    assert_eq!(read_amount(res.get_account(&start_ata).unwrap()), 623_456);
    assert_eq!(read_amount(res.get_account(&hop1_ata).unwrap()), 0);
    assert_eq!(read_amount(res.get_account(&hop2_ata).unwrap()), 0);
    assert_eq!(read_amount(res.get_account(&hop3_ata).unwrap()), 0);

    println!(
        "[CU] 4-hop Token-2022 chained dynamic-patch arb: {} CUs total",
        res.compute_units_consumed
    );
}

#[test]
fn test_sbf_all_security_and_error_codes() {
    let mollusk = load_mollusk();

    let payer = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let start_ata = Pubkey::new_unique();
    let mid_ata = Pubkey::new_unique();
    let vault = Pubkey::new_unique();
    let (token_key, token_acct) = token::keyed_account();
    let (sys_key, sys_acct) = keyed_account_for_system_program();

    let d100 = spl_transfer_data(100);
    let d0 = spl_transfer_data(0);

    // Custom(2): accounts[0] is NOT a signer
    {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                0,
                0,
                NONE_U8,
                0,
                &[HopSpec {
                    program_idx: 3,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b000,
                    acct_indices: &[2, 1, 0],
                    ix_data: &d100,
                }],
            ),
            vec![
                AccountMeta::new(payer, false), // NOT signer!
                AccountMeta::new(start_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(&mollusk.process_instruction(&ix, &accounts).program_result, 2);
    }

    // Custom(3): OOB account indices (start_ata_idx, tip_account_idx, hop program_idx, hop acct_idx)
    for (start_idx, tip_idx, prog_idx, hop_acct) in [
        (9, NONE_U8, 3, 2),
        (1, 9, 3, 2),
        (1, NONE_U8, 9, 2),
        (1, NONE_U8, 3, 9),
    ] {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                start_idx,
                tip_idx,
                0,
                0,
                NONE_U8,
                0,
                &[HopSpec {
                    program_idx: prog_idx,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[hop_acct, 1, 0],
                    ix_data: &d100,
                }],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(&mollusk.process_instruction(&ix, &accounts).program_result, 3);
    }

    // Custom(4): Invalid token account owner OR data_len < 72
    {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                0,
                0,
                NONE_U8,
                0,
                &[HopSpec {
                    program_idx: 3,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &[2, 1, 0],
                    ix_data: &d100,
                }],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        // Wrong owner (SystemProgram with 165 bytes)
        let bad_owner_accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, Account::new(1_000_000, 165, &sys_key)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(
            &mollusk.process_instruction(&ix, &bad_owner_accounts).program_result,
            4,
        );
        // Correct owner (SPL Token) but data_len == 71 (< 72)
        let short_data_accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, Account::new(1_000_000, 71, &token_key)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(
            &mollusk.process_instruction(&ix, &short_data_accounts).program_result,
            4,
        );
    }

    // Custom(5): Hop 1 dynamic patch when prev_hop_delta == 0
    {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                0,
                0,
                NONE_U8,
                0,
                &[
                    HopSpec {
                        program_idx: 4,
                        out_ata_idx: 2,
                        amount_patch_offset: NO_PATCH_U16,
                        writable_mask: 0b011,
                        signer_mask: 0b100,
                        acct_indices: &[3, 2, 0],
                        ix_data: &d0, // transfers 0 => delta == 0
                    },
                    HopSpec {
                        program_idx: 4,
                        out_ata_idx: NONE_U8,
                        amount_patch_offset: 1,
                        writable_mask: 0b011,
                        signer_mask: 0b100,
                        acct_indices: &[3, 1, 0],
                        ix_data: &d100,
                    },
                ],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(mid_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (mid_ata, make_token_account(mint, payer, 0)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(&mollusk.process_instruction(&ix, &accounts).program_result, 5);
    }

    // Custom(5) also triggers if Hop 0 skipped out_ata_idx (0xFF) and Hop 1 requests patching
    {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                0,
                0,
                NONE_U8,
                0,
                &[
                    HopSpec {
                        program_idx: 4,
                        out_ata_idx: NONE_U8, // skip delta tracking -> prev_hop_delta stays 0
                        amount_patch_offset: 1, // ignored on hop_idx == 0!
                        writable_mask: 0b011,
                        signer_mask: 0b100,
                        acct_indices: &[3, 2, 0],
                        ix_data: &d100,
                    },
                    HopSpec {
                        program_idx: 4,
                        out_ata_idx: NONE_U8,
                        amount_patch_offset: 1, // requires prev_hop_delta > 0 -> Custom(5)
                        writable_mask: 0b011,
                        signer_mask: 0b100,
                        acct_indices: &[3, 1, 0],
                        ix_data: &d100,
                    },
                ],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(mid_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (mid_ata, make_token_account(mint, payer, 0)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(&mollusk.process_instruction(&ix, &accounts).program_result, 5);
    }

    // Custom(6): Hop 1 dynamic patch with offset + 8 > ix_data_len
    {
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                0,
                0,
                NONE_U8,
                0,
                &[
                    HopSpec {
                        program_idx: 4,
                        out_ata_idx: 2,
                        amount_patch_offset: NO_PATCH_U16,
                        writable_mask: 0b011,
                        signer_mask: 0b100,
                        acct_indices: &[3, 2, 0],
                        ix_data: &d100, // delta == 100 > 0
                    },
                    HopSpec {
                        program_idx: 4,
                        out_ata_idx: NONE_U8,
                        amount_patch_offset: 2, // 2 + 8 = 10 > 9!
                        writable_mask: 0b011,
                        signer_mask: 0b100,
                        acct_indices: &[3, 1, 0],
                        ix_data: &d100,
                    },
                ],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(mid_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (mid_ata, make_token_account(mint, payer, 0)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct.clone()),
        ];
        assert_custom_err(&mollusk.process_instruction(&ix, &accounts).program_result, 6);
    }

    // InvalidInstructionData: trailing garbage byte
    {
        let mut raw = encode_execute_arb(
            1,
            NONE_U8,
            0,
            0,
            NONE_U8,
            0,
            &[HopSpec {
                program_idx: 3,
                out_ata_idx: NONE_U8,
                amount_patch_offset: NO_PATCH_U16,
                writable_mask: 0b011,
                signer_mask: 0b100,
                acct_indices: &[2, 1, 0],
                ix_data: &d100,
            }],
        );
        raw.push(0xFF);
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &raw,
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new(start_ata, false),
                AccountMeta::new(vault, false),
                AccountMeta::new_readonly(token_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (vault, make_token_account(mint, payer, 1_000)),
            (token_key, token_acct),
        ];
        assert_eq!(
            mollusk.process_instruction(&ix, &accounts).program_result,
            MolluskProgramResult::Failure(ProgramError::InvalidInstructionData)
        );
    }

    let _ = sys_acct;
}

#[test]
fn test_sbf_64_account_hop_and_cu_overhead_benchmark() {
    let mollusk = load_mollusk();

    let payer = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let start_ata = Pubkey::new_unique();
    let vault = Pubkey::new_unique();
    let (token_key, token_acct) = token::keyed_account();
    let (sys_key, sys_acct) = keyed_account_for_system_program();

    // 1. Measure minimal 1-hop overhead using SystemProgram::Transfer(0) (150 CU builtin + 1000 CU CPI base).
    {
        let zero_xfer = system_transfer_data(0);
        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                0,
                0,
                NONE_U8,
                0,
                &[HopSpec {
                    program_idx: 2,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b01,
                    signer_mask: 0b01,
                    acct_indices: &[0, 0],
                    ix_data: &zero_xfer,
                }],
            ),
            vec![
                AccountMeta::new(payer, true),
                AccountMeta::new_readonly(start_ata, false),
                AccountMeta::new_readonly(sys_key, false),
            ],
        );
        let accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (sys_key, sys_acct.clone()),
        ];
        let res = mollusk.process_instruction(&ix, &accounts);
        assert!(res.program_result.is_ok(), "{:?}", res.program_result);
        println!(
            "[CU] 1-hop minimal SystemTransfer(0) total: {} CUs (sol-arb-exec overhead excl. 1000 CPI + 150 SysProg = ~{} CUs)",
            res.compute_units_consumed,
            res.compute_units_consumed.saturating_sub(1150)
        );
    }

    // 2. Stress test maximum 64 accounts in a single hop CPI (proves stack frame < 4096 bytes!).
    {
        let d50 = spl_transfer_data(50);
        let mut metas = vec![
            AccountMeta::new(payer, true),
            AccountMeta::new(start_ata, false),
            AccountMeta::new(vault, false),
            AccountMeta::new_readonly(token_key, false),
        ];
        let mut accounts = vec![
            (payer, Account::new(1_000_000_000, 0, &sys_key)),
            (start_ata, make_token_account(mint, payer, 1_000)),
            (vault, make_token_account(mint, payer, 10_000)),
            (token_key, token_acct),
        ];

        // Add 61 extra read-only dummy accounts to reach 64 unique accounts in the hop!
        let mut hop_indices = vec![2u8, 1u8, 0u8];
        for _ in 0..61 {
            let k = Pubkey::new_unique();
            hop_indices.push(metas.len() as u8);
            metas.push(AccountMeta::new_readonly(k, false));
            accounts.push((k, Account::new(1_000_000, 0, &sys_key)));
        }
        assert_eq!(hop_indices.len(), 64);

        let ix = Instruction::new_with_bytes(
            PROGRAM_ID,
            &encode_execute_arb(
                1,
                NONE_U8,
                50,
                0,
                NONE_U8,
                0,
                &[HopSpec {
                    program_idx: 3,
                    out_ata_idx: NONE_U8,
                    amount_patch_offset: NO_PATCH_U16,
                    writable_mask: 0b011,
                    signer_mask: 0b100,
                    acct_indices: &hop_indices,
                    ix_data: &d50,
                }],
            ),
            metas,
        );

        let res = mollusk.process_instruction(&ix, &accounts);
        assert!(res.program_result.is_ok(), "{:?}", res.program_result);
        assert_eq!(read_amount(res.get_account(&start_ata).unwrap()), 1_050);
        println!(
            "[CU] 64-account max-width single hop SPL Token arb: {} CUs total",
            res.compute_units_consumed
        );
    }
}
