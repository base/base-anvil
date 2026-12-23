//! REVM-backed [`PrecompileStorageProvider`] for Base native precompiles.
//!
//! Ported from `base/base` `crates/common/precompile-storage` (prior to PR #7065) so `base-anvil`
//! can continue executing Base's EVM-agnostic native precompiles on Foundry's REVM stack until
//! `base-anvil` migrates to upstream EVM2 Foundry.

use alloy_evm::precompiles::PrecompileInput;
use alloy_primitives::{Address, Log, LogData, U256};
use base_precompile_storage::{
    AccountInfo, BasePrecompileError, Bytecode, CheckpointStack, KECCAK256_GAS, KECCAK256_WORD_GAS,
    PrecompileError, PrecompileHalt, PrecompileOutput, PrecompileResult, PrecompileStatus,
    PrecompileStorageProvider, Result, StorageFeatures, validate_loaded_code_presence,
};
use revm::{
    context::journaled_state::{JournalCheckpoint, JournalLoadError, account::JournaledAccountTr},
    context_interface::cfg::GasParams,
    interpreter::gas::{Gas, LOG},
    precompile::{
        PrecompileError as RevmPrecompileError, PrecompileHalt as RevmPrecompileHalt,
        PrecompileOutput as RevmPrecompileOutput, PrecompileResult as RevmPrecompileResult,
        PrecompileStatus as RevmPrecompileStatus,
    },
    state::{AccountInfo as RevmAccountInfo, Bytecode as RevmBytecode},
};

fn account_info_from_revm(value: &RevmAccountInfo) -> AccountInfo {
    AccountInfo { balance: value.balance, nonce: value.nonce, code_hash: value.code_hash }
}

fn bytecode_from_revm(value: &RevmBytecode) -> Bytecode {
    value
        .eip7702_address()
        .map_or_else(|| Bytecode::Legacy(value.original_bytes()), Bytecode::Eip7702)
}

fn bytecode_to_revm(value: Bytecode) -> RevmBytecode {
    match value {
        Bytecode::Legacy(raw) => RevmBytecode::new_legacy(raw),
        Bytecode::Eip7702(delegate) => RevmBytecode::new_eip7702(delegate),
    }
}

fn map_journal_load_error<E: core::fmt::Display>(
    value: JournalLoadError<E>,
) -> BasePrecompileError {
    match value {
        JournalLoadError::DBError(e) => BasePrecompileError::Fatal(e.to_string()),
        JournalLoadError::ColdLoadSkipped => BasePrecompileError::OutOfGas,
    }
}

/// Converts a `base-precompile-storage` [`PrecompileResult`] into a `revm` [`RevmPrecompileResult`].
pub(crate) fn into_revm_precompile_result(result: PrecompileResult) -> RevmPrecompileResult {
    result.map(output_to_revm).map_err(error_to_revm)
}

fn output_to_revm(value: PrecompileOutput) -> RevmPrecompileOutput {
    RevmPrecompileOutput {
        status: status_to_revm(value.status),
        gas_used: value.gas_used,
        gas_refunded: value.gas_refunded,
        state_gas_used: value.state_gas_used,
        state_gas_spilled: value.state_gas_spilled,
        reservoir: value.reservoir,
        bytes: value.bytes,
    }
}

fn status_to_revm(value: PrecompileStatus) -> RevmPrecompileStatus {
    match value {
        PrecompileStatus::Success => RevmPrecompileStatus::Success,
        PrecompileStatus::Revert => RevmPrecompileStatus::Revert,
        PrecompileStatus::Halt(PrecompileHalt::OutOfGas) => {
            RevmPrecompileStatus::Halt(RevmPrecompileHalt::OutOfGas)
        }
    }
}

fn error_to_revm(value: PrecompileError) -> RevmPrecompileError {
    match value {
        PrecompileError::Fatal(msg) => RevmPrecompileError::Fatal(msg),
    }
}

/// Production [`PrecompileStorageProvider`] backed by a live REVM journal.
#[derive(Debug)]
pub(crate) struct EvmPrecompileStorageProvider<'a> {
    internals: alloy_evm::EvmInternals<'a>,
    caller: Address,
    call_value: U256,
    gas: Gas,
    gas_params: GasParams,
    is_static: bool,
    block_number: u64,
    timestamp: U256,
    chain_id: u64,
    beneficiary: Address,
    origin: Address,
    state_gas_used: u64,
    storage_features: StorageFeatures,
    checkpoints: CheckpointStack<JournalCheckpoint>,
}

impl<'a> EvmPrecompileStorageProvider<'a> {
    /// Consume a [`PrecompileInput`] and build the provider with fork-specific storage features.
    pub(crate) fn new_with_storage_features(
        input: PrecompileInput<'a>,
        gas_params: GasParams,
        storage_features: StorageFeatures,
    ) -> Self {
        let PrecompileInput { gas, caller, value, is_static, internals, .. } = input;

        let block_number = internals.block_env().number().to::<u64>();
        let timestamp = internals.block_env().timestamp();
        let chain_id = internals.chain_id();
        let beneficiary = internals.block_env().beneficiary();
        let origin = internals.tx_origin();

        Self {
            internals,
            caller,
            call_value: value,
            gas: Gas::new(gas),
            gas_params,
            is_static,
            block_number,
            timestamp,
            chain_id,
            beneficiary,
            origin,
            state_gas_used: 0,
            storage_features,
            checkpoints: CheckpointStack::default(),
        }
    }

    /// Admit an account read and charge its actual journal-reported price before invoking `read`.
    fn read_account(
        &mut self,
        address: Address,
        read: impl FnOnce(&mut dyn JournaledAccountTr) -> Result<()>,
    ) -> Result<()> {
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        let cold_cost = self.gas_params.cold_account_additional_cost();
        let mut account = self
            .internals
            .load_account_mut_skip_cold_load(address, self.gas.remaining() < cold_cost)
            .map_err(map_journal_load_error)?;
        if account.is_cold && !self.gas.record_regular_cost(cold_cost) {
            return Err(BasePrecompileError::OutOfGas);
        }
        read(account.data.as_mut())
    }
}

impl PrecompileStorageProvider for EvmPrecompileStorageProvider<'_> {
    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn timestamp(&self) -> U256 {
        self.timestamp
    }

    fn beneficiary(&self) -> Address {
        self.beneficiary
    }

    fn block_number(&self) -> u64 {
        self.block_number
    }

    fn origin(&self) -> Address {
        self.origin
    }

    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }

        let code_len = code.len();
        self.deduct_gas(self.gas_params.code_deposit_cost(code_len))?;

        let is_new_code = {
            let state_load = self
                .internals
                .load_account(address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            state_load.data.info.is_empty_code_hash()
        };

        if is_new_code {
            self.deduct_gas(self.gas_params.create_cost())?;
            let num_words = code_len.div_ceil(32) as u64;
            self.deduct_gas(
                KECCAK256_GAS.saturating_add(KECCAK256_WORD_GAS.saturating_mul(num_words)),
            )?;
        }

        self.internals
            .set_code(address, bytecode_to_revm(code))
            .map_err(|e| BasePrecompileError::Fatal(e.to_string()))
    }

    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        if self.storage_features.read_admission_enabled() {
            return self.read_account(address, |account| {
                f(&account_info_from_revm(&account.account().info));
                Ok(())
            });
        }
        let (info, is_cold) = {
            let state_load = self
                .internals
                .load_account(address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            (account_info_from_revm(&state_load.data.info), state_load.is_cold)
        };

        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&info);
        Ok(())
    }

    fn with_account_code(&mut self, address: Address, f: &mut dyn FnMut(&Bytecode)) -> Result<()> {
        if self.storage_features.read_admission_enabled() {
            return self.read_account(address, |account| {
                let expected_hash = *account.code_hash();
                let code = bytecode_from_revm(account.load_code().map_err(map_journal_load_error)?);
                validate_loaded_code_presence(expected_hash, &code)?;
                f(&code);
                Ok(())
            });
        }
        let (code, is_cold) = {
            let state_load = self
                .internals
                .load_account_code(address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            let expected_hash = *state_load.data.code_hash();
            let code = state_load.data.code().map(bytecode_from_revm).ok_or_else(|| {
                BasePrecompileError::Fatal(
                    "account code unavailable after successful EVM load".to_string(),
                )
            })?;
            validate_loaded_code_presence(expected_hash, &code)?;
            (code, state_load.is_cold)
        };

        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&code);
        Ok(())
    }

    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        let checkpoint = self.internals.checkpoint();
        let result = (|| {
            if self.storage_features.read_admission_enabled() {
                self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
                let cold_cost = self.gas_params.cold_storage_additional_cost();
                let skip_cold = self.gas.remaining() < cold_cost;
                let slot = self
                    .internals
                    .load_account_mut_skip_cold_load(address, skip_cold)
                    .map_err(map_journal_load_error)?
                    .sload(key, skip_cold)
                    .map_err(map_journal_load_error)?
                    .map(|slot| slot.present_value());
                if slot.is_cold {
                    self.deduct_gas(cold_cost)?;
                }
                return Ok(slot.data);
            }
            let s = self
                .internals
                .sload(address, key)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;

            self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
            if s.is_cold {
                self.deduct_gas(self.gas_params.cold_storage_additional_cost())?;
            }

            Ok(s.data)
        })();

        if result.is_ok() {
            self.internals.checkpoint_commit();
        } else {
            self.internals.checkpoint_revert(checkpoint);
        }

        result
    }

    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        Ok(self.internals.tload(address, key))
    }

    fn tload_unmetered(&mut self, address: Address, key: U256) -> Result<U256> {
        Ok(self.internals.tload(address, key))
    }

    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        if self.gas.remaining() <= self.gas_params.call_stipend() {
            return Err(BasePrecompileError::OutOfGas);
        }
        let checkpoint = self.internals.checkpoint();
        let result = (|| {
            let s = self
                .internals
                .sstore(address, key, value)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;

            self.deduct_gas(self.gas_params.sstore_static_gas())?;
            self.deduct_gas(self.gas_params.sstore_dynamic_gas(true, &s.data, s.is_cold))?;
            self.refund_gas(self.gas_params.sstore_refund(true, &s.data));

            Ok(())
        })();

        if result.is_ok() {
            self.internals.checkpoint_commit();
        } else {
            self.internals.checkpoint_revert(checkpoint);
        }

        result
    }

    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        self.internals.tstore(address, key, value);
        Ok(())
    }

    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        let cost =
            LOG + self.gas_params.log_cost(event.topics().len() as u8, event.data.len() as u64);
        self.deduct_gas(cost)?;
        self.internals.log(Log { address, data: event });
        Ok(())
    }

    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        if !self.gas.record_regular_cost(gas) {
            return Err(BasePrecompileError::OutOfGas);
        }
        Ok(())
    }

    fn deduct_state_gas(&mut self, gas: u64) -> Result<()> {
        self.deduct_gas(gas)?;
        self.state_gas_used = self.state_gas_used.saturating_add(gas);
        Ok(())
    }

    fn refund_gas(&mut self, gas: i64) {
        self.gas.record_refund(gas);
    }

    fn gas_limit(&self) -> u64 {
        self.gas.limit()
    }

    fn gas_used(&self) -> u64 {
        self.gas.total_gas_spent()
    }

    fn state_gas_used(&self) -> u64 {
        self.state_gas_used
    }

    fn gas_refunded(&self) -> i64 {
        self.gas.refunded()
    }

    fn reservoir(&self) -> u64 {
        0
    }

    fn storage_features(&self) -> StorageFeatures {
        self.storage_features
    }

    fn is_static(&self) -> bool {
        self.is_static
    }

    fn call_value(&self) -> U256 {
        self.call_value
    }

    fn caller(&self) -> Address {
        self.caller
    }

    fn replace_caller(&mut self, caller: Address) -> Address {
        core::mem::replace(&mut self.caller, caller)
    }

    fn checkpoint(&mut self) {
        self.checkpoints.push(self.internals.checkpoint());
    }

    fn checkpoint_commit(&mut self) {
        self.checkpoints.pop();
        self.internals.checkpoint_commit();
    }

    fn checkpoint_revert(&mut self) {
        self.internals.checkpoint_revert(self.checkpoints.pop());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Bytes, KECCAK256_EMPTY, address};

    #[test]
    fn keccak_gas_matches_revm() {
        assert_eq!(KECCAK256_GAS, revm::interpreter::gas::KECCAK256);
        assert_eq!(KECCAK256_WORD_GAS, revm::interpreter::gas::KECCAK256WORD);
    }

    #[test]
    fn precompile_output_conversion_is_field_exact() {
        let base = PrecompileOutput {
            status: PrecompileStatus::Success,
            gas_used: 500,
            gas_refunded: 200,
            state_gas_used: 30,
            state_gas_spilled: 20,
            reservoir: 10,
            bytes: Bytes::from_static(&[1, 2, 3]),
        };
        let revm = output_to_revm(base.clone());
        assert_eq!(revm.gas_used, 500);
        assert_eq!(revm.gas_refunded, 200);
        assert_eq!(revm.state_gas_used, 30);
        assert_eq!(revm.state_gas_spilled, 20);
        assert_eq!(revm.reservoir, 10);
        assert_eq!(revm.bytes, base.bytes);
        assert!(revm.is_success());
    }

    #[test]
    fn account_info_and_bytecode_round_trip() {
        let revm = RevmAccountInfo {
            balance: U256::from(42u64),
            nonce: 7,
            code_hash: KECCAK256_EMPTY,
            code: None,
            ..RevmAccountInfo::default()
        };
        let base = account_info_from_revm(&revm);
        assert_eq!(base.balance, U256::from(42u64));
        assert_eq!(base.nonce, 7);
        assert!(base.is_empty_code_hash());

        let delegate = address!("0x00000000000000000000000000000000000000dd");
        for revm in [
            RevmBytecode::default(),
            RevmBytecode::new_legacy(Bytes::from_static(&[0xef])),
            RevmBytecode::new_raw(Bytes::from_static(&[0x60, 0x00])),
            RevmBytecode::new_eip7702(delegate),
        ] {
            let base = bytecode_from_revm(&revm);
            assert_eq!(base.original_bytes(), revm.original_bytes());
            assert_eq!(base.hash_slow(), revm.hash_slow());
            assert_eq!(base.len(), revm.len());

            let back = bytecode_to_revm(base);
            assert_eq!(back.original_bytes(), revm.original_bytes());
            assert_eq!(back.kind(), revm.kind());
        }
    }
}
