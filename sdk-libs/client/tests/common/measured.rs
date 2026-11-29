//! A measured SPP deposit with a sealed stock descriptor and synthetic chain metadata.

use custom_ring_interface::{
    actual_output::{ActualOutputIxData, ACTUAL_OUTPUT_FORMAT, MEASURED_NOTE_RING_DATA_HASH},
    stream::slot_tag,
    CustomRingProof, FrameExtensions, InputTrees, NamedRoots, PlainGroth16Proof, RailAuthorization,
    RecordForm, RecordKind, RingOutput, RingTransactData, SlotBody,
};
use serde_json::{json, Value};
use solana_address::Address;
use solana_signature::Signature;
use spr_event::{
    encode_encrypted_ring_deposit_output, encode_event_instruction, tag, EncryptedRingDepositData,
    EncryptedRingDepositOutput, EventKind, GeneralEvent, OutputUtxo, SplTransfer,
};
use spr_interface::{
    instruction::{
        DepositAssetKind, InterfaceTransfer, RingDepositEntry, RingDepositIxData, TransactProof,
        TreeContext,
    },
    pda, SHIELDED_POOL_PROGRAM_ID,
};
use spr_keypair::{hash::owner_hash, ShieldedAddress, ViewingKey, X25519Pubkey};
use spr_transaction::{
    utxo::{owner_utxo_hash, ProofInputUtxo},
    OutputContext, OutputSlot, ShieldedTransaction, SOL_MINT,
};
use zolana_ring_client::{AuditStreamSeal, FrameEncode};
use zolana_ring_keys::{AuditEvidence, DeliveredSlot, OutputRecord};
use zolana_ring_transaction::{record_key, RecipientBody};

const POOL: Address = Address::new_from_array(SHIELDED_POOL_PROGRAM_ID);
const TREE_ID: u16 = 2;
const BLINDING: [u8; 32] = [9; 32];

pub struct Fixture {
    pub row: ShieldedTransaction,
    pub canonical: Value,
}

pub fn deposit(
    ring: Address,
    owner: &ShieldedAddress,
    auditor: X25519Pubkey,
    mint: Address,
    amount: u64,
    slot: u64,
) -> Fixture {
    deposit_with_tag(ring, owner, auditor, mint, amount, slot, [8; 32])
}

pub fn deposit_with_tag(
    ring: Address,
    owner: &ShieldedAddress,
    auditor: X25519Pubkey,
    mint: Address,
    amount: u64,
    slot: u64,
    request_tag: [u8; 32],
) -> Fixture {
    let leaf_index = slot + 3;
    let mut signature = [23; 64];
    signature[..8].copy_from_slice(&slot.to_le_bytes());
    let signature = Signature::from(signature);
    let tree = pda::tree(TREE_ID);
    let ring_auth = pda::ring_auth(&ring).0;
    let reserve_account = Address::new_from_array([42; 32]);
    let payer = Address::new_from_array([43; 32]);
    let (transfer, asset) = if mint == SOL_MINT {
        (
            InterfaceTransfer::SolDeposit { amount: 1 },
            DepositAssetKind::Sol,
        )
    } else {
        (
            InterfaceTransfer::SplDeposit {
                amount: 1,
                spl_interface_bump: 249,
            },
            DepositAssetKind::Spl {
                spl_interface_bump: 249,
            },
        )
    };
    let owner_hash = owner_hash(&owner.signing_pubkey, &owner.nullifier_pubkey).unwrap();
    let owner_utxo_hash = owner_utxo_hash(&owner_hash, &BLINDING).unwrap();
    let commitment = |amount, ring_data| {
        ProofInputUtxo::new(owner_hash, &mint, amount, &BLINDING, TREE_ID)
            .unwrap()
            .with_ring(ring_data, &Some(ring))
            .unwrap()
            .hash()
            .unwrap()
    };
    let viewing = ViewingKey::from_canonical_bytes(&[
        8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 64,
    ])
    .unwrap();
    let salt = [7; 16];
    let first_nullifier = [3; 32];
    let tx_pubkey = viewing.pubkey();
    let recipient = owner.viewing_pubkey;
    let secret = DeliveredSlot {
        agreement: &viewing.ecdh(&recipient).unwrap(),
        tx_viewing_pk: tx_pubkey.as_bytes(),
        recipient_viewing_pk: recipient.as_bytes(),
        salt: &salt,
        output_index: 1,
        first_nullifier: &first_nullifier,
    }
    .secret()
    .unwrap();
    let tag = slot_tag(request_tag);
    let form = RecordForm::default();
    let body = RecipientBody {
        record: &OutputRecord {
            kind: RecordKind::Ring,
            amount: 1,
            owner_key: owner.signing_pubkey.confidential_view_tag().unwrap(),
            mint: mint.to_bytes(),
            blinding: BLINDING,
            key: record_key(RecordKind::Ring, owner.nullifier_pubkey),
            ..Default::default()
        },
        form,
        payload: None,
    }
    .seal(&secret)
    .unwrap();
    let zero_body = vec![0; body.len()];
    let descriptor_hash = commitment(1, [0; 32]);
    let proof: CustomRingProof = bytemuck::Zeroable::zeroed();
    let spp_proof: PlainGroth16Proof = bytemuck::Zeroable::zeroed();
    let tree_context = TreeContext {
        utxo_tree_root_index: 0,
        nullifier_tree_root_index: 0,
    };
    let mut frame = RingTransactData {
        authorization: RailAuthorization::AnonymousPublic,
        n_in: 1,
        n_out: 2,
        proof: &proof,
        tracking_revision: Default::default(),
        named_roots: NamedRoots::TrackingOnly,
        spl_withdrawal_owners: &[],
        approval: Default::default(),
        no_spend: true,
        expiry_unix_ts: 0,
        tx_viewing_u: &tx_pubkey.u(),
        salt: &salt,
        extensions: FrameExtensions::default(),
        interface_transfers: vec![transfer],
        has_data: false,
        ring_data: false,
        entry: false,
        wide_owners: false,
        outputs: vec![
            RingOutput {
                hash: &[17; 32],
                owner_tag: [0; 32],
                body: SlotBody::Recipient(&zero_body),
                record: &zero_body,
            },
            RingOutput {
                hash: &descriptor_hash,
                owner_tag: tag,
                body: SlotBody::Recipient(&body),
                record: &body,
            },
        ],
        replies: None,
        envelope: &[],
        recipient_keys: &[],
        vouched: false,
        private_tx_hash: &[0; 32],
        spp_proof: &spp_proof,
        nullifiers: &[first_nullifier],
        input_trees: InputTrees::One(tree_context),
    };
    let sealed = AuditStreamSeal {
        layout: frame.audit_stream().unwrap(),
        tx_viewing_key: &viewing,
        salt: &salt,
        real_inputs: 0,
        evidence: AuditEvidence::None,
        recipient_keys: vec![recipient.u(), recipient.u()],
        voucher: None,
    }
    .seal(&auditor)
    .unwrap();
    frame.envelope = &sealed.envelope;
    frame.recipient_keys = &sealed.keys;
    let compact_frame = frame.encode().unwrap();
    let tree_len = wincode::serialized_size(&tree_context).unwrap() as usize;
    let proof_end = compact_frame.len() - first_nullifier.len() - tree_len;
    let proof_start = proof_end - std::mem::size_of::<PlainGroth16Proof>();
    let request = ActualOutputIxData {
        format: ACTUAL_OUTPUT_FORMAT,
        minimum_output: amount,
        keep_lamports: 0,
        owner_utxo_hash,
        private_tx_blinding: [0; 32],
        zero_change_owner_utxo_hash: [0; 32],
        asset,
        certificate: [
            &[custom_ring_interface::tag::TRANSFER],
            &compact_frame[..proof_start],
            &compact_frame[proof_end..],
        ]
        .concat(),
        nullifier_root_index: 0,
        reservation_proof: TransactProof::zeroed(),
    };
    let encrypted = EncryptedRingDepositData {
        tx_viewing_pk: *tx_pubkey.as_bytes(),
        salt,
        ciphertext: request.parse_certificate().unwrap().recovery_body(),
    };
    let deposit = RingDepositIxData {
        assets: vec![asset],
        deposits: vec![RingDepositEntry {
            asset_index: 0,
            view_tag: tag,
            owner_utxo_hash,
            amount,
            ring_data_hash: MEASURED_NOTE_RING_DATA_HASH,
            encrypted: encrypted.clone(),
        }],
    };
    let payload = encode_encrypted_ring_deposit_output(EncryptedRingDepositOutput {
        owner_utxo_hash,
        asset: mint.to_bytes(),
        amount,
        data_hash: None,
        ring_program_id: ring.to_bytes(),
        ring_data_hash: MEASURED_NOTE_RING_DATA_HASH,
        encrypted,
    });
    let hash = commitment(amount, MEASURED_NOTE_RING_DATA_HASH);
    let event = GeneralEvent {
        inputs: Vec::new(),
        outputs: vec![OutputUtxo {
            view_tag: tag,
            utxo_hash: hash,
            data: payload.clone(),
        }],
        messages: Vec::new(),
        tx_viewing_pk: [0; 33],
        salt: [0; 16],
        first_output_leaf_index: leaf_index,
        output_tree: tree.to_bytes(),
        spl_transfers: vec![SplTransfer {
            is_deposit: true,
            amount,
            asset: (mint != SOL_MINT).then(|| mint.to_bytes()),
        }],
    };
    let row = ShieldedTransaction {
        slot,
        tx_signature: signature,
        event_index: Some(0),
        tx_viewing_pk: None,
        salt: None,
        output_slots: vec![OutputSlot {
            view_tag: tag,
            output_context: OutputContext {
                hash,
                tree_id: TREE_ID,
                leaf_index,
            },
            payload,
        }],
        messages: Vec::new(),
        nullifiers: Vec::new(),
        proofless: true,
        ring_config: Some(ring_auth),
        ring_program_id: Some(ring),
    };
    let wrapper = [
        &[custom_ring_interface::tag::SETTLE_ACTUAL_OUTPUT][..],
        &wincode::serialize(&request).unwrap(),
    ]
    .concat();
    let source = [&[tag::RING_DEPOSIT][..], &deposit.serialize().unwrap()].concat();
    let emitted = encode_event_instruction(EventKind::Deposit, &event);
    let accounts = if mint == SOL_MINT {
        vec![3, 0, 4, 2, 5, 0]
    } else {
        vec![3, 0, 4, 2, 5, 6, 0, 0]
    };
    let account_keys =
        [payer, ring, POOL, tree, ring_auth, reserve_account, mint].map(|key| key.to_string());
    let canonical = json!({
        "slot": slot,
        "transaction": {
            "signatures": [signature.to_string()],
            "message": {
                "header": {
                    "numRequiredSignatures": 1,
                    "numReadonlySignedAccounts": 0,
                    "numReadonlyUnsignedAccounts": 1
                },
                "accountKeys": account_keys,
                "recentBlockhash": Address::default().to_string(),
                "instructions": [
                    {
                        "programIdIndex": 1,
                        "accounts": [0],
                        "data": bs58::encode(wrapper).into_string(),
                        "stackHeight": null
                    }
                ]
            }
        },
        "meta": {
            "err": null,
            "status": { "Ok": null },
            "fee": 5000,
            "preBalances": [],
            "postBalances": [],
            "innerInstructions": [{
                "index": 0,
                "instructions": [
                    {
                        "programIdIndex": 2,
                        "accounts": accounts,
                        "data": bs58::encode(source).into_string(),
                        "stackHeight": 2
                    },
                    {
                        "programIdIndex": 2,
                        "accounts": [],
                        "data": bs58::encode(emitted).into_string(),
                        "stackHeight": 3
                    }
                ]
            }]
        },
        "version": 1
    });
    Fixture { row, canonical }
}
