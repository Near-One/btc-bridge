use near_sdk::BoundedString;

use crate::{
    env, is_structure_equal, near, serde_json, AccountId, Contract, Event, Gas, Value, U128,
};

/// Maximum length, in UTF-8 bytes, of each free-form text field of a `DepositMsg`:
/// `extra_msg`, `safe_deposit.msg`, `post_actions[].msg` and `post_actions[].memo`.
///
/// The deposit flow parses and forwards these fields in callbacks and cross-contract
/// calls with a fixed gas budget (`verify_*_deposit_callback`, `nbtc.mint`,
/// `nbtc.safe_mint`). Without a bound, a large field can make one of those calls run
/// out of gas after the deposit is already verified. The bound is checked when the
/// arguments are deserialized, so an oversized message fails before any state changes.
pub const MAX_DEPOSIT_MSG_LEN: usize = 4096;

/// Maximum length, in UTF-8 bytes, of `DepositMsg.refund_address`. It is far above the
/// longest Bitcoin or Zcash address the bridge accepts.
pub const MAX_REFUND_ADDRESS_LEN: usize = 512;

/// Free-form text field of a `DepositMsg`, bounded by [`MAX_DEPOSIT_MSG_LEN`].
pub type DepositMsgText = BoundedString<MAX_DEPOSIT_MSG_LEN>;

/// Refund address field of a `DepositMsg`, bounded by [`MAX_REFUND_ADDRESS_LEN`].
pub type RefundAddressText = BoundedString<MAX_REFUND_ADDRESS_LEN>;

const MAX_POST_ACTIONS_NUM: usize = 2;
const MAX_TOTAL_POST_ACTIONS_GAS: Gas = Gas::from_tgas(130);
const MAX_PER_POST_ACTIONS_GAS: Gas = Gas::from_tgas(100);
const MIN_PER_POST_ACTIONS_GAS: Gas = Gas::from_tgas(30);

#[near(serializers = [json])]
#[derive(Clone)]
pub struct DepositMsg {
    // The NEAR account receiving nBTC.
    pub recipient_id: AccountId,
    // Parameters for executing ft_transfer_call after successful nBTC minting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_actions: Option<Vec<PostAction>>,
    // Used to support other dApps extending based on verify_deposit_v2.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_msg: Option<DepositMsgText>,
    // Replacment for the legacy post_actions to support safer cross-contract calls.
    // If this field is present, the legacy post_actions field must be None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safe_deposit: Option<SafeDepositMsg>,
    // BTC address for refund if deposit is never finalized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund_address: Option<RefundAddressText>,
}

#[near(serializers = [json])]
#[derive(Clone, Default)]
pub struct SafeDepositMsg {
    pub msg: DepositMsgText,
    // TODO: add relayer fee support in the future.
}

#[near(serializers = [json])]
#[derive(Clone)]
pub struct PostAction {
    pub receiver_id: AccountId,
    pub amount: U128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<DepositMsgText>,
    pub msg: DepositMsgText,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas: Option<Gas>,
}

pub fn get_deposit_path(deposit_msg: &DepositMsg) -> String {
    let deposit_msg_string = serde_json::to_string(&deposit_msg).unwrap();
    hex::encode(env::sha256(deposit_msg_string.as_bytes()))
}

impl Contract {
    pub fn check_deposit_msg(
        &self,
        deposit_msg: DepositMsg,
        actual_mintable_amount: u128,
    ) -> Option<Vec<PostAction>> {
        let post_actions = deposit_msg.post_actions?;
        if post_actions.is_empty() {
            Event::InvalidPostAction {
                index: None,
                err_msg: "empty post_actions.".to_string(),
            }
            .emit();
            return None;
        }
        // post_actions supports at most two.
        if post_actions.len() > MAX_POST_ACTIONS_NUM {
            Event::InvalidPostAction {
                index: None,
                err_msg: format!(
                    "The number({}) of post_actions exceeds the limit of {}.",
                    post_actions.len(),
                    MAX_POST_ACTIONS_NUM
                ),
            }
            .emit();
            return None;
        }
        let mut total_gas = 0;
        let mut total_amount = 0;
        for (index, post_action) in post_actions.iter().enumerate() {
            total_amount += post_action.amount.0;
            // The receiver_id cannot be the bridge itself — that would let a
            // deposit immediately drive the bridge's own ft_on_transfer flow
            // (e.g. TokenReceiverMessage::Withdraw) inside the relayer-paid
            // receipt, which is outside the intended deposit semantics.
            if post_action.receiver_id == env::current_account_id() {
                Event::InvalidPostAction {
                    index: Some(index),
                    err_msg: format!(
                        "The receiver_id({}) of the post_action cannot be the bridge itself.",
                        post_action.receiver_id
                    ),
                }
                .emit();
                return None;
            }
            // The receiver_id must be on the whitelist.
            if !self
                .data()
                .post_action_receiver_id_white_list
                .contains(&post_action.receiver_id)
            {
                Event::InvalidPostAction {
                    index: Some(index),
                    err_msg: format!(
                        "The receiver_id({}) of the post_action is not on the whitelist.",
                        post_action.receiver_id
                    ),
                }
                .emit();
                return None;
            }
            if let Some(msg_templates) = self
                .data()
                .post_action_msg_templates
                .get(&post_action.receiver_id)
            {
                let is_match =
                    match serde_json::from_str::<Value>(&post_action.msg) {
                        Ok(msg_value) => msg_templates.iter().any(|template| {
                            match serde_json::from_str::<Value>(template) {
                                Ok(template_value) => {
                                    is_structure_equal(&template_value, &msg_value)
                                }
                                Err(_) => false,
                            }
                        }),
                        Err(_) => msg_templates
                            .iter()
                            .any(|template| template == post_action.msg.as_str()),
                    };
                if !is_match {
                    Event::InvalidPostAction {
                        index: Some(index),
                        err_msg: "Unsupported post_action.msg.".to_string(),
                    }
                    .emit();
                    return None;
                }
            }
            if let Some(gas) = post_action.gas {
                // The gas specified by a single post_action must be between 30 Tgas and 100 Tgas, inclusive.
                if gas.as_gas() > MAX_PER_POST_ACTIONS_GAS.as_gas() {
                    Event::InvalidPostAction {
                        index: Some(index),
                        err_msg: format!(
                            "The amount({gas}) of gas exceeds the limit of {MAX_PER_POST_ACTIONS_GAS}."
                        ),
                    }
                    .emit();
                    return None;
                }
                if gas.as_gas() < MIN_PER_POST_ACTIONS_GAS.as_gas() {
                    Event::InvalidPostAction {
                        index: Some(index),
                        err_msg: format!(
                            "The gas amount({gas}) does not meet the minimum requirement of {MIN_PER_POST_ACTIONS_GAS}."
                        ),
                    }
                    .emit();
                    return None;
                }
                total_gas += gas.as_gas();
            }
        }
        // The total gas for all post_actions must not exceed 130 Tgas.
        if total_gas > MAX_TOTAL_POST_ACTIONS_GAS.as_gas() {
            Event::InvalidPostAction {
                index: None,
                err_msg: format!(
                    "The total amount({total_gas}) of gas exceeds the limit of {MAX_TOTAL_POST_ACTIONS_GAS}."
                ),
            }
            .emit();
            return None;
        }
        if total_amount > actual_mintable_amount {
            Event::InvalidPostAction {
                index: None,
                err_msg: format!(
                    "The total amount({total_amount}) of nBTC used in post_actions exceeds the mint amount ({actual_mintable_amount})."
                ),
            }
            .emit();
            return None;
        }
        Some(post_actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use near_sdk::serde_json::json;

    /// `DepositMsg` as it was before its text fields were bounded.
    #[near(serializers = [json])]
    struct UnboundedDepositMsg {
        recipient_id: AccountId,
        #[serde(skip_serializing_if = "Option::is_none")]
        post_actions: Option<Vec<UnboundedPostAction>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        extra_msg: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        safe_deposit: Option<UnboundedSafeDepositMsg>,
        #[serde(skip_serializing_if = "Option::is_none")]
        refund_address: Option<String>,
    }

    #[near(serializers = [json])]
    struct UnboundedSafeDepositMsg {
        msg: String,
    }

    #[near(serializers = [json])]
    struct UnboundedPostAction {
        receiver_id: AccountId,
        amount: U128,
        #[serde(skip_serializing_if = "Option::is_none")]
        memo: Option<String>,
        msg: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        gas: Option<Gas>,
    }

    /// Each bounded field of a `DepositMsg`, as a JSON pointer, with its bound.
    const BOUNDED_FIELDS: [(&str, usize); 5] = [
        ("/extra_msg", MAX_DEPOSIT_MSG_LEN),
        ("/safe_deposit/msg", MAX_DEPOSIT_MSG_LEN),
        ("/post_actions/0/msg", MAX_DEPOSIT_MSG_LEN),
        ("/post_actions/0/memo", MAX_DEPOSIT_MSG_LEN),
        ("/refund_address", MAX_REFUND_ADDRESS_LEN),
    ];

    fn deposit_msg_value() -> Value {
        json!({
            "recipient_id": "alice.near",
            "post_actions": [{
                "receiver_id": "dex.near",
                "amount": "1000",
                "memo": "memo",
                "msg": "{\"actions\":[]}",
                "gas": "50000000000000",
            }],
            "extra_msg": "extra",
            "safe_deposit": { "msg": "{\"receiver_id\":\"bob.near\"}" },
            "refund_address": "bc1qy3f6nzma9ykrh4grjazjqq49ufv7rgdvlt6e5l",
        })
    }

    fn with_field(pointer: &str, len: usize) -> Value {
        let mut value = deposit_msg_value();
        *value.pointer_mut(pointer).unwrap() = Value::String("a".repeat(len));
        value
    }

    /// Parses `value` the way `#[near]` parses method arguments: from a byte slice.
    fn parse(value: &Value) -> Result<DepositMsg, serde_json::Error> {
        serde_json::from_slice(&serde_json::to_vec(value).unwrap())
    }

    #[test]
    fn test_deposit_msg_accepts_fields_at_bound() {
        for (pointer, max) in BOUNDED_FIELDS {
            let value = with_field(pointer, max);
            assert!(parse(&value).is_ok(), "{pointer} of {max} bytes rejected");
        }
    }

    #[test]
    fn test_deposit_msg_rejects_oversized_fields() {
        for (pointer, max) in BOUNDED_FIELDS {
            let err = parse(&with_field(pointer, max + 1))
                .err()
                .unwrap_or_else(|| panic!("{pointer} of {} bytes accepted", max + 1));
            assert!(
                err.to_string().contains("ERR_TOO_LONG"),
                "{pointer}: unexpected error {err}"
            );
        }
    }

    /// The deposit address is derived from the JSON serialization of `DepositMsg`, so
    /// bounding its fields must not change that serialization.
    #[test]
    fn test_deposit_path_is_unchanged() {
        let mut minimal = deposit_msg_value();
        let fields = minimal.as_object_mut().unwrap();
        fields.retain(|key, _| key == "recipient_id");

        for value in [deposit_msg_value(), minimal] {
            let bounded = parse(&value).unwrap();
            let unbounded: UnboundedDepositMsg = serde_json::from_value(value).unwrap();
            let unbounded_json = serde_json::to_string(&unbounded).unwrap();

            assert_eq!(serde_json::to_string(&bounded).unwrap(), unbounded_json);
            assert_eq!(
                get_deposit_path(&bounded),
                hex::encode(env::sha256(unbounded_json.as_bytes()))
            );
        }
    }
}
