//! External contract the call-proxy tests call into. It records the last call
//! so tests can check the predecessor, the deposit and the arguments.

use near_sdk::{AccountId, NearToken, PanicOnDefault, env, near};

#[derive(Clone)]
#[near(serializers = [json, borsh])]
pub struct CallRecord {
    pub predecessor_id: AccountId,
    pub deposit: NearToken,
    pub msg: String,
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Receiver {
    last_call: Option<CallRecord>,
}

#[near]
impl Receiver {
    #[init]
    pub fn new() -> Self {
        Self { last_call: None }
    }

    /// Records the call and echoes `msg` back.
    #[payable]
    pub fn record(&mut self, msg: String) -> String {
        self.last_call = Some(CallRecord {
            predecessor_id: env::predecessor_account_id(),
            deposit: env::attached_deposit(),
            msg: msg.clone(),
        });
        msg
    }

    /// Always fails, so the attached deposit is refunded.
    #[payable]
    pub fn fail(&mut self) {
        env::panic_str("Receiver: fail");
    }

    pub fn get_last_call(&self) -> Option<CallRecord> {
        self.last_call.clone()
    }
}
