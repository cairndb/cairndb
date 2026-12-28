//! The relay's part of the requests of the app's server about accounts (`spec/sync.md` section
//! 10.4).

use cairndb_relay::web::{
    account_body, account_limit, account_name, account_refusal, has_account_key,
};
use cairndb_sync::protocol::ErrorCode;
use js_sys::Array;
use wasm_bindgen::prelude::*;

use crate::{RelayObject, outputs};

#[wasm_bindgen]
impl RelayObject {
    /// Whether requests about accounts are served.
    #[must_use]
    pub fn serves_accounts(&self) -> bool {
        !self.account_keys.is_empty()
    }

    /// Whether the header `Authorization` carries one of the account keys.
    #[must_use]
    pub fn has_account_key(&self, authorization: &str) -> bool {
        has_account_key(&self.account_keys, authorization)
    }

    /// Answers a request: `[HTTP status, JSON body, outputs]`, the body empty when the account was
    /// deleted. `body` is that of a `PUT`, nothing when it was too long or late; `is_known` is
    /// whether the request carries an account key.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "bytes cross from JavaScript owned"
    )]
    pub fn account(
        &mut self,
        is_known: bool,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        now: f64,
    ) -> Array {
        let answered = if is_known {
            self.answer_account(method, path, body.as_deref(), now as u64)
        } else {
            Err(ErrorCode::Unauthenticated)
        };
        let (status, body, out) = answered.unwrap_or_else(|code| {
            let (status, body) = account_refusal(code);
            (status, body, Vec::new())
        });
        Array::of3(
            &JsValue::from(status),
            &JsValue::from_str(&body),
            &outputs(out),
        )
    }
}

impl RelayObject {
    fn answer_account(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        now: u64,
    ) -> Result<(u16, String, Vec<cairndb_relay::Output>), ErrorCode> {
        let limit = match method {
            "PUT" => Some(body.and_then(account_limit).ok_or(ErrorCode::Malformed)?),
            _ => None,
        };
        let name = account_name(path).ok_or(ErrorCode::Malformed)?;
        if method == "DELETE" {
            let out = self.relay.delete_account(&name, now)?;
            return Ok((204, String::new(), out));
        }
        let account = match limit {
            Some(limit) => self.relay.set_account_limit(&name, limit)?,
            None => self.relay.account(&name)?,
        };
        Ok((200, account_body(&account), Vec::new()))
    }
}
