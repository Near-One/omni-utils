# omni-utils

Small Rust utilities for NEAR smart contracts plus a derive macro crate.


> [!NOTE]
> In the future, this should be part of `near-plugins`.

## Contents

- `omni-utils`: helpers like `NearExpect` and `PromiseOrPromiseIndexOrValue`, plus a re-export of `ErrorDisplay`.
- `omni-utils-derive`: proc-macro derive for formatting enum errors (expects the enum to implement `AsRef<str>`).
- `contracts/call-proxy`: contract that lets whitelisted accounts call whitelisted methods of other contracts, attaching deposits from its own pre-funded balance (see below).

## Quick usage

```rust
use omni_utils::{ErrorDisplay, near_expect::NearExpect, promise::PromiseOrPromiseIndexOrValue};

#[derive(ErrorDisplay, strum::AsRefStr)]
enum MyError {
    BadInput(String),
}

fn handler(opt: Option<u64>) {
    let value = opt.near_expect("ERR_MISSING");
    PromiseOrPromiseIndexOrValue::Value(value).as_return();
}
```

## Call proxy contract

`contracts/call-proxy` works like NEAR function-call access keys, except that
the forwarded call can carry a deposit. Each whitelisted method has one of two
modes:

- `caller_pays`: the caller attaches the deposit to `call`.
- `subsidized`: attaching is optional. Whatever the caller doesn't attach is
  paid from the proxy's own balance, up to `max_deposit` per call and
  `allowance` in total. Each subsidy is deducted from `allowance`, also when
  the external call fails. Fund the proxy in advance with a plain NEAR
  transfer.

Methods:

- `new(dao)`: `dao` becomes super-admin and gets the `DAO` role.
- `add_permission(account_id, receiver_id, method_name, permission)` (DAO):
  allows `account_id` to call `method_name` on `receiver_id`. `permission` is
  `{"mode": "caller_pays"}` or
  `{"mode": "subsidized", "max_deposit": "<yocto>", "allowance": "<yocto>"}`.
  Calling it again replaces the permission, which is how the DAO tops up an
  allowance.
- `remove_permission(account_id, receiver_id, method_name)` and
  `remove_account(account_id)` (DAO): revoke one method or the whole account.
- `call(receiver_id, method_name, args, deposit?, gas?)` (payable): called by a
  whitelisted account. `args` are base64-encoded. `deposit` is the total
  forwarded to the receiver and defaults to the attached deposit; the proxy
  pays `deposit - attached`. The external call is made from the proxy's
  account and its result is returned. If it fails, NEAR refunds the whole
  deposit to the proxy, including the caller's attached part.
- `withdraw(receiver_id, amount)` (DAO): sends out available balance.
- Views: `get_permission`, `get_account_permissions`, `get_accounts`,
  `get_available_balance`.

`call` can be paused with the near-plugins `Pausable` API (key `"call"`), and
the contract is upgradable through near-plugins `Upgradable`.

### Release

Bump `version` in `contracts/call-proxy/Cargo.toml`, then push a matching
`call-proxy-v<version>` tag. The `Release Call Proxy` workflow builds the
contract reproducibly and attaches `call_proxy_release.wasm` and its
`checksums.sha256` to a GitHub release.
