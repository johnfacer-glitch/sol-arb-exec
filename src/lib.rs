//! Ultra-minimal `no_std` Pinocchio Solana BPF atomic arbitrage executor (`sol-arb-exec`).
//!
//! Executes 1 to 4 sequential DEX CPI swaps atomically with:
//! - Optional dynamic hop-to-hop input-amount patching (`hop_idx >= 1`) from the measured
//!   output ATA balance delta of the previous hop.
//! - Atomic start-token profit enforcement (`post_start - pre_start >= min_gross_profit_raw`),
//!   reverting with `ProgramError::Custom(1)` otherwise.
//! - Optional WSOL surplus SOL tip CPI to a tip recipient while preserving `>= 10_000_000`
//!   lamports in `accounts[0]`.

#![no_std]

pub mod wire;

use core::{mem::MaybeUninit, slice::from_raw_parts};

use pinocchio::{
    account_info::AccountInfo,
    cpi::invoke_signed_unchecked,
    instruction::{Account, AccountMeta, Instruction},
    no_allocator, nostd_panic_handler, program_entrypoint,
    program_error::ProgramError,
    pubkey::{pubkey_eq, Pubkey},
    ProgramResult,
};

use crate::wire::{
    compute_surplus_tip, parse_header, parse_hop, HopRecord, ERR_ACCOUNT_INDEX_OOB,
    ERR_INVALID_TOKEN_ACCOUNT, ERR_PATCH_OFFSET_OOB, ERR_PROFIT_BELOW_MIN,
    ERR_UNAUTHORIZED_SIGNER, ERR_ZERO_PREV_HOP_DELTA, MAX_HOPS, MAX_HOP_ACCOUNTS,
    MAX_IX_DATA_LEN, SENTINEL_NONE_U8, SENTINEL_NO_PATCH_U16, TOKEN_AMOUNT_OFFSET,
    TOKEN_MIN_DATA_LEN,
};

/// System Program ID (`11111111111111111111111111111111`).
pub const SYSTEM_PROGRAM_ID: Pubkey = [0u8; 32];

/// SPL Token Program ID (`TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA`).
pub const TOKEN_PROGRAM_ID: Pubkey = [
    6, 221, 246, 225, 215, 101, 161, 147, 217, 203, 225, 70, 206, 235, 121, 172, 28, 180, 133,
    237, 95, 91, 55, 145, 58, 140, 245, 133, 126, 255, 0, 169,
];

/// SPL Token-2022 Program ID (`TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb`).
pub const TOKEN_2022_PROGRAM_ID: Pubkey = [
    6, 221, 246, 225, 238, 117, 143, 222, 24, 66, 93, 188, 228, 108, 205, 218, 182, 26, 252, 77,
    131, 185, 13, 39, 254, 189, 249, 40, 216, 161, 139, 252,
];

program_entrypoint!(process_instruction);
no_allocator!();
nostd_panic_handler!();

/// Main program entrypoint.
///
/// Marked `#[inline(never)]` so its stack frame remains cleanly separated from
/// `entrypoint`'s `MAX_TX_ACCOUNTS` deserialization buffer (SBF 4,096-byte frame limit).
#[inline(never)]
pub fn process_instruction(
    _program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    // 1. Validate payer / authority at accounts[0].
    let payer = accounts
        .first()
        .ok_or(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB))?;
    if !payer.is_signer() {
        return Err(ProgramError::Custom(ERR_UNAUTHORIZED_SIGNER));
    }

    // 2. Parse header and validate header account indices.
    let (header, mut rest) = parse_header(instruction_data)?;
    let num_accounts = accounts.len();

    let start_ata = get_account(accounts, header.start_ata_idx)?;
    if header.tip_account_idx != SENTINEL_NONE_U8
        && (header.tip_account_idx as usize) >= num_accounts
    {
        return Err(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB));
    }
    if header.system_program_idx != SENTINEL_NONE_U8
        && (header.system_program_idx as usize) >= num_accounts
    {
        return Err(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB));
    }

    // 3. Parse and bounds-check all hop records up front (fail fast before any CPI).
    let num_hops = header.num_hops as usize;
    let mut hops: [MaybeUninit<HopRecord<'_>>; MAX_HOPS] =
        [const { MaybeUninit::uninit() }; MAX_HOPS];

    let mut h = 0usize;
    while h < num_hops {
        let (hop, next) = parse_hop(rest)?;
        rest = next;

        if (hop.program_idx as usize) >= num_accounts {
            return Err(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB));
        }
        if hop.out_ata_idx != SENTINEL_NONE_U8 && (hop.out_ata_idx as usize) >= num_accounts {
            return Err(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB));
        }
        let mut k = 0usize;
        while k < hop.account_indices.len() {
            // SAFETY: `k < hop.account_indices.len()`.
            let idx = unsafe { *hop.account_indices.get_unchecked(k) } as usize;
            if idx >= num_accounts {
                return Err(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB));
            }
            k += 1;
        }

        // SAFETY: `h < num_hops <= MAX_HOPS`.
        unsafe { hops.get_unchecked_mut(h) }.write(hop);
        h += 1;
    }

    // Reject trailing unparsed bytes so wire mismatches never go unnoticed.
    if !rest.is_empty() {
        return Err(ProgramError::InvalidInstructionData);
    }

    // 4. Snapshot pre-arb balance of our start token ATA.
    let pre_start = read_token_amount(start_ata)?;

    // 5. Execute all DEX hops sequentially with optional dynamic hop-to-hop amount patching.
    let mut patch_buf = [0u8; MAX_IX_DATA_LEN];
    let mut prev_hop_delta: u64 = 0;

    let mut hop_idx = 0usize;
    while hop_idx < num_hops {
        // SAFETY: `hops[0..num_hops]` were initialized in step 3.
        let hop = unsafe { hops.get_unchecked(hop_idx).assume_init_ref() };

        // Snapshot hop output ATA balance before swap if tracking delta.
        let pre_out = if hop.out_ata_idx != SENTINEL_NONE_U8 {
            // SAFETY: `hop.out_ata_idx < num_accounts` verified in step 3.
            let out_ata = unsafe { accounts.get_unchecked(hop.out_ata_idx as usize) };
            Some(read_token_amount(out_ata)?)
        } else {
            None
        };

        // Optionally patch input amount (u64 LE) on hop_idx >= 1 from previous hop's actual delta.
        let ix_data: &[u8] =
            if hop_idx >= 1 && hop.amount_patch_offset != SENTINEL_NO_PATCH_U16 {
                if prev_hop_delta == 0 {
                    return Err(ProgramError::Custom(ERR_ZERO_PREV_HOP_DELTA));
                }
                let offset = hop.amount_patch_offset as usize;
                let data_len = hop.ix_data.len();
                if offset + 8 > data_len {
                    return Err(ProgramError::Custom(ERR_PATCH_OFFSET_OOB));
                }
                // SAFETY: `data_len <= MAX_IX_DATA_LEN` verified by `parse_hop`,
                // and `offset + 8 <= data_len`.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        hop.ix_data.as_ptr(),
                        patch_buf.as_mut_ptr(),
                        data_len,
                    );
                    let delta_bytes = prev_hop_delta.to_le_bytes();
                    core::ptr::copy_nonoverlapping(
                        delta_bytes.as_ptr(),
                        patch_buf.as_mut_ptr().add(offset),
                        8,
                    );
                    from_raw_parts(patch_buf.as_ptr(), data_len)
                }
            } else {
                hop.ix_data
            };

        // SAFETY: `hop.program_idx < num_accounts` verified in step 3.
        let program_id = unsafe { accounts.get_unchecked(hop.program_idx as usize) }.key();
        invoke_hop(
            program_id,
            accounts,
            hop.account_indices,
            hop.writable_mask,
            hop.signer_mask,
            ix_data,
        );

        // Measure actual output delta for the next hop.
        prev_hop_delta = if let Some(pre) = pre_out {
            // SAFETY: `hop.out_ata_idx < num_accounts` verified in step 3.
            let out_ata = unsafe { accounts.get_unchecked(hop.out_ata_idx as usize) };
            let post = read_token_amount(out_ata)?;
            post.saturating_sub(pre)
        } else {
            0
        };

        hop_idx += 1;
    }

    // 6. Enforce atomic minimum gross profit on start token ATA.
    let post_start = read_token_amount(start_ata)?;
    let actual_gross = post_start
        .checked_sub(pre_start)
        .ok_or(ProgramError::Custom(ERR_PROFIT_BELOW_MIN))?;
    if actual_gross < header.min_gross_profit_raw {
        return Err(ProgramError::Custom(ERR_PROFIT_BELOW_MIN));
    }

    // 7. Optional surplus SOL tip CPI (WSOL start only, preserving >= 0.01 SOL in accounts[0]).
    let tip = compute_surplus_tip(&header, actual_gross, payer.lamports());
    if tip > 0 {
        // SAFETY: both indices were checked != 0xFF inside `compute_surplus_tip` and
        // bounds-checked `< num_accounts` in step 2.
        let sys_prog = unsafe { accounts.get_unchecked(header.system_program_idx as usize) };
        if !pubkey_eq(sys_prog.key(), &SYSTEM_PROGRAM_ID) {
            return Err(ProgramError::IncorrectProgramId);
        }
        let tip_acct = unsafe { accounts.get_unchecked(header.tip_account_idx as usize) };
        invoke_system_transfer(payer, tip_acct, sys_prog.key(), tip);
    }

    Ok(())
}

/// Bounds-checked account lookup returning `Custom(3)` if out of bounds.
#[inline(always)]
fn get_account(accounts: &[AccountInfo], idx: u8) -> Result<&AccountInfo, ProgramError> {
    accounts
        .get(idx as usize)
        .ok_or(ProgramError::Custom(ERR_ACCOUNT_INDEX_OOB))
}

/// Read the `amount: u64` field (bytes `64..72`) of an SPL Token or Token-2022 account.
#[inline(always)]
pub fn read_token_amount(account: &AccountInfo) -> Result<u64, ProgramError> {
    let owner = account.owner();
    if !pubkey_eq(owner, &TOKEN_PROGRAM_ID) && !pubkey_eq(owner, &TOKEN_2022_PROGRAM_ID) {
        return Err(ProgramError::Custom(ERR_INVALID_TOKEN_ACCOUNT));
    }
    if account.data_len() < TOKEN_MIN_DATA_LEN {
        return Err(ProgramError::Custom(ERR_INVALID_TOKEN_ACCOUNT));
    }
    // SAFETY: No account data is ever mutably borrowed in this program, and
    // `data_len >= 72` was just verified. The borrowed slice does not escape.
    let data = unsafe { account.borrow_data_unchecked() };
    let raw: [u8; 8] = unsafe { *(data.as_ptr().add(TOKEN_AMOUNT_OFFSET) as *const [u8; 8]) };
    Ok(u64::from_le_bytes(raw))
}

/// Build the `AccountMeta` stack array (`<= 1,024` bytes) and delegate to `invoke_hop_accounts`.
///
/// Split across two `#[inline(never)]` frames so `[MaybeUninit<AccountMeta>; 64]` (1,024 B)
/// and `[MaybeUninit<Account>; 64]` (3,584 B) each stay well below Solana SBF's 4,096-byte
/// per-frame stack limit with zero heap allocation.
#[inline(never)]
fn invoke_hop(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    account_indices: &[u8],
    writable_mask: u64,
    signer_mask: u64,
    ix_data: &[u8],
) {
    let len = account_indices.len();
    let mut metas: [MaybeUninit<AccountMeta>; MAX_HOP_ACCOUNTS] =
        [const { MaybeUninit::uninit() }; MAX_HOP_ACCOUNTS];

    let mut i = 0usize;
    while i < len {
        // SAFETY: `i < len <= MAX_HOP_ACCOUNTS`, and every index was bounds-checked in step 3.
        let idx = unsafe { *account_indices.get_unchecked(i) } as usize;
        let acct = unsafe { accounts.get_unchecked(idx) };
        let is_writable = ((writable_mask >> i) & 1) != 0;
        let is_signer = ((signer_mask >> i) & 1) != 0;
        unsafe { metas.get_unchecked_mut(i) }.write(AccountMeta::new(
            acct.key(),
            is_writable,
            is_signer,
        ));
        i += 1;
    }

    // SAFETY: `metas[0..len]` are all initialized.
    let meta_slice = unsafe { from_raw_parts(metas.as_ptr() as *const AccountMeta, len) };
    let ix = Instruction {
        program_id,
        data: ix_data,
        accounts: meta_slice,
    };

    invoke_hop_accounts(&ix, accounts, account_indices);
}

/// Build the `Account` CPI stack array (`<= 3,584` bytes) and invoke `sol_invoke_signed_c`.
#[inline(never)]
fn invoke_hop_accounts(
    ix: &Instruction,
    accounts: &[AccountInfo],
    account_indices: &[u8],
) {
    let len = account_indices.len();
    let mut cpi_accounts: [MaybeUninit<Account>; MAX_HOP_ACCOUNTS] =
        [const { MaybeUninit::uninit() }; MAX_HOP_ACCOUNTS];

    let mut i = 0usize;
    while i < len {
        // SAFETY: `i < len <= MAX_HOP_ACCOUNTS`, and every index was bounds-checked in step 3.
        let idx = unsafe { *account_indices.get_unchecked(i) } as usize;
        let acct = unsafe { accounts.get_unchecked(idx) };
        unsafe { cpi_accounts.get_unchecked_mut(i) }.write(Account::from(acct));
        i += 1;
    }

    // SAFETY:
    // - `cpi_accounts[0..len]` are initialized and 1:1 aligned with `ix.accounts` by construction.
    // - Zero Rust data/lamport borrows are active across this CPI.
    // - The SVM runtime validates signer/writable privileges and program ownership.
    unsafe {
        let acct_slice = from_raw_parts(cpi_accounts.as_ptr() as *const Account, len);
        invoke_signed_unchecked(ix, acct_slice, &[]);
    }
}

/// Invoke `SystemProgram::Transfer` (`[2, 0, 0, 0, lamports_le_8]`) from `payer` to `recipient`.
#[inline(never)]
fn invoke_system_transfer(
    payer: &AccountInfo,
    recipient: &AccountInfo,
    system_program_id: &Pubkey,
    lamports: u64,
) {
    let mut data = [0u8; 12];
    data[0] = 2; // SystemInstruction::Transfer discriminant = 2u32 LE
    let amt = lamports.to_le_bytes();
    // SAFETY: `data` has length 12, `amt` has length 8.
    unsafe {
        core::ptr::copy_nonoverlapping(amt.as_ptr(), data.as_mut_ptr().add(4), 8);
    }

    let metas = [
        AccountMeta::writable_signer(payer.key()),
        AccountMeta::writable(recipient.key()),
    ];
    let cpi_accounts = [Account::from(payer), Account::from(recipient)];
    let ix = Instruction {
        program_id: system_program_id,
        data: &data,
        accounts: &metas,
    };

    // SAFETY: `metas` and `cpi_accounts` are 1:1 aligned, and no Rust borrows are held.
    unsafe {
        invoke_signed_unchecked(&ix, &cpi_accounts, &[]);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::wire::*;

    fn encode_header(
        disc: u8,
        start_ata_idx: u8,
        tip_account_idx: u8,
        num_hops: u8,
        min_gross_profit_raw: u64,
        surplus_tip_bps: u16,
        system_program_idx: u8,
        flags: u8,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        out.push(disc);
        out.push(start_ata_idx);
        out.push(tip_account_idx);
        out.push(num_hops);
        out.extend_from_slice(&min_gross_profit_raw.to_le_bytes());
        out.extend_from_slice(&surplus_tip_bps.to_le_bytes());
        out.push(system_program_idx);
        out.push(flags);
        assert_eq!(out.len(), HEADER_LEN);
        out
    }

    fn append_hop(
        out: &mut Vec<u8>,
        program_idx: u8,
        out_ata_idx: u8,
        amount_patch_offset: u16,
        writable_mask: u64,
        signer_mask: u64,
        acct_indices: &[u8],
        ix_data: &[u8],
    ) {
        out.push(program_idx);
        out.push(out_ata_idx);
        out.extend_from_slice(&amount_patch_offset.to_le_bytes());
        out.extend_from_slice(&writable_mask.to_le_bytes());
        out.extend_from_slice(&signer_mask.to_le_bytes());
        out.push(acct_indices.len() as u8);
        out.extend_from_slice(acct_indices);
        out.extend_from_slice(&(ix_data.len() as u16).to_le_bytes());
        out.extend_from_slice(ix_data);
    }

    #[test]
    fn test_program_id_constants() {
        assert_eq!(
            SYSTEM_PROGRAM_ID,
            solana_sdk_ids::system_program::ID.to_bytes()
        );
        assert_eq!(
            TOKEN_PROGRAM_ID,
            mollusk_svm_programs_token::token::ID.to_bytes()
        );
        assert_eq!(
            TOKEN_2022_PROGRAM_ID,
            mollusk_svm_programs_token::token2022::ID.to_bytes()
        );
    }

    #[test]
    fn test_parse_header_valid_and_offsets() {
        let raw = encode_header(0x01, 1, 2, 3, 0x0102_0304_0506_0708, 5000, 4, 0x01);
        let (hdr, rest) = parse_header(&raw).unwrap();
        assert!(rest.is_empty());
        assert_eq!(hdr.start_ata_idx, 1);
        assert_eq!(hdr.tip_account_idx, 2);
        assert_eq!(hdr.num_hops, 3);
        assert_eq!(hdr.min_gross_profit_raw, 0x0102_0304_0506_0708);
        assert_eq!(hdr.surplus_tip_bps, 5000);
        assert_eq!(hdr.system_program_idx, 4);
        assert_eq!(hdr.flags, 1);
    }

    #[test]
    fn test_parse_header_rejects_invalid() {
        // Too short
        assert_eq!(
            parse_header(&[0x01; 15]),
            Err(ProgramError::InvalidInstructionData)
        );
        // Wrong disc
        let bad_disc = encode_header(0x02, 1, 0xFF, 1, 0, 0, 0xFF, 0);
        assert_eq!(
            parse_header(&bad_disc),
            Err(ProgramError::InvalidInstructionData)
        );
        // num_hops == 0
        let zero_hops = encode_header(0x01, 1, 0xFF, 0, 0, 0, 0xFF, 0);
        assert_eq!(
            parse_header(&zero_hops),
            Err(ProgramError::InvalidInstructionData)
        );
        // num_hops == 5
        let five_hops = encode_header(0x01, 1, 0xFF, 5, 0, 0, 0xFF, 0);
        assert_eq!(
            parse_header(&five_hops),
            Err(ProgramError::InvalidInstructionData)
        );
    }

    #[test]
    fn test_parse_hop_valid_and_multi_hop() {
        let mut buf = Vec::new();
        append_hop(
            &mut buf,
            5,
            2,
            0xFFFF,
            0b1010_0101,
            0b0000_0001,
            &[0, 1, 2, 3],
            &[0xAA, 0xBB, 0xCC],
        );
        append_hop(
            &mut buf,
            6,
            0xFF,
            8,
            u64::MAX,
            1u64 << 63,
            &[7u8; 64],
            &[0x55; 512],
        );

        let (hop0, rest) = parse_hop(&buf).unwrap();
        assert_eq!(hop0.program_idx, 5);
        assert_eq!(hop0.out_ata_idx, 2);
        assert_eq!(hop0.amount_patch_offset, 0xFFFF);
        assert_eq!(hop0.writable_mask, 0b1010_0101);
        assert_eq!(hop0.signer_mask, 0b0000_0001);
        assert_eq!(hop0.account_indices, &[0, 1, 2, 3]);
        assert_eq!(hop0.ix_data, &[0xAA, 0xBB, 0xCC]);

        let (hop1, rest) = parse_hop(rest).unwrap();
        assert!(rest.is_empty());
        assert_eq!(hop1.program_idx, 6);
        assert_eq!(hop1.out_ata_idx, 0xFF);
        assert_eq!(hop1.amount_patch_offset, 8);
        assert_eq!(hop1.writable_mask, u64::MAX);
        assert_eq!(hop1.signer_mask, 1u64 << 63);
        assert_eq!(hop1.account_indices.len(), 64);
        assert_eq!(hop1.ix_data.len(), 512);
    }

    #[test]
    fn test_parse_hop_rejects_invalid() {
        // Short prefix
        assert_eq!(
            parse_hop(&[0u8; 20]),
            Err(ProgramError::InvalidInstructionData)
        );
        // acct_len == 0
        let mut zero_accts = Vec::new();
        append_hop(&mut zero_accts, 1, 0xFF, 0xFFFF, 0, 0, &[], &[1]);
        assert_eq!(
            parse_hop(&zero_accts),
            Err(ProgramError::InvalidInstructionData)
        );
        // acct_len == 65
        let mut too_many_accts = Vec::new();
        append_hop(&mut too_many_accts, 1, 0xFF, 0xFFFF, 0, 0, &[0u8; 65], &[1]);
        assert_eq!(
            parse_hop(&too_many_accts),
            Err(ProgramError::InvalidInstructionData)
        );
        // ix_data_len == 513
        let mut too_long_data = Vec::new();
        append_hop(&mut too_long_data, 1, 0xFF, 0xFFFF, 0, 0, &[0], &[0u8; 513]);
        assert_eq!(
            parse_hop(&too_long_data),
            Err(ProgramError::InvalidInstructionData)
        );
        // Truncated ix_data
        let mut trunc = Vec::new();
        append_hop(&mut trunc, 1, 0xFF, 0xFFFF, 0, 0, &[0, 1], &[1, 2, 3, 4]);
        trunc.pop();
        assert_eq!(parse_hop(&trunc), Err(ProgramError::InvalidInstructionData));
        // Truncated before ix_data_len
        let mut trunc_len = vec![0u8; 22];
        trunc_len[20] = 2; // claims 2 accounts -> needs 21 + 2 + 2 = 25 bytes
        assert_eq!(
            parse_hop(&trunc_len),
            Err(ProgramError::InvalidInstructionData)
        );
    }

    #[test]
    fn test_compute_surplus_tip_math_and_caps() {
        let base_hdr = ArbHeader {
            start_ata_idx: 1,
            tip_account_idx: 2,
            num_hops: 2,
            min_gross_profit_raw: 100_000,
            surplus_tip_bps: 5_000, // 50%
            system_program_idx: 3,
            flags: FLAG_START_IS_WSOL,
        };

        // Normal surplus: extra = 200_000, 50% = 100_000, payer has 1 SOL -> 100_000
        assert_eq!(
            compute_surplus_tip(&base_hdr, 300_000, 1_000_000_000),
            100_000
        );

        // No extra surplus (actual == min) -> 0
        assert_eq!(
            compute_surplus_tip(&base_hdr, 100_000, 1_000_000_000),
            0
        );

        // Capped by payer reserve: payer has 10_040_000 -> retains 10_000_000 -> tip capped at 40_000
        assert_eq!(
            compute_surplus_tip(&base_hdr, 300_000, 10_040_000),
            40_000
        );

        // Payer at/below reserve -> 0
        assert_eq!(compute_surplus_tip(&base_hdr, 300_000, 10_000_000), 0);
        assert_eq!(compute_surplus_tip(&base_hdr, 300_000, 5_000_000), 0);

        // Max 9500 bps allowed; 9501 disabled
        let mut max_bps = base_hdr;
        max_bps.surplus_tip_bps = 9_500;
        assert_eq!(
            compute_surplus_tip(&max_bps, 200_000, 1_000_000_000),
            95_000
        );
        max_bps.surplus_tip_bps = 9_501;
        assert_eq!(compute_surplus_tip(&max_bps, 200_000, 1_000_000_000), 0);

        // Flags bit 0 clear (USDC start) -> 0
        let mut usdc = base_hdr;
        usdc.flags = 0;
        assert_eq!(compute_surplus_tip(&usdc, 300_000, 1_000_000_000), 0);

        // Missing tip account or system program -> 0
        let mut no_tip = base_hdr;
        no_tip.tip_account_idx = SENTINEL_NONE_U8;
        assert_eq!(compute_surplus_tip(&no_tip, 300_000, 1_000_000_000), 0);
        let mut no_sys = base_hdr;
        no_sys.system_program_idx = SENTINEL_NONE_U8;
        assert_eq!(compute_surplus_tip(&no_sys, 300_000, 1_000_000_000), 0);

        // Large u64 values do not overflow u128 multiplication
        assert_eq!(
            compute_surplus_tip(&base_hdr, u64::MAX, u64::MAX),
            (((u64::MAX - 100_000) as u128 * 5_000) / 10_000) as u64
        );

        // Exhaustive boundary equivalence between u64 decomposition and u128 reference
        let extras = [
            0u64,
            1,
            2,
            9_999,
            10_000,
            10_001,
            19_999,
            999_999,
            1_000_000_000,
            u64::MAX / 2,
            u64::MAX - 10_000,
            u64::MAX - 1,
            u64::MAX,
        ];
        let bps_values = [1u16, 7, 100, 3_333, 5_000, 7_777, 9_499, 9_500];
        for &extra in &extras {
            for &bps in &bps_values {
                let hdr = ArbHeader {
                    min_gross_profit_raw: 0,
                    surplus_tip_bps: bps,
                    ..base_hdr
                };
                let expected = ((extra as u128 * bps as u128) / 10_000) as u64;
                assert_eq!(
                    compute_surplus_tip(&hdr, extra, u64::MAX),
                    expected,
                    "mismatch for extra={extra}, bps={bps}"
                );
            }
        }
    }
}
