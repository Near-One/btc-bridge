use crate::{
    env, init_rbf_btc_pending_info, nano_to_sec, psbt_wrapper::PsbtWrapper, require,
    AccessControllable, AccountId, BTCPendingInfo, Contract, Event, PendingInfoStage,
    PendingInfoState, PromiseOrValue, RbfState, Role, U128,
};

impl Contract {
    pub fn check_cancel_withdraw_rbf_psbt_valid(
        &self,
        original_tx_btc_pending_info: &BTCPendingInfo,
        cancel_withdraw_rbf_psbt: &PsbtWrapper,
    ) -> (u128, u128) {
        let (actual_received_amount, gas_fee) = self.check_psbt_output_all_change_address(
            cancel_withdraw_rbf_psbt,
            &original_tx_btc_pending_info.vutxos,
            false,
            true,
        );
        (actual_received_amount, gas_fee)
    }

    pub fn internal_cancel_withdraw(
        &mut self,
        _account_id: &AccountId,
        original_btc_pending_verify_id: String,
        cancel_withdraw_rbf_psbt: PsbtWrapper,
        predecessor_account_id: AccountId,
    ) -> String {
        let original_tx_btc_pending_info =
            self.internal_unwrap_btc_pending_info(&original_btc_pending_verify_id);
        require!(
            nano_to_sec(env::block_timestamp()) - original_tx_btc_pending_info.create_time_sec
                > self.internal_config().max_btc_tx_pending_sec,
            "Please wait user rbf"
        );
        original_tx_btc_pending_info.assert_withdraw_original_pending_verify_tx();
        let prev_cancel_rbf_reserved = original_tx_btc_pending_info
            .get_cancel_rbf_reserved()
            .map_or(0, |v| v.0);

        let mut btc_pending_info = init_rbf_btc_pending_info(
            original_tx_btc_pending_info,
            PendingInfoState::WithdrawCancelRbf(RbfState {
                stage: PendingInfoStage::PendingSign,
                original_tx_id: original_btc_pending_verify_id.clone(),
            }),
        );
        let (actual_received_amount, gas_fee) = self.check_cancel_withdraw_rbf_psbt_valid(
            original_tx_btc_pending_info,
            &cancel_withdraw_rbf_psbt,
        );

        btc_pending_info.gas_fee = gas_fee;
        btc_pending_info.burn_amount = gas_fee;
        btc_pending_info.actual_received_amount = actual_received_amount;
        Self::check_withdraw_chain_specific(original_tx_btc_pending_info, gas_fee);
        let excess_gas_fee = gas_fee
            .saturating_sub(btc_pending_info.transfer_amount - btc_pending_info.withdraw_fee);
        if excess_gas_fee > 0 {
            require!(
                self.acl_has_role(Role::DAO.into(), predecessor_account_id),
                "gas fee exceeds the user's balance, only the owner is allowed to cancel"
            );
        }
        let additional_reserved = excess_gas_fee.saturating_sub(prev_cancel_rbf_reserved);
        if additional_reserved > 0 {
            require!(
                self.data().cur_available_protocol_fee >= additional_reserved,
                "Insufficient protocol fee"
            );
            self.data_mut().cur_available_protocol_fee -= additional_reserved;
            self.data_mut().cur_reserved_protocol_fee += additional_reserved;
        }
        self.internal_unwrap_mut_btc_pending_info(&original_btc_pending_verify_id)
            .do_cancel(gas_fee, prev_cancel_rbf_reserved.max(excess_gas_fee));
        self.set_rbf_pending_info(
            &original_btc_pending_verify_id,
            btc_pending_info,
            cancel_withdraw_rbf_psbt,
            true,
        )
    }

    pub fn internal_force_cancel_withdraw(
        &mut self,
        btc_pending_sign_id: &String,
        refund: bool,
    ) -> PromiseOrValue<bool> {
        let btc_pending_info = self.internal_unwrap_btc_pending_info(btc_pending_sign_id);
        // Once every input is signed the transaction can be broadcast, so its
        // UTXOs must only be released by a confirmed (cancel) transaction.
        btc_pending_info.assert_withdraw_original_pending_sign_tx();
        // A signature requested shortly before is public in the MPC receipt
        // even if its callback fails, so wait until none can still arrive.
        let now = nano_to_sec(env::block_timestamp());
        let max_btc_tx_pending_sec = self.internal_config().max_btc_tx_pending_sec;
        require!(
            now - btc_pending_info.create_time_sec > max_btc_tx_pending_sec
                && now - btc_pending_info.last_sign_time_sec > max_btc_tx_pending_sec,
            "Withdraw is not stuck yet"
        );

        let btc_pending_info = self.internal_remove_btc_pending_info(btc_pending_sign_id);
        let utxo_storage_keys = btc_pending_info.get_psbt().get_utxo_storage_keys();
        let account_id = btc_pending_info.account_id;
        require!(
            self.internal_unwrap_mut_account(&account_id)
                .btc_pending_sign_ids
                .remove(btc_pending_sign_id),
            "Internal error"
        );

        let mut balances = vec![];
        for (utxo_storage_key, vutxo) in utxo_storage_keys.iter().zip(btc_pending_info.vutxos) {
            balances.push(U128::from(u128::from(vutxo.get_amount())));
            require!(
                self.data_mut()
                    .utxos
                    .insert(utxo_storage_key.clone(), vutxo)
                    .is_none(),
                "UTXO already exist"
            );
        }

        // No fee has been taken yet: the withdraw fee is only collected on burn.
        let amount = btc_pending_info.transfer_amount;
        if !refund {
            self.data_mut().acc_collected_protocol_fee += amount;
            self.data_mut().cur_available_protocol_fee += amount;
        }

        Event::UtxoAdded {
            utxo_storage_keys,
            balances: Some(balances),
        }
        .emit();
        Event::ForceCancelWithdraw {
            account_id: &account_id,
            btc_pending_id: btc_pending_sign_id,
            amount: U128(amount),
            refund,
        }
        .emit();

        if refund {
            self.internal_transfer_nbtc(&account_id, amount).into()
        } else {
            PromiseOrValue::Value(true)
        }
    }
}
