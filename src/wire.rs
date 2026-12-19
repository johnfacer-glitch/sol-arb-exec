//! Wire Protocol v1 constants, types, and zero-copy parser for `sol-arb-exec`.

use pinocchio::program_error::ProgramError;

/// Instruction discriminator for `ExecuteArb`.
pub const DISC_EXECUTE_ARB: u8 = 0x01;

/// Sentinel value indicating an omitted optional `u8` account index.
pub const SENTINEL_NONE_U8: u8 = 0xFF;

/// Sentinel value indicating no dynamic `u64` input-amount patch on a hop.
pub const SENTINEL_NO_PATCH_U16: u16 = 0xFFFF;

/// Maximum number of DEX hops supported in a single atomic arbitrage.
pub const MAX_HOPS: usize = 4;

/// Maximum number of accounts passed to any single DEX hop CPI.
pub const MAX_HOP_ACCOUNTS: usize = 64;

/// Maximum instruction data length (bytes) for a single DEX hop CPI.
pub const MAX_IX_DATA_LEN: usize = 512;

/// Maximum allowed surplus tip share in basis points (95.00%).
pub const MAX_SURPLUS_TIP_BPS: u16 = 9_500;

/// Basis points denominator (100.00%).
pub const BPS_DENOM: u64 = 10_000;

/// Minimum native SOL reserve retained by `accounts[0]` after surplus tipping (0.01 SOL).
pub const MIN_PAYER_LAMPORTS: u64 = 10_000_000;

/// Flag bit 0: start token is WSOL (1 raw unit == 1 lamport), enabling surplus SOL tip.
pub const FLAG_START_IS_WSOL: u8 = 1 << 0;

/// Fixed byte length of the `ExecuteArb` instruction header.
pub const HEADER_LEN: usize = 16;

/// Fixed prefix byte length of a hop record before `account_indices`.
pub const HOP_FIXED_PREFIX_LEN: usize = 21;

/// Byte offset of `amount: u64` inside SPL Token and Token-2022 account layouts.
pub const TOKEN_AMOUNT_OFFSET: usize = 64;

/// Minimum account data length required to read the SPL Token `amount` field.
pub const TOKEN_MIN_DATA_LEN: usize = 72;

// ---------------------------------------------------------------------------
// Custom ProgramError codes
// ---------------------------------------------------------------------------

/// `post_start < pre_start + min_gross_profit_raw` (loss or insufficient gross profit).
pub const ERR_PROFIT_BELOW_MIN: u32 = 1;

/// `accounts[0]` is not a transaction signer.
pub const ERR_UNAUTHORIZED_SIGNER: u32 = 2;

/// An instruction account index is `>= accounts.len()`.
pub const ERR_ACCOUNT_INDEX_OOB: u32 = 3;

/// Token account is not owned by SPL Token / Token-2022 or `data_len < 72`.
pub const ERR_INVALID_TOKEN_ACCOUNT: u32 = 4;

/// Hop `>= 1` requested dynamic amount patching, but `prev_hop_delta == 0`.
pub const ERR_ZERO_PREV_HOP_DELTA: u32 = 5;

/// Hop `>= 1` requested dynamic amount patching, but `amount_patch_offset + 8 > ix_data_len`.
pub const ERR_PATCH_OFFSET_OOB: u32 = 6;

// ---------------------------------------------------------------------------
// Decoded zero-copy wire structures
// ---------------------------------------------------------------------------

/// Decoded 16-byte `ExecuteArb` instruction header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArbHeader {
    pub start_ata_idx: u8,
    pub tip_account_idx: u8,
    pub num_hops: u8,
    pub min_gross_profit_raw: u64,
    pub surplus_tip_bps: u16,
    pub system_program_idx: u8,
    pub flags: u8,
}

/// Decoded zero-copy hop record borrowing directly from `instruction_data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HopRecord<'a> {
    pub program_idx: u8,
    pub out_ata_idx: u8,
    pub amount_patch_offset: u16,
    pub writable_mask: u64,
    pub signer_mask: u64,
    pub account_indices: &'a [u8],
    pub ix_data: &'a [u8],
}

/// Parse the 16-byte `ExecuteArb` header and return `(header, remaining_bytes)`.
#[inline(always)]
pub fn parse_header(data: &[u8]) -> Result<(ArbHeader, &[u8]), ProgramError> {
    if data.len() < HEADER_LEN {
        return Err(ProgramError::InvalidInstructionData);
    }

    // SAFETY: `data.len() >= 16` was checked immediately above.
    let ptr = data.as_ptr();
    let disc = unsafe { *ptr };
    if disc != DISC_EXECUTE_ARB {
        return Err(ProgramError::InvalidInstructionData);
    }

    let start_ata_idx = unsafe { *ptr.add(1) };
    let tip_account_idx = unsafe { *ptr.add(2) };
    let num_hops = unsafe { *ptr.add(3) };
    if num_hops == 0 || (num_hops as usize) > MAX_HOPS {
        return Err(ProgramError::InvalidInstructionData);
    }

    let min_gross_profit_raw = u64::from_le_bytes(unsafe { *(ptr.add(4) as *const [u8; 8]) });
    let surplus_tip_bps = u16::from_le_bytes(unsafe { *(ptr.add(12) as *const [u8; 2]) });
    let system_program_idx = unsafe { *ptr.add(14) };
    let flags = unsafe { *ptr.add(15) };

    // SAFETY: `HEADER_LEN <= data.len()`.
    let rest = unsafe { data.get_unchecked(HEADER_LEN..) };

    Ok((
        ArbHeader {
            start_ata_idx,
            tip_account_idx,
            num_hops,
            min_gross_profit_raw,
            surplus_tip_bps,
            system_program_idx,
            flags,
        },
        rest,
    ))
}

/// Parse a single hop record from `buf` and return `(hop, remaining_bytes)`.
#[inline(always)]
pub fn parse_hop(buf: &[u8]) -> Result<(HopRecord<'_>, &[u8]), ProgramError> {
    if buf.len() < HOP_FIXED_PREFIX_LEN {
        return Err(ProgramError::InvalidInstructionData);
    }

    // SAFETY: `buf.len() >= 21` was checked immediately above.
    let ptr = buf.as_ptr();
    let program_idx = unsafe { *ptr };
    let out_ata_idx = unsafe { *ptr.add(1) };
    let amount_patch_offset = u16::from_le_bytes(unsafe { *(ptr.add(2) as *const [u8; 2]) });
    let writable_mask = u64::from_le_bytes(unsafe { *(ptr.add(4) as *const [u8; 8]) });
    let signer_mask = u64::from_le_bytes(unsafe { *(ptr.add(12) as *const [u8; 8]) });
    let acct_len = unsafe { *ptr.add(20) } as usize;

    if acct_len == 0 || acct_len > MAX_HOP_ACCOUNTS {
        return Err(ProgramError::InvalidInstructionData);
    }

    let accts_end = HOP_FIXED_PREFIX_LEN + acct_len;
    let ix_len_end = accts_end + 2;
    if buf.len() < ix_len_end {
        return Err(ProgramError::InvalidInstructionData);
    }

    // SAFETY: `accts_end + 2 <= buf.len()`.
    let account_indices = unsafe { buf.get_unchecked(HOP_FIXED_PREFIX_LEN..accts_end) };
    let ix_data_len =
        u16::from_le_bytes(unsafe { *(ptr.add(accts_end) as *const [u8; 2]) }) as usize;

    if ix_data_len > MAX_IX_DATA_LEN {
        return Err(ProgramError::InvalidInstructionData);
    }

    let hop_end = ix_len_end + ix_data_len;
    if buf.len() < hop_end {
        return Err(ProgramError::InvalidInstructionData);
    }

    // SAFETY: `ix_len_end <= hop_end <= buf.len()`.
    let ix_data = unsafe { buf.get_unchecked(ix_len_end..hop_end) };
    let rest = unsafe { buf.get_unchecked(hop_end..) };

    Ok((
        HopRecord {
            program_idx,
            out_ata_idx,
            amount_patch_offset,
            writable_mask,
            signer_mask,
            account_indices,
            ix_data,
        },
        rest,
    ))
}

/// Compute the capped surplus tip in lamports for a profitable WSOL arb.
#[inline(always)]
pub fn compute_surplus_tip(
    header: &ArbHeader,
    actual_gross: u64,
    payer_lamports: u64,
) -> u64 {
    if header.surplus_tip_bps == 0
        || header.surplus_tip_bps > MAX_SURPLUS_TIP_BPS
        || header.tip_account_idx == SENTINEL_NONE_U8
        || header.system_program_idx == SENTINEL_NONE_U8
        || (header.flags & FLAG_START_IS_WSOL) == 0
    {
        return 0;
    }

    let extra = actual_gross.saturating_sub(header.min_gross_profit_raw);
    let bps = header.surplus_tip_bps as u64;
    // Exact equivalent of `((extra as u128 * bps as u128) / 10_000) as u64` without pulling
    // 6 KB of 128-bit compiler_builtins division into the SBF binary.
    // Proof: extra = 10_000 * q + r (0 <= r < 10_000), bps <= 9_500 < 10_000 =>
    // floor((extra * bps) / 10_000) = q * bps + (r * bps) / 10_000 <= extra <= u64::MAX.
    let q = extra / BPS_DENOM;
    let r = extra % BPS_DENOM;
    let raw_tip = q * bps + (r * bps) / BPS_DENOM;
    let max_tip = payer_lamports.saturating_sub(MIN_PAYER_LAMPORTS);
    if raw_tip < max_tip {
        raw_tip
    } else {
        max_tip
    }
}
