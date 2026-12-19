# `sol-arb-exec`

Ultra-minimal `no_std`, `no_allocator` [Pinocchio](https://github.com/anza-xyz/pinocchio) Solana SBF on-chain atomic backrun & multi-DEX arbitrage executor.

* **Mainnet Program ID:** `22mZSsRYNoz82PhesZwkdgKpWjqbcyNwqyvCqvHAaCMN`
* **Execution Policy:** Strictly atomic **backrun-only** cross-venue arbitrage (zero frontrunning, zero sandwiching).
* **Companion Off-Chain Engine (Private):** Low-latency Rust quoting & routing engine covering 15 Solana DEX venues (Prop AMMs, CLMM, DLMM, DAMM v2, CPMM, CLOB, PumpSwap), `0.00 bps` flash-loan framing, and Amsterdam co-located ShredStream/gRPC ingest.

---

## Architecture & Key Properties

1. **Zero-Heap `no_std` Pinocchio Entrypoint (`src/lib.rs`)**
   * Uses `pinocchio` (`no_allocator!()`, `nostd_panic_handler!()`) with stack-bounded buffers cleanly separated from SBF's 4,096-byte stack frame limit.
   * Pre-validates signer authority, header fields, and every hop account index before issuing any CPI (fail-fast CU efficiency).
2. **Compact Zero-Copy Binary Wire Protocol (`src/wire.rs`)**
   * Fixed 16-byte `ExecuteArb` header (`0x01` discriminator) + 1 to 4 sequential DEX CPI hop records (`MAX_HOPS = 4`, `MAX_HOP_ACCOUNTS = 64`, `MAX_IX_DATA_LEN = 512`).
   * **Dynamic Hop-to-Hop Amount Patching:** Measures the exact SPL Token / Token-2022 ATA output delta (`offset 64`, `u64`) of hop `i - 1` and patches the exact input-amount byte offset (`amount_patch_offset`) of hop `i` in-place prior to CPI — eliminating intermediate dust and stale-quote slippage reverts on multi-hop backruns.
3. **Strict Atomic Profit Guard (`ProgramError::Custom(1)`)**
   * Reads `pre_start` from `start_ata` before hop 0 and `post_start` after the final hop.
   * Reverts atomically with `ERR_PROFIT_BELOW_MIN (Custom: 1)` whenever `post_start < pre_start + min_gross_profit_raw`.
4. **Optional Dynamic Surplus Tipping**
   * When `FLAG_START_IS_WSOL` is set and a tip account is provided, computes `surplus_tip = (profit * surplus_tip_bps) / 10_000` (capped at `95.00%` / `9,500 bps`) and transfers native SOL via System Program CPI while guaranteeing `>= 0.01 SOL` (`10_000_000` lamports) remains in the payer account.

---

## Custom Error Codes

| Code | Constant | Meaning |
| :--- | :--- | :--- |
| `1` | `ERR_PROFIT_BELOW_MIN` | `post_start < pre_start + min_gross_profit_raw` |
| `2` | `ERR_UNAUTHORIZED_SIGNER` | `accounts[0]` is not a transaction signer |
| `3` | `ERR_ACCOUNT_INDEX_OOB` | Account index `>= accounts.len()` |
| `4` | `ERR_INVALID_TOKEN_ACCOUNT` | Token account not owned by SPL Token / Token-2022 or `len < 72` |
| `5` | `ERR_ZERO_PREV_HOP_DELTA` | Dynamic hop patching requested with `prev_hop_delta == 0` |
| `6` | `ERR_PATCH_OFFSET_OOB` | `amount_patch_offset + 8 > ix_data_len` |

---

## Build & SBF Integration Tests

The program includes full [Mollusk SVM](https://github.com/anza-xyz/mollusk) SBF integration tests (`tests/sbf_integration.rs`) validating multi-hop CPI execution, dynamic output-delta patching, Token-2022 accounts, atomic `Custom(1)` profit reverts, and surplus tipping reserve invariants.

```bash
# Build Solana SBF binary
cargo build-sbf

# Run Mollusk SVM integration test suite
SBF_OUT_DIR=target/deploy cargo test
```
