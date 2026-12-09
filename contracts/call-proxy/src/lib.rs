//! Call proxy: lets whitelisted accounts call whitelisted methods of external
//! contracts on behalf of this contract.
//!
//! It works like NEAR function-call access keys, with one difference: a
//! function-call key can't attach a deposit, while this contract can forward
//! one. Each whitelisted method has one of two modes:
//!
//! - `CallerPays`: the caller attaches the deposit to `call`.
//! - `Subsidized`: attaching is optional; whatever the caller doesn't attach
//!   is paid from this contract's balance (funded in advance), up to a
//!   per-call limit and a total allowance.
//!
//! The `DAO` role manages the whitelist. Each entry allows one account (the
//! predecessor of `call`) to call one method of one receiver. Anyone can fund
//! the contract with a plain NEAR transfer.

use std::collections::BTreeMap;

use near_plugins::{
    AccessControlRole, AccessControllable, Pausable, Upgradable, access_control,
    access_control_any, pause,
};
use near_sdk::borsh::BorshDeserialize;
use near_sdk::json_types::Base64VecU8;
use near_sdk::serde_json::json;
use near_sdk::store::IterableMap;
use near_sdk::{
    AccountId, BorshStorageKey, Gas, GasWeight, NearToken, PanicOnDefault, Promise, env, near,
    require,
};

const DEFAULT_PAGE_LIMIT: u32 = 100;

#[derive(AccessControlRole, Copy, Clone)]
#[near(serializers = [json])]
pub enum Role {
    /// Manages the whitelist and the funds.
    DAO,
    PauseManager,
    UnpauseManager,
    UpgradableCodeStager,
    UpgradableCodeDeployer,
}

#[derive(BorshStorageKey)]
#[near]
enum StorageKey {
    Permissions,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[near(serializers = [json, borsh])]
pub struct MethodKey {
    pub receiver_id: AccountId,
    pub method_name: String,
}

/// How the deposit of a whitelisted method is paid.
#[derive(Debug, Clone, PartialEq, Eq)]
#[near(serializers = [json, borsh])]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MethodPermission {
    /// The caller attaches the whole deposit.
    CallerPays,
    /// The contract pays the part of the deposit the caller doesn't attach,
    /// at most `max_deposit` per call and `allowance` in total. Each subsidy
    /// is deducted from `allowance`, also when the external call fails.
    Subsidized {
        max_deposit: NearToken,
        allowance: NearToken,
    },
}

#[derive(Debug, Clone)]
#[near(serializers = [json])]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum CallProxyEvent {
    PermissionAdded {
        account_id: AccountId,
        receiver_id: AccountId,
        method_name: String,
        permission: MethodPermission,
    },
    PermissionRemoved {
        account_id: AccountId,
        receiver_id: AccountId,
        method_name: String,
    },
    AccountRemoved {
        account_id: AccountId,
    },
    ProxyCall {
        account_id: AccountId,
        receiver_id: AccountId,
        method_name: String,
        attached: NearToken,
        subsidy: NearToken,
        /// Allowance left after this call; `None` for `CallerPays` methods.
        remaining_allowance: Option<NearToken>,
    },
    Withdraw {
        receiver_id: AccountId,
        amount: NearToken,
    },
}

impl CallProxyEvent {
    pub fn emit(&self) {
        let mut event = json!(self);
        event["standard"] = json!("call-proxy");
        event["version"] = json!("1.0.0");
        env::log_str(&format!("EVENT_JSON:{event}"));
    }
}

#[access_control(role_type(Role))]
#[derive(PanicOnDefault, Pausable, Upgradable)]
#[pausable(
    pause_roles(Role::DAO, Role::PauseManager),
    unpause_roles(Role::DAO, Role::UnpauseManager)
)]
#[upgradable(access_control_roles(
    code_stagers(Role::UpgradableCodeStager, Role::DAO),
    code_deployers(Role::UpgradableCodeDeployer, Role::DAO),
    duration_initializers(Role::DAO),
    duration_update_stagers(Role::DAO),
    duration_update_appliers(Role::DAO),
))]
#[near(contract_state)]
pub struct CallProxy {
    /// Whitelisted methods per calling account.
    permissions: IterableMap<AccountId, BTreeMap<MethodKey, MethodPermission>>,
}

#[near]
impl CallProxy {
    /// `dao` becomes super-admin and gets the `DAO` role.
    #[init]
    pub fn new(dao: AccountId) -> Self {
        let mut contract = Self {
            permissions: IterableMap::new(StorageKey::Permissions),
        };

        require!(
            contract.acl_init_super_admin(dao.clone()),
            "Failed to initialize super admin"
        );
        contract
            .acl_get_or_init()
            .grant_role_unchecked(Role::DAO, &dao);

        contract
    }

    /// Calls `method_name` on `receiver_id` from this contract's account. The
    /// predecessor must be whitelisted for that method.
    ///
    /// `deposit` is the total deposit forwarded to the receiver and defaults
    /// to the attached deposit. The part that isn't attached is paid by this
    /// contract, which only `Subsidized` methods allow, up to their
    /// `max_deposit` and remaining `allowance`. If the external call fails,
    /// NEAR refunds the whole deposit to this contract, including the
    /// caller's attached part.
    ///
    /// `gas` is the static gas for the call; all remaining gas is attached on
    /// top of it. The result of the external call is returned to the caller.
    #[payable]
    #[pause(except(roles(Role::DAO)))]
    pub fn call(
        &mut self,
        receiver_id: AccountId,
        method_name: String,
        args: Base64VecU8,
        deposit: Option<NearToken>,
        gas: Option<Gas>,
    ) -> Promise {
        require!(
            receiver_id != env::current_account_id(),
            "Receiver can't be the proxy itself"
        );
        let account_id = env::predecessor_account_id();
        let attached = env::attached_deposit();
        let deposit = deposit.unwrap_or(attached);
        let subsidy = deposit
            .checked_sub(attached)
            .unwrap_or_else(|| env::panic_str("Deposit is less than the attached deposit"));
        // The attached deposit is already part of the balance.
        let available_balance = self.get_available_balance();

        let key = MethodKey {
            receiver_id,
            method_name,
        };
        let permission = self
            .permissions
            .get(&account_id)
            .and_then(|methods| methods.get(&key))
            .cloned()
            .unwrap_or_else(|| env::panic_str("Method is not whitelisted for the predecessor"));

        let remaining_allowance = match permission {
            MethodPermission::CallerPays => {
                require!(
                    subsidy.is_zero(),
                    "Method is not subsidized: attach the whole deposit"
                );
                None
            }
            MethodPermission::Subsidized {
                max_deposit,
                allowance,
            } => {
                require!(
                    subsidy <= max_deposit,
                    "Subsidy exceeds the method's max_deposit"
                );
                let remaining = allowance
                    .checked_sub(subsidy)
                    .unwrap_or_else(|| env::panic_str("Subsidy exceeds the remaining allowance"));
                require!(deposit <= available_balance, "Not enough available balance");
                // Only write the account's permissions back when they change.
                if !subsidy.is_zero() {
                    self.set_allowance(&account_id, &key, remaining);
                }
                Some(remaining)
            }
        };

        let MethodKey {
            receiver_id,
            method_name,
        } = key;

        CallProxyEvent::ProxyCall {
            account_id,
            receiver_id: receiver_id.clone(),
            method_name: method_name.clone(),
            attached,
            subsidy,
            remaining_allowance,
        }
        .emit();

        Promise::new(receiver_id).function_call_weight(
            method_name,
            args,
            deposit,
            gas.unwrap_or(Gas::from_gas(0)),
            GasWeight(1),
        )
    }

    /// Allows `account_id` to call `method_name` on `receiver_id`, or updates
    /// the permission if it is already allowed.
    ///
    /// Example args allowing `alice.near` to call `storage_deposit` on
    /// `token.near` with a subsidy of at most 0.1 NEAR per call and 1 NEAR in
    /// total (amounts in yoctoNEAR):
    ///
    /// ```json
    /// {
    ///   "account_id": "alice.near",
    ///   "receiver_id": "token.near",
    ///   "method_name": "storage_deposit",
    ///   "permission": {
    ///     "mode": "subsidized",
    ///     "max_deposit": "100000000000000000000000",
    ///     "allowance": "1000000000000000000000000"
    ///   }
    /// }
    /// ```
    #[access_control_any(roles(Role::DAO))]
    pub fn add_permission(
        &mut self,
        account_id: AccountId,
        receiver_id: AccountId,
        method_name: String,
        permission: MethodPermission,
    ) {
        // A call from this contract to itself passes `#[private]` checks, e.g.
        // near-plugins' `acl_init_super_admin`, which makes any account
        // super-admin once there are none left.
        require!(
            receiver_id != env::current_account_id(),
            "Receiver can't be the proxy itself"
        );

        self.permissions
            .entry(account_id.clone())
            .or_default()
            .insert(
                MethodKey {
                    receiver_id: receiver_id.clone(),
                    method_name: method_name.clone(),
                },
                permission.clone(),
            );

        CallProxyEvent::PermissionAdded {
            account_id,
            receiver_id,
            method_name,
            permission,
        }
        .emit();
    }

    /// Removes one method from `account_id`'s whitelist. The account is
    /// removed once it has no methods left.
    #[access_control_any(roles(Role::DAO))]
    pub fn remove_permission(
        &mut self,
        account_id: AccountId,
        receiver_id: AccountId,
        method_name: String,
    ) {
        let methods = self
            .permissions
            .get_mut(&account_id)
            .unwrap_or_else(|| env::panic_str("Account is not whitelisted"));
        let key = MethodKey {
            receiver_id,
            method_name,
        };
        require!(
            methods.remove(&key).is_some(),
            "Method is not whitelisted for the account"
        );
        if methods.is_empty() {
            self.permissions.remove(&account_id);
        }

        CallProxyEvent::PermissionRemoved {
            account_id,
            receiver_id: key.receiver_id,
            method_name: key.method_name,
        }
        .emit();
    }

    /// Removes `account_id` with all its methods.
    #[access_control_any(roles(Role::DAO))]
    pub fn remove_account(&mut self, account_id: AccountId) {
        require!(
            self.permissions.remove(&account_id).is_some(),
            "Account is not whitelisted"
        );

        CallProxyEvent::AccountRemoved { account_id }.emit();
    }

    /// Sends `amount` of the available balance to `receiver_id`.
    #[access_control_any(roles(Role::DAO))]
    pub fn withdraw(&mut self, receiver_id: AccountId, amount: NearToken) -> Promise {
        require!(
            amount <= self.get_available_balance(),
            "Not enough available balance"
        );

        CallProxyEvent::Withdraw {
            receiver_id: receiver_id.clone(),
            amount,
        }
        .emit();

        Promise::new(receiver_id).transfer(amount)
    }

    pub fn get_permission(
        &self,
        account_id: AccountId,
        receiver_id: AccountId,
        method_name: String,
    ) -> Option<MethodPermission> {
        self.permissions
            .get(&account_id)?
            .get(&MethodKey {
                receiver_id,
                method_name,
            })
            .cloned()
    }

    pub fn get_account_permissions(
        &self,
        account_id: AccountId,
    ) -> Vec<(MethodKey, MethodPermission)> {
        self.permissions
            .get(&account_id)
            .map(|methods| {
                methods
                    .iter()
                    .map(|(key, permission)| (key.clone(), permission.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn get_accounts(&self, from_index: Option<u32>, limit: Option<u32>) -> Vec<AccountId> {
        self.permissions
            .keys()
            .skip(usize::try_from(from_index.unwrap_or(0)).unwrap_or(usize::MAX))
            .take(usize::try_from(limit.unwrap_or(DEFAULT_PAGE_LIMIT)).unwrap_or(usize::MAX))
            .cloned()
            .collect()
    }

    /// Balance that can be spent on subsidies or withdrawn: the account
    /// balance minus what is locked for storage.
    pub fn get_available_balance(&self) -> NearToken {
        let storage_cost = env::storage_byte_cost().saturating_mul(env::storage_usage().into());
        env::account_balance().saturating_sub(storage_cost)
    }
}

impl CallProxy {
    fn set_allowance(&mut self, account_id: &AccountId, key: &MethodKey, remaining: NearToken) {
        if let Some(MethodPermission::Subsidized { allowance, .. }) = self
            .permissions
            .get_mut(account_id)
            .and_then(|methods| methods.get_mut(key))
        {
            *allowance = remaining;
        }
    }
}
