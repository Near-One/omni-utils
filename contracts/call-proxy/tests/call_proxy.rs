use near_api::signer::generate_secret_key;
use near_api::types::Data;
use near_api::types::transaction::result::ExecutionFinalResult;
use near_api::{Account, AccountId, Contract, NearToken, NetworkConfig, Signer, Tokens};
use near_sandbox::Sandbox;
use near_sandbox::config::{DEFAULT_GENESIS_ACCOUNT, DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY};
use near_sdk::json_types::Base64VecU8;
use near_sdk::serde_json::{self, Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::sync::OnceCell;

fn build_wasm(path: &str, target_dir: &str) -> Vec<u8> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .expect("canonicalize manifest dir");
    let manifest_path = manifest_dir.join(path);
    let sub_target = manifest_dir.join(format!("target/{target_dir}"));

    let artifact = cargo_near_build::build(cargo_near_build::BuildOpts {
        manifest_path: Some(
            cargo_near_build::camino::Utf8PathBuf::from_path_buf(manifest_path)
                .expect("camino PathBuf from path"),
        ),
        override_cargo_target_dir: Some(sub_target.to_string_lossy().to_string()),
        ..Default::default()
    })
    .unwrap_or_else(|err| panic!("building contract from {path}: {err:?}"));

    std::fs::read(&artifact.path).unwrap()
}

static PROXY_WASM: LazyLock<Vec<u8>> =
    LazyLock::new(|| build_wasm("Cargo.toml", "call-proxy-build"));

static RECEIVER_WASM: LazyLock<Vec<u8>> = LazyLock::new(|| {
    build_wasm(
        "tests/receiver-contract/Cargo.toml",
        "receiver-contract-build",
    )
});

struct TestEnv {
    _sandbox: Sandbox,
    network: NetworkConfig,
    root_signer: Arc<Signer>,
    counter: AtomicUsize,
}

static ENV: OnceCell<TestEnv> = OnceCell::const_new();

async fn get_env() -> &'static TestEnv {
    ENV.get_or_init(|| async {
        // Force WASM builds before starting sandbox
        let _ = &*PROXY_WASM;
        let _ = &*RECEIVER_WASM;

        let sandbox = Sandbox::start_sandbox()
            .await
            .expect("Failed to start sandbox");
        let network = NetworkConfig::from_rpc_url("sandbox", sandbox.rpc_addr.parse().unwrap());
        let root_signer =
            Signer::from_secret_key(DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.parse().unwrap()).unwrap();

        TestEnv {
            _sandbox: sandbox,
            network,
            root_signer,
            counter: AtomicUsize::new(0),
        }
    })
    .await
}

/// Create a funded sub-account with its own key pair. Returns (account_id, signer).
async fn create_account(env: &TestEnv, near_amount: u128) -> (AccountId, Arc<Signer>) {
    let n = env.counter.fetch_add(1, Ordering::SeqCst);
    let account_id: AccountId = format!("{n}.{DEFAULT_GENESIS_ACCOUNT}").parse().unwrap();
    let secret_key = generate_secret_key().unwrap();
    let signer = Signer::from_secret_key(secret_key.clone()).unwrap();

    Account::create_account(account_id.clone())
        .fund_myself(
            DEFAULT_GENESIS_ACCOUNT.to_owned(),
            NearToken::from_near(near_amount),
        )
        .with_public_key(secret_key.public_key())
        .with_signer(env.root_signer.clone())
        .send_to(&env.network)
        .await
        .expect("Failed to create account")
        .assert_success();

    (account_id, signer)
}

async fn deploy(
    env: &TestEnv,
    code: &[u8],
    near_amount: u128,
    init_args: Value,
) -> (AccountId, Arc<Signer>) {
    let (account_id, signer) = create_account(env, near_amount).await;

    Contract::deploy(account_id.clone())
        .use_code(code.to_vec())
        .with_init_call("new", init_args)
        .unwrap()
        .with_signer(signer.clone())
        .send_to(&env.network)
        .await
        .expect("Failed to deploy contract")
        .assert_success();

    (account_id, signer)
}

struct Setup {
    proxy: AccountId,
    receiver: AccountId,
    dao: (AccountId, Arc<Signer>),
    caller: (AccountId, Arc<Signer>),
}

/// Deploys a proxy funded with 50 NEAR and a receiver. Nothing is whitelisted
/// yet.
async fn setup(env: &TestEnv) -> Setup {
    let dao = create_account(env, 10).await;
    let caller = create_account(env, 10).await;
    let (proxy, _) = deploy(env, &PROXY_WASM, 50, json!({ "dao": dao.0 })).await;
    let (receiver, _) = deploy(env, &RECEIVER_WASM, 10, json!({})).await;

    Setup {
        proxy,
        receiver,
        dao,
        caller,
    }
}

async fn send(
    env: &TestEnv,
    signer: &(AccountId, Arc<Signer>),
    contract: &AccountId,
    method: &str,
    args: Value,
) -> ExecutionFinalResult {
    send_with_deposit(
        env,
        signer,
        contract,
        method,
        args,
        NearToken::from_yoctonear(0),
    )
    .await
}

async fn send_with_deposit(
    env: &TestEnv,
    (signer_id, signer): &(AccountId, Arc<Signer>),
    contract: &AccountId,
    method: &str,
    args: Value,
    deposit: NearToken,
) -> ExecutionFinalResult {
    Contract(contract.clone())
        .call_function(method, args)
        .transaction()
        .deposit(deposit)
        .max_gas()
        .with_signer(signer_id.clone(), signer.clone())
        .send_to(&env.network)
        .await
        .expect("Failed to send transaction")
        .into_full()
        .expect("Transaction should be final")
}

async fn view<T: near_sdk::serde::de::DeserializeOwned + Send + Sync>(
    env: &TestEnv,
    contract: &AccountId,
    method: &str,
    args: Value,
) -> T {
    let data: Data<T> = Contract(contract.clone())
        .call_function(method, args)
        .read_only()
        .fetch_from(&env.network)
        .await
        .expect("Failed to call view method");
    data.data
}

fn caller_pays() -> Value {
    json!({ "mode": "caller_pays" })
}

/// Subsidized with an allowance large enough to never run out.
fn subsidized(max_deposit: NearToken) -> Value {
    subsidized_with_allowance(max_deposit, NearToken::from_near(1_000))
}

fn subsidized_with_allowance(max_deposit: NearToken, allowance: NearToken) -> Value {
    json!({ "mode": "subsidized", "max_deposit": max_deposit, "allowance": allowance })
}

/// Data of the `proxy_call` event logged by the transaction.
fn proxy_call_event(result: &ExecutionFinalResult) -> Value {
    result
        .logs()
        .into_iter()
        .filter_map(|log| log.strip_prefix("EVENT_JSON:"))
        .map(|log| serde_json::from_str::<Value>(log).unwrap())
        .find(|event| event["event"] == "proxy_call")
        .expect("proxy_call event should be logged")["data"]
        .clone()
}

/// Asserts the transaction failed with a panic message containing `msg`.
fn assert_fails_with(result: &ExecutionFinalResult, msg: &str) {
    assert!(result.is_failure(), "Expected failure with {msg:?}");
    let error = format!("{result:?}");
    assert!(error.contains(msg), "Expected {msg:?} in {error}");
}

/// Whitelists the receiver's `method` for `account_id`.
async fn add_permission(
    env: &TestEnv,
    s: &Setup,
    account_id: &AccountId,
    method: &str,
    permission: Value,
) {
    send(
        env,
        &s.dao,
        &s.proxy,
        "add_permission",
        json!({
            "account_id": account_id,
            "receiver_id": s.receiver,
            "method_name": method,
            "permission": permission,
        }),
    )
    .await
    .assert_success();
}

/// Calls `proxy.call` targeting the receiver's `method` with `{"msg": msg}`
/// args, attaching `attached` and asking to forward `deposit`.
async fn proxy_call(
    env: &TestEnv,
    s: &Setup,
    signer: &(AccountId, Arc<Signer>),
    method: &str,
    msg: &str,
    attached: NearToken,
    deposit: Option<NearToken>,
) -> ExecutionFinalResult {
    let args = Base64VecU8::from(json!({ "msg": msg }).to_string().into_bytes());
    send_with_deposit(
        env,
        signer,
        &s.proxy,
        "call",
        json!({
            "receiver_id": s.receiver,
            "method_name": method,
            "args": args,
            "deposit": deposit,
        }),
        attached,
    )
    .await
}

async fn last_call(env: &TestEnv, s: &Setup) -> Value {
    view(env, &s.receiver, "get_last_call", json!({})).await
}

async fn balance(env: &TestEnv, account_id: &AccountId) -> NearToken {
    Tokens::account(account_id.clone())
        .near_balance()
        .fetch_from(&env.network)
        .await
        .unwrap()
        .total
}

/// Asserts `before - after` is `expected` within 10 mNEAR, which covers gas
/// and the gas rewards contracts earn.
fn assert_spent(before: NearToken, after: NearToken, expected: NearToken, what: &str) {
    let spent = before.as_yoctonear().abs_diff(after.as_yoctonear());
    let gained = after > before;
    let diff = if gained {
        spent + expected.as_yoctonear()
    } else {
        spent.abs_diff(expected.as_yoctonear())
    };
    assert!(
        diff < NearToken::from_millinear(10).as_yoctonear(),
        "{what} should spend {expected}, {} {spent} yocto",
        if gained { "gained" } else { "spent" }
    );
}

const ZERO: NearToken = NearToken::from_yoctonear(0);

#[tokio::test]
async fn test_whitelisted_call_is_forwarded() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;

    let outcome = proxy_call(env, &s, &s.caller, "record", "hello", ZERO, None).await;
    let event = proxy_call_event(&outcome);
    assert_eq!(event["account_id"], json!(s.caller.0));
    assert_eq!(event["remaining_allowance"], Value::Null);
    let result: String = outcome
        .json()
        .expect("Call should succeed and return the receiver's result");
    assert_eq!(result, "hello");

    let call = last_call(env, &s).await;
    assert_eq!(call["predecessor_id"], json!(s.proxy));
    assert_eq!(call["deposit"], "0");
    assert_eq!(call["msg"], "hello");
}

#[tokio::test]
async fn test_caller_pays_forwards_attached_deposit() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;

    let proxy_before = balance(env, &s.proxy).await;
    let result: String = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "paid",
        NearToken::from_near(2),
        None,
    )
    .await
    .json()
    .expect("Call with an attached deposit should succeed");
    assert_eq!(result, "paid");

    let call = last_call(env, &s).await;
    assert_eq!(call["deposit"], json!(NearToken::from_near(2)));
    assert_spent(proxy_before, balance(env, &s.proxy).await, ZERO, "Proxy");
}

#[tokio::test]
async fn test_caller_pays_rejects_subsidy() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;

    // Asking for more than attached would need the proxy to pay the rest.
    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "free ride",
        NearToken::from_near(1),
        Some(NearToken::from_near(2)),
    )
    .await;
    assert!(
        result.is_failure(),
        "Non-subsidized method should not subsidize"
    );
    assert!(last_call(env, &s).await.is_null());
}

#[tokio::test]
async fn test_deposit_below_attached_fails() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;

    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "hi",
        NearToken::from_near(2),
        Some(NearToken::from_near(1)),
    )
    .await;
    assert!(result.is_failure(), "Deposit below attached should fail");
}

#[tokio::test]
async fn test_subsidized_call_without_attaching() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized(NearToken::from_near(2)),
    )
    .await;

    let proxy_before = balance(env, &s.proxy).await;
    proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "free",
        ZERO,
        Some(NearToken::from_near(2)),
    )
    .await
    .assert_success();

    let call = last_call(env, &s).await;
    assert_eq!(call["deposit"], json!(NearToken::from_near(2)));
    assert_spent(
        proxy_before,
        balance(env, &s.proxy).await,
        NearToken::from_near(2),
        "Proxy",
    );
}

#[tokio::test]
async fn test_subsidized_call_with_partial_attachment() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized(NearToken::from_near(2)),
    )
    .await;

    // The caller attaches 1 NEAR, the proxy adds 2 NEAR.
    let proxy_before = balance(env, &s.proxy).await;
    proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "shared",
        NearToken::from_near(1),
        Some(NearToken::from_near(3)),
    )
    .await
    .assert_success();

    let call = last_call(env, &s).await;
    assert_eq!(call["deposit"], json!(NearToken::from_near(3)));
    assert_spent(
        proxy_before,
        balance(env, &s.proxy).await,
        NearToken::from_near(2),
        "Proxy",
    );
}

#[tokio::test]
async fn test_subsidy_above_max_fails() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized(NearToken::from_near(1)),
    )
    .await;

    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "too much",
        ZERO,
        Some(NearToken::from_near(2)),
    )
    .await;
    assert!(result.is_failure(), "Subsidy above max_deposit should fail");
    assert!(last_call(env, &s).await.is_null());

    // The same total is fine when the caller covers the excess.
    proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "enough",
        NearToken::from_near(1),
        Some(NearToken::from_near(2)),
    )
    .await
    .assert_success();
}

#[tokio::test]
async fn test_subsidy_above_available_balance_fails() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized(NearToken::from_near(1_000)),
    )
    .await;

    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "broke",
        ZERO,
        Some(NearToken::from_near(100)),
    )
    .await;
    assert!(
        result.is_failure(),
        "Subsidy above the proxy's balance should fail"
    );
}

#[tokio::test]
async fn test_failed_subsidized_call_refunds_proxy() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "fail",
        subsidized(NearToken::from_near(5)),
    )
    .await;

    let proxy_before = balance(env, &s.proxy).await;
    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "fail",
        "",
        ZERO,
        Some(NearToken::from_near(5)),
    )
    .await;
    assert!(result.is_failure(), "The external failure is forwarded");
    assert_spent(proxy_before, balance(env, &s.proxy).await, ZERO, "Proxy");
}

#[tokio::test]
async fn test_failed_call_refunds_whole_deposit_to_proxy() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "fail",
        subsidized(NearToken::from_near(2)),
    )
    .await;

    // The caller attaches 3 NEAR, the proxy adds 2 NEAR. The whole 5 NEAR is
    // refunded to the proxy, so the caller's 3 NEAR stays there.
    let caller_before = balance(env, &s.caller.0).await;
    let proxy_before = balance(env, &s.proxy).await;
    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "fail",
        "",
        NearToken::from_near(3),
        Some(NearToken::from_near(5)),
    )
    .await;
    assert!(result.is_failure(), "The external failure is forwarded");

    assert_spent(
        caller_before,
        balance(env, &s.caller.0).await,
        NearToken::from_near(3),
        "Caller",
    );
    let proxy_gained = balance(env, &s.proxy).await.as_yoctonear() - proxy_before.as_yoctonear();
    assert!(
        proxy_gained.abs_diff(NearToken::from_near(3).as_yoctonear())
            < NearToken::from_millinear(10).as_yoctonear(),
        "Proxy should keep the caller's 3 NEAR, gained {proxy_gained} yocto"
    );
}

#[tokio::test]
async fn test_permissions_are_per_account_and_method() {
    let env = get_env().await;
    let s = setup(env).await;
    let other = create_account(env, 10).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;
    add_permission(env, &s, &other.0, "fail", caller_pays()).await;

    // `caller` may only call `record`...
    let result = proxy_call(env, &s, &s.caller, "fail", "", ZERO, None).await;
    assert!(result.is_failure(), "Method of another account should fail");

    // ...and `other` may only call `fail`.
    let result = proxy_call(env, &s, &other, "record", "hi", ZERO, None).await;
    assert!(result.is_failure(), "Method of another account should fail");
    assert!(last_call(env, &s).await.is_null());

    // An account that is not whitelisted at all can't call anything.
    let stranger = create_account(env, 10).await;
    let result = proxy_call(env, &s, &stranger, "record", "hi", ZERO, None).await;
    assert!(result.is_failure(), "Unknown account should fail");

    proxy_call(env, &s, &s.caller, "record", "hi", ZERO, None)
        .await
        .assert_success();
}

#[tokio::test]
async fn test_remove_permission() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized(NearToken::from_near(1)),
    )
    .await;
    add_permission(env, &s, &s.caller.0, "fail", caller_pays()).await;

    let permissions: Value = view(
        env,
        &s.proxy,
        "get_account_permissions",
        json!({ "account_id": s.caller.0 }),
    )
    .await;
    assert_eq!(
        permissions,
        json!([
            [
                { "receiver_id": s.receiver, "method_name": "fail" },
                caller_pays(),
            ],
            [
                { "receiver_id": s.receiver, "method_name": "record" },
                subsidized(NearToken::from_near(1)),
            ],
        ])
    );

    send(
        env,
        &s.dao,
        &s.proxy,
        "remove_permission",
        json!({ "account_id": s.caller.0, "receiver_id": s.receiver, "method_name": "record" }),
    )
    .await
    .assert_success();

    let permission: Value = view(
        env,
        &s.proxy,
        "get_permission",
        json!({ "account_id": s.caller.0, "receiver_id": s.receiver, "method_name": "record" }),
    )
    .await;
    assert!(permission.is_null());

    let result = proxy_call(env, &s, &s.caller, "record", "hi", ZERO, None).await;
    assert!(result.is_failure(), "Removed method should fail");

    // Removing the last method removes the account.
    send(
        env,
        &s.dao,
        &s.proxy,
        "remove_permission",
        json!({ "account_id": s.caller.0, "receiver_id": s.receiver, "method_name": "fail" }),
    )
    .await
    .assert_success();
    let accounts: Vec<AccountId> = view(env, &s.proxy, "get_accounts", json!({})).await;
    assert!(accounts.is_empty());
}

#[tokio::test]
async fn test_remove_account() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;
    add_permission(env, &s, &s.caller.0, "fail", caller_pays()).await;

    let accounts: Vec<AccountId> = view(env, &s.proxy, "get_accounts", json!({})).await;
    assert_eq!(accounts, vec![s.caller.0.clone()]);

    send(
        env,
        &s.dao,
        &s.proxy,
        "remove_account",
        json!({ "account_id": s.caller.0 }),
    )
    .await
    .assert_success();

    let accounts: Vec<AccountId> = view(env, &s.proxy, "get_accounts", json!({})).await;
    assert!(accounts.is_empty());

    let result = proxy_call(env, &s, &s.caller, "record", "hi", ZERO, None).await;
    assert!(result.is_failure(), "Removed account should fail");
}

#[tokio::test]
async fn test_only_dao_manages_whitelist() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;

    // A whitelisted account can't subsidize itself...
    let result = send(
        env,
        &s.caller,
        &s.proxy,
        "add_permission",
        json!({
            "account_id": s.caller.0,
            "receiver_id": s.receiver,
            "method_name": "record",
            "permission": subsidized(NearToken::from_near(10)),
        }),
    )
    .await;
    assert!(result.is_failure(), "Non-DAO should not add permissions");

    // ...or remove itself.
    let result = send(
        env,
        &s.caller,
        &s.proxy,
        "remove_account",
        json!({ "account_id": s.caller.0 }),
    )
    .await;
    assert!(result.is_failure(), "Non-DAO should not remove accounts");

    let permission: Value = view(
        env,
        &s.proxy,
        "get_permission",
        json!({ "account_id": s.caller.0, "receiver_id": s.receiver, "method_name": "record" }),
    )
    .await;
    assert_eq!(permission, caller_pays());
}

#[tokio::test]
async fn test_paused_call_fails() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(env, &s, &s.caller.0, "record", caller_pays()).await;

    send(
        env,
        &s.dao,
        &s.proxy,
        "pa_pause_feature",
        json!({ "key": "call" }),
    )
    .await
    .assert_success();

    let result = proxy_call(env, &s, &s.caller, "record", "hi", ZERO, None).await;
    assert!(result.is_failure(), "Paused call should fail");

    send(
        env,
        &s.dao,
        &s.proxy,
        "pa_unpause_feature",
        json!({ "key": "call" }),
    )
    .await
    .assert_success();

    proxy_call(env, &s, &s.caller, "record", "hi", ZERO, None)
        .await
        .assert_success();
}

#[tokio::test]
async fn test_dao_withdraws_available_balance() {
    let env = get_env().await;
    let s = setup(env).await;
    let (recipient, _) = create_account(env, 1).await;

    let result = send(
        env,
        &s.caller,
        &s.proxy,
        "withdraw",
        json!({ "receiver_id": recipient, "amount": NearToken::from_near(1) }),
    )
    .await;
    assert!(result.is_failure(), "Non-DAO should not withdraw");

    let available: NearToken = view(env, &s.proxy, "get_available_balance", json!({})).await;
    let result = send(
        env,
        &s.dao,
        &s.proxy,
        "withdraw",
        json!({
            "receiver_id": recipient,
            "amount": available.saturating_add(NearToken::from_near(1)),
        }),
    )
    .await;
    assert!(
        result.is_failure(),
        "Should not withdraw beyond the available balance"
    );

    let before = balance(env, &recipient).await;
    send(
        env,
        &s.dao,
        &s.proxy,
        "withdraw",
        json!({ "receiver_id": recipient, "amount": NearToken::from_near(10) }),
    )
    .await
    .assert_success();
    let after = balance(env, &recipient).await;
    assert_eq!(
        after.as_yoctonear() - before.as_yoctonear(),
        NearToken::from_near(10).as_yoctonear()
    );
}

#[tokio::test]
async fn test_subsidy_allowance_is_a_total_limit() {
    let env = get_env().await;
    let s = setup(env).await;
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized_with_allowance(NearToken::from_near(2), NearToken::from_near(3)),
    )
    .await;

    let allowance = || async {
        let permission: Value = view(
            env,
            &s.proxy,
            "get_permission",
            json!({ "account_id": s.caller.0, "receiver_id": s.receiver, "method_name": "record" }),
        )
        .await;
        permission["allowance"].clone()
    };

    // 2 NEAR of the 3 NEAR allowance.
    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "1",
        ZERO,
        Some(NearToken::from_near(2)),
    )
    .await;
    let event = proxy_call_event(&result);
    assert_eq!(event["subsidy"], json!(NearToken::from_near(2)));
    assert_eq!(event["remaining_allowance"], json!(NearToken::from_near(1)));
    result.assert_success();
    assert_eq!(allowance().await, json!(NearToken::from_near(1)));

    // Within max_deposit, but above what's left.
    let result = proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "2",
        ZERO,
        Some(NearToken::from_near(2)),
    )
    .await;
    assert_fails_with(&result, "Subsidy exceeds the remaining allowance");
    assert_eq!(allowance().await, json!(NearToken::from_near(1)));

    // The rest of the allowance.
    proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "3",
        ZERO,
        Some(NearToken::from_near(1)),
    )
    .await
    .assert_success();
    assert_eq!(allowance().await, "0");

    // Deposits the caller attaches don't use the allowance.
    proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "4",
        NearToken::from_near(1),
        None,
    )
    .await
    .assert_success();

    // The DAO tops it up by setting the permission again.
    add_permission(
        env,
        &s,
        &s.caller.0,
        "record",
        subsidized_with_allowance(NearToken::from_near(2), NearToken::from_near(2)),
    )
    .await;
    proxy_call(
        env,
        &s,
        &s.caller,
        "record",
        "5",
        ZERO,
        Some(NearToken::from_near(2)),
    )
    .await
    .assert_success();
    assert_eq!(allowance().await, "0");
}

#[tokio::test]
async fn test_proxy_cannot_whitelist_itself() {
    let env = get_env().await;
    let s = setup(env).await;

    // A self-call would pass `#[private]` checks, e.g. `acl_init_super_admin`.
    let result = send(
        env,
        &s.dao,
        &s.proxy,
        "add_permission",
        json!({
            "account_id": s.caller.0,
            "receiver_id": s.proxy,
            "method_name": "acl_init_super_admin",
            "permission": caller_pays(),
        }),
    )
    .await;
    assert_fails_with(&result, "Receiver can't be the proxy itself");
    let permissions: Value = view(
        env,
        &s.proxy,
        "get_account_permissions",
        json!({ "account_id": s.caller.0 }),
    )
    .await;
    assert_eq!(permissions, json!([]));

    // `call` rejects the proxy before even looking at the whitelist.
    let args = Base64VecU8::from(json!({ "account_id": s.caller.0 }).to_string().into_bytes());
    let result = send(
        env,
        &s.caller,
        &s.proxy,
        "call",
        json!({
            "receiver_id": s.proxy,
            "method_name": "acl_init_super_admin",
            "args": args,
        }),
    )
    .await;
    assert_fails_with(&result, "Receiver can't be the proxy itself");
}
