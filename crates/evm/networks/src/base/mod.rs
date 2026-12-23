//! REVM precompile installers for Base native precompiles.
//!
//! Bridges `base-common-precompiles`'s EVM-agnostic storage/dispatch entry points into Foundry's
//! `alloy_evm::precompiles::PrecompilesMap` using [`storage::EvmPrecompileStorageProvider`].

mod storage;

use alloy_evm::precompiles::{DynPrecompile, PrecompileLookup, PrecompilesMap};
use alloy_primitives::Address;
use base_common_chains::BaseUpgrade;
use base_common_precompiles::{
    ActivationAdminConfig, ActivationRegistry, ActivationRegistryStorage, B20AssetPrecompile,
    B20Factory, B20FactoryStorage, B20StablecoinPrecompile, B20Variant, NonceManager,
    NonceManagerStorage, NoopPrecompileCallObserver, PolicyRegistryPrecompile,
    PolicyRegistryStorage, PrecompileCallObserver, PrecompileCallRecorder, TxContext,
    TxContextStorage, UpgradeGatedStorageFeatures,
};
use base_precompile_storage::StorageCtx;
use revm::{context_interface::cfg::GasParams, precompile::PrecompileId};
use storage::{EvmPrecompileStorageProvider, into_revm_precompile_result};

macro_rules! base_precompile {
    ($id:expr, storage_features: $storage_features:expr, |$ctx:ident, $calldata:ident| $impl:expr $(,)?) => {
        base_precompile!(
            $id,
            storage_features: $storage_features,
            min_gas: 0,
            |$ctx, $calldata| $impl
        )
    };
    ($id:expr, storage_features: $storage_features:expr, min_gas: $min_gas:expr, |$ctx:ident, $calldata:ident| $impl:expr $(,)?) => {{
        DynPrecompile::new_stateful(PrecompileId::Custom($id.into()), move |input| {
            let $calldata: &[u8] = input.data;
            into_revm_precompile_result(StorageCtx::enter_direct_call(
                input.is_direct_call(),
                input.gas,
                $min_gas,
                || {
                    EvmPrecompileStorageProvider::new_with_storage_features(
                        input,
                        GasParams::default(),
                        $storage_features,
                    )
                },
                |$ctx| $impl,
            ))
        })
    }};
}

/// Dynamic Beryl precompile lookup for B-20 token addresses.
#[derive(Debug, Clone)]
struct BerylLookup<O> {
    observer: O,
    upgrade: BaseUpgrade,
}

impl<O> PrecompileLookup for BerylLookup<O>
where
    O: PrecompileCallObserver,
{
    fn lookup(&self, address: &Address) -> Option<DynPrecompile> {
        let storage_features = UpgradeGatedStorageFeatures::from_upgrade(self.upgrade);
        let min_gas = PrecompileCallRecorder::<O>::call_base_gas(self.upgrade);
        let token_address = *address;
        let upgrade = self.upgrade;
        let observer = self.observer.clone();
        match B20Variant::from_address(token_address)? {
            B20Variant::Stablecoin => Some(base_precompile!(
                B20StablecoinPrecompile::ID,
                storage_features: storage_features,
                min_gas: min_gas,
                |ctx, calldata| B20StablecoinPrecompile::run(
                    ctx,
                    calldata,
                    token_address,
                    upgrade,
                    observer.clone(),
                )
            )),
            B20Variant::Asset => Some(base_precompile!(
                B20AssetPrecompile::ID,
                storage_features: storage_features,
                min_gas: min_gas,
                |ctx, calldata| B20AssetPrecompile::run(
                    ctx,
                    calldata,
                    token_address,
                    upgrade,
                    observer.clone(),
                )
            )),
        }
    }
}

/// Installs all Base native precompiles and the B-20 prefix lookup into `precompiles` for
/// `upgrade`.
pub(crate) fn install_precompiles(
    precompiles: &mut PrecompilesMap,
    upgrade: BaseUpgrade,
    admin: Option<Address>,
) {
    let storage_features = UpgradeGatedStorageFeatures::from_upgrade(upgrade);
    let min_gas = PrecompileCallRecorder::<NoopPrecompileCallObserver>::call_base_gas(upgrade);
    let admin_config = ActivationAdminConfig::state_backed(admin);

    let b20_factory = base_precompile!(
        B20Factory::ID,
        storage_features: storage_features,
        min_gas: min_gas,
        |ctx, calldata| B20FactoryStorage::new(ctx).dispatch_with_observer(
            ctx,
            calldata,
            upgrade,
            NoopPrecompileCallObserver,
        )
    );
    let policy_registry = base_precompile!(
        PolicyRegistryPrecompile::ID,
        storage_features: storage_features,
        min_gas: min_gas,
        |ctx, calldata| PolicyRegistryStorage::new(ctx).dispatch_with_observer(
            ctx,
            calldata,
            upgrade,
            NoopPrecompileCallObserver,
        )
    );
    let activation_registry = base_precompile!(
        ActivationRegistry::ID,
        storage_features: storage_features,
        min_gas: min_gas,
        |ctx, calldata| ActivationRegistryStorage::new(ctx).dispatch_with_observer(
            ctx,
            calldata,
            admin_config,
            upgrade,
            NoopPrecompileCallObserver,
        )
    );
    let tx_context = base_precompile!(
        TxContext::ID,
        storage_features: storage_features,
        |ctx, calldata| TxContextStorage::new(ctx).dispatch(ctx, calldata)
    );
    let nonce_manager = base_precompile!(
        NonceManager::ID,
        storage_features: storage_features,
        |ctx, calldata| NonceManagerStorage::new(ctx).dispatch(ctx, calldata)
    );

    precompiles.extend_precompiles([
        (B20FactoryStorage::ADDRESS, b20_factory),
        (PolicyRegistryStorage::ADDRESS, policy_registry),
        (ActivationRegistryStorage::ADDRESS, activation_registry),
        (TxContextStorage::ADDRESS, tx_context),
        (NonceManagerStorage::ADDRESS, nonce_manager),
    ]);
    precompiles
        .set_precompile_lookup(BerylLookup { observer: NoopPrecompileCallObserver, upgrade });
}

#[cfg(test)]
mod tests {
    use super::*;
    use revm::precompile::Precompiles;

    #[test]
    fn install_registers_all_base_singletons() {
        let mut precompiles = PrecompilesMap::from_static(Precompiles::osaka());
        install_precompiles(&mut precompiles, BaseUpgrade::Denim, Some(Address::repeat_byte(0x11)));

        assert!(precompiles.get(&B20FactoryStorage::ADDRESS).is_some());
        assert!(precompiles.get(&PolicyRegistryStorage::ADDRESS).is_some());
        assert!(precompiles.get(&ActivationRegistryStorage::ADDRESS).is_some());
        assert!(precompiles.get(&TxContextStorage::ADDRESS).is_some());
        assert!(precompiles.get(&NonceManagerStorage::ADDRESS).is_some());
    }
}
