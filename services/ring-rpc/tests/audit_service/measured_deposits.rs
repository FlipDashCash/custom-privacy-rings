use super::*;
use custom_ring_interface::actual_output::MEASURED_NOTE_RING_DATA_HASH;
use spr_keypair::{PublicKey, ShieldedAddress};
use zolana_ring_client::{
    rpc::{GetWalletStatusResponse, WalletNoteStatus, GET_WALLET_STATUS},
    ConfirmedRingOrigins,
};

#[path = "../../../../sdk-libs/client/tests/common/measured.rs"]
mod measured_fixture;

fn measured_deposit(
    fixture: &Fixture,
    wallet: &Keypair,
    key: &NullifierKey,
    amount: u64,
    slot: u64,
) -> (ShieldedTransaction, RingOrigin) {
    let owner = ShieldedAddress {
        signing_pubkey: PublicKey::from_ed25519(wallet.pubkey().as_array()),
        nullifier_pubkey: key.pubkey().expect("nullifier public key"),
        viewing_pubkey: X25519Keypair::from_bytes(&[0x40; 32]).pubkey(),
    };
    let measured = measured_fixture::deposit(
        RING,
        &owner,
        fixture.auditor.pubkey(),
        SOL_MINT,
        amount,
        slot,
    );
    let origin = ConfirmedRingOrigins {
        signature: measured.row.tx_signature,
        transaction: serde_json::from_value(measured.canonical).expect("RPC transaction"),
        ring: RING,
    }
    .read_finalized()
    .expect("finalized origin")
    .remove(&0)
    .expect("deposit event");
    (measured.row, origin)
}

fn measured_source(
    fixture: &Fixture,
    deposits: Vec<(ShieldedTransaction, RingOrigin)>,
) -> StaticSource {
    let (rows, origins): (Vec<_>, Vec<_>) = deposits.into_iter().unzip();
    let mut source = fixture.source().with_transactions(rows);
    source.next_cursor = None;
    source.configs.get_mut(&RING).expect("ring").mode = RingMode::Anonymous;
    source
        .confirmed_origins
        .extend(
            source
                .transactions
                .iter()
                .zip(origins)
                .map(|(row, origin)| {
                    (
                        (row.tx_signature, row.event_index.expect("ordinal")),
                        origin,
                    )
                }),
        );
    source
}

#[tokio::test]
async fn finalized_measured_deposits_open_for_granted_audit_and_the_recipient() {
    let fixture = Fixture::new();
    let owner = Keypair::new_from_array([0x60; 32]);
    let exposed_owner = Keypair::new_from_array([0x61; 32]);
    let key = NullifierKey::from_secret([0x12; 31]);
    let zero = NullifierKey::from_secret([0; 31]);
    let deposits = [
        (&owner, &key, 71_950_123),
        (&exposed_owner, &zero, 13_842_000),
    ];
    let mut hashes = Vec::new();
    let rows = deposits
        .iter()
        .enumerate()
        .map(|(index, (wallet, key, amount))| {
            let (row, origin) = measured_deposit(&fixture, wallet, key, *amount, index as u64 + 1);
            hashes.push(Hash(row.output_slots[0].output_context.hash));
            (row, origin)
        })
        .collect();
    let source = measured_source(&fixture, rows);
    source
        .tracking
        .enroll(owner.pubkey().as_array(), &key, &fixture.auditor.pubkey());
    let store = Store::open("sqlite::memory:", 1).await.expect("store");
    let hub = Arc::new(
        Hub::builder(source, identity(GENESIS))
            .with_origins(origins())
            .with_store(store)
            .local(RING, fixture.auditor.clone())
            .expect("hub"),
    );
    let service = hub.service(None).expect("service");
    service.backfill_utxos().await.expect("backfill");
    let module = rpc_module(hub).expect("module");

    let audit: GetDecryptedTransactionsResponse = module
        .call(
            GET_DECRYPTED_TRANSACTIONS,
            as_object(signed_request(
                &delegate(),
                target(RING),
                unix_now().unwrap(),
            )),
        )
        .await
        .expect("granted audit");
    assert_eq!(audit.value.items.len(), deposits.len());
    assert!(audit.value.skipped.is_empty());
    let by_hash: GetAuditedUtxosResponse = module
        .call(GET_AUDITED_UTXOS, as_object(utxos_request(hashes.clone())))
        .await
        .expect("audited notes");
    let refused = module
        .call::<_, GetDecryptedTransactionsResponse>(
            GET_DECRYPTED_TRANSACTIONS,
            as_object(signed_request(&owner, target(RING), unix_now().unwrap())),
        )
        .await;
    assert!(refused.is_err(), "the recipient holds no ring-wide grant");

    for (index, (wallet, key, amount)) in deposits.into_iter().enumerate() {
        let item = &audit.value.items[index];
        let [output] = item.outputs.as_slice() else {
            panic!("expected one deposited output");
        };
        let utxo = output.utxo.as_ref().expect("measured opening");
        assert_eq!(item.real_inputs, 0);
        assert!(item.nullifiers.is_empty());
        assert!(item.spenders.is_empty());
        assert!(item.withdrawals.is_empty());
        assert!(item.payload_errors.is_empty());
        assert_eq!(output.slot_index, 0);
        assert_eq!(output.output_context.hash, hashes[index]);
        assert_eq!(utxo.amount, amount);
        assert_eq!(utxo.owner_key.0, wallet.pubkey());
        assert_eq!(utxo.nullifier_pk, Some(Hash(key.pubkey().unwrap())));
        assert_eq!(utxo.mint.map(|mint| mint.0), Some(SOL_MINT));
        assert_eq!(
            utxo.ring_data_hash,
            Some(Hash(MEASURED_NOTE_RING_DATA_HASH))
        );

        let stored = by_hash.value.utxos[index].as_ref().expect("projected note");
        assert_eq!(stored.utxo_hash, hashes[index]);
        assert_eq!(stored.utxo.amount, amount);
        assert_eq!(stored.utxo.ring_data_hash, utxo.ring_data_hash);

        let activity_request = WalletActivity::read(target(RING), wallet.pubkey())
            .sign(wallet)
            .expect("signed activity");
        let activity: GetWalletActivityResponse = module
            .call(
                PagedRead::WalletActivity.method(),
                as_object(activity_request),
            )
            .await
            .expect("wallet activity");
        let [activity] = activity.value.items.as_slice() else {
            panic!("expected only the owner's deposit");
        };
        let WalletView::Recipient {
            outputs,
            withdrawals,
        } = &activity.view
        else {
            panic!("expected a recipient view");
        };
        assert_eq!(outputs.as_slice(), std::slice::from_ref(output));
        assert!(withdrawals.is_empty());

        let status_request = WalletStatusRequest::new(target(RING), wallet.pubkey())
            .sign(wallet)
            .expect("signed status");
        let status: GetWalletStatusResponse = module
            .call(GET_WALLET_STATUS, as_object(status_request))
            .await
            .expect("wallet status");
        let [note] = status.notes.as_slice() else {
            panic!("expected one wallet note");
        };
        assert_eq!(note.utxo_hash, hashes[index]);
        assert_eq!(note.amount, amount);
        assert_eq!(note.ring_data_hash, utxo.ring_data_hash);
        if index == 0 {
            assert_eq!(note.status, WalletNoteStatus::Unspent);
            assert_eq!(status.balances[0].amount, amount);
        } else {
            assert_eq!(note.status, WalletNoteStatus::ExposedIfSpent);
            assert!(status.balances.is_empty());
        }
    }
}

#[tokio::test]
async fn an_altered_measured_deposit_neither_opens_nor_enters_the_projection() {
    let fixture = Fixture::new();
    let owner = Keypair::new_from_array([0x60; 32]);
    let (mut row, origin) = measured_deposit(
        &fixture,
        &owner,
        &NullifierKey::from_secret([0x12; 31]),
        71_950_123,
        1,
    );
    let hash = Hash(row.output_slots[0].output_context.hash);
    *row.output_slots[0]
        .payload
        .last_mut()
        .expect("recovery body") ^= 1;
    let source = measured_source(&fixture, vec![(row, origin)]);
    let service = fixture.hub(source).service(None).expect("service");
    service.backfill_utxos().await.expect("backfill");
    let audit = read_at(&service, None).await;
    assert!(audit.value.items.is_empty());
    let [skipped] = audit.value.skipped.as_slice() else {
        panic!("expected a skipped measured deposit");
    };
    assert_eq!(skipped.reason, SkippedReason::InvalidAuditData);
    let notes = service
        .audited_utxos(&utxos_request(vec![hash]))
        .await
        .expect("audited note read");
    assert!(notes.value.utxos[0].is_none());
}
