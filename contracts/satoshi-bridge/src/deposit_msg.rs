use near_sdk::serde::{de, Deserialize, Deserializer};
use near_sdk::BoundedString;

use crate::{
    env, is_structure_equal, near, serde_json, AccountId, Contract, Event, Gas, Value, U128,
};

// Limits keep the deposit callbacks within gas and keep `LogDepositAddress` and
// `RefundRequested` under NEAR's 16 KiB log limit (`test_largest_deposit_msg_fits_in_logs`).
pub const MAX_SAFE_DEPOSIT_MSG_LEN: usize = 1024;
pub const MAX_POST_ACTION_MSG_LEN: usize = 256;
pub const MAX_POST_ACTION_MEMO_LEN: usize = 128;
pub const MAX_EXTRA_MSG_LEN: usize = 128;
pub const MAX_REFUND_ADDRESS_LEN: usize = 512;
pub const MAX_POST_ACTIONS_NUM: usize = 2;

pub type ExtraMsg = BoundedString<MAX_EXTRA_MSG_LEN>;
pub type RefundAddress = BoundedString<MAX_REFUND_ADDRESS_LEN>;

const MAX_TOTAL_POST_ACTIONS_GAS: Gas = Gas::from_tgas(130);
const MAX_PER_POST_ACTIONS_GAS: Gas = Gas::from_tgas(100);
const MIN_PER_POST_ACTIONS_GAS: Gas = Gas::from_tgas(30);

#[near(serializers = [json])]
#[derive(Clone)]
pub struct DepositMsg {
    // The NEAR account receiving nBTC.
    pub recipient_id: AccountId,
    // Parameters for executing ft_transfer_call after successful nBTC minting.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_post_actions"
    )]
    pub post_actions: Option<Vec<PostAction>>,
    // Used to support other dApps extending based on verify_deposit_v2.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_msg: Option<ExtraMsg>,
    // Replacment for the legacy post_actions to support safer cross-contract calls.
    // If this field is present, the legacy post_actions field must be None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safe_deposit: Option<SafeDepositMsg>,
    // BTC address for refund if deposit is never finalized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund_address: Option<RefundAddress>,
}

#[near(serializers = [json])]
#[derive(Clone, Default)]
pub struct SafeDepositMsg {
    pub msg: BoundedString<MAX_SAFE_DEPOSIT_MSG_LEN>,
    // TODO: add relayer fee support in the future.
}

#[near(serializers = [json])]
#[derive(Clone)]
pub struct PostAction {
    pub receiver_id: AccountId,
    pub amount: U128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<BoundedString<MAX_POST_ACTION_MEMO_LEN>>,
    pub msg: BoundedString<MAX_POST_ACTION_MSG_LEN>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas: Option<Gas>,
}

// `BoundedVec` does not deserialize from JSON.
fn deserialize_post_actions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<PostAction>>, D::Error> {
    struct PostActions(Vec<PostAction>);

    impl<'de> Deserialize<'de> for PostActions {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer
                .deserialize_seq(PostActionsVisitor)
                .map(PostActions)
        }
    }

    struct PostActionsVisitor;

    impl<'de> de::Visitor<'de> for PostActionsVisitor {
        type Value = Vec<PostAction>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "at most {MAX_POST_ACTIONS_NUM} post actions")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut post_actions = Vec::new();
            while let Some(post_action) = seq.next_element()? {
                if post_actions.len() == MAX_POST_ACTIONS_NUM {
                    return Err(de::Error::invalid_length(post_actions.len() + 1, &self));
                }
                post_actions.push(post_action);
            }
            Ok(post_actions)
        }
    }

    Ok(Option::<PostActions>::deserialize(deserializer)?.map(|post_actions| post_actions.0))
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
    use crate::event::event_log;
    use near_sdk::serde_json::json;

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

    const BOUNDED_FIELDS: [(&str, usize); 5] = [
        ("/extra_msg", MAX_EXTRA_MSG_LEN),
        ("/safe_deposit/msg", MAX_SAFE_DEPOSIT_MSG_LEN),
        ("/post_actions/0/msg", MAX_POST_ACTION_MSG_LEN),
        ("/post_actions/0/memo", MAX_POST_ACTION_MEMO_LEN),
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

    #[test]
    fn test_deposit_msg_post_actions_count() {
        let post_action = deposit_msg_value()["post_actions"][0].clone();
        let with_post_actions = |n: usize| {
            let mut value = deposit_msg_value();
            value["post_actions"] = Value::Array(vec![post_action.clone(); n]);
            parse(&value)
        };

        let parsed = with_post_actions(MAX_POST_ACTIONS_NUM).unwrap();
        assert_eq!(parsed.post_actions.unwrap().len(), MAX_POST_ACTIONS_NUM);

        let err = with_post_actions(MAX_POST_ACTIONS_NUM + 1).err().unwrap();
        assert!(
            err.to_string().contains(&format!(
                "expected at most {MAX_POST_ACTIONS_NUM} post actions"
            )),
            "unexpected error {err}"
        );

        let mut value = deposit_msg_value();
        value.as_object_mut().unwrap().remove("post_actions");
        assert!(parse(&value).unwrap().post_actions.is_none());
        value["post_actions"] = Value::Null;
        assert!(parse(&value).unwrap().post_actions.is_none());
    }

    const MAX_TOTAL_LOG_LEN: usize = 16_384;

    // JSON escapes each control character to 6 bytes.
    fn escaped_text<const MAX: usize>(len: usize) -> BoundedString<MAX> {
        "\u{1}".repeat(len).parse().unwrap()
    }

    fn largest_deposit_msg(with_post_actions: bool) -> DepositMsg {
        let post_action = PostAction {
            receiver_id: "f".repeat(64).parse().unwrap(),
            amount: U128(u128::MAX),
            memo: Some(escaped_text(MAX_POST_ACTION_MEMO_LEN)),
            msg: escaped_text(MAX_POST_ACTION_MSG_LEN),
            gas: Some(Gas::from_gas(u64::MAX)),
        };
        DepositMsg {
            recipient_id: "f".repeat(64).parse().unwrap(),
            post_actions: with_post_actions.then(|| vec![post_action; MAX_POST_ACTIONS_NUM]),
            extra_msg: Some(escaped_text(MAX_EXTRA_MSG_LEN)),
            safe_deposit: Some(SafeDepositMsg {
                msg: escaped_text(MAX_SAFE_DEPOSIT_MSG_LEN),
            }),
            refund_address: None,
        }
    }

    #[test]
    fn test_largest_deposit_msg_fits_in_logs() {
        let deposit_msg = DepositMsg {
            refund_address: Some("a".repeat(MAX_REFUND_ADDRESS_LEN).parse().unwrap()),
            ..largest_deposit_msg(true)
        };
        let refund_requested = event_log(&Event::RefundRequested {
            deposit_msg: deposit_msg.clone(),
            utxo_storage_key: format!("{}@{}", "f".repeat(64), u32::MAX),
            amount: U128(u128::MAX),
            refund_address: "a".repeat(MAX_REFUND_ADDRESS_LEN),
            gas_fee: U128(u128::MAX),
        });
        let log_deposit_address = event_log(&Event::LogDepositAddress {
            deposit_msg,
            path: "f".repeat(64),
            deposit_address: "a".repeat(128),
        });
        for log in [refund_requested, log_deposit_address] {
            assert!(log.len() <= MAX_TOTAL_LOG_LEN, "log is {} bytes", log.len());
        }
    }

    #[test]
    fn test_get_user_deposit_address_with_largest_deposit_msg() {
        let mut contract = crate::unit::init_unit_env().contract;
        contract.internal_mut_config().chain_signatures_root_public_key = Some(
            "secp256k1:4NfTiv3UsGahebgTaHyD9vF8KYKMBnfd6kh94mK6xv8fGBiJB8TBtFMP5WWXz6B89Ac1fbpzPwAvoyQebemHFwx3"
                .parse()
                .unwrap(),
        );
        // Zcash rejects post actions.
        contract.get_user_deposit_address(largest_deposit_msg(!cfg!(feature = "zcash")));
    }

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
