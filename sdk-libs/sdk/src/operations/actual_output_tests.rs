//! Structural tests only: the deliberately zero proofs are not executable proofs.
use super::*;
use bytemuck::Zeroable;
use custom_ring_interface::{
    cosign::ApprovalMask, storage::Revision, CustomRingProof, FrameExtensions, FramedSenderBundle,
    InputTrees, PlainGroth16Proof, RingOutput, SlotBody, RING_RECORD_LEN, SENDER_BUNDLE_LEN,
};
use spr_interface::instruction::TreeContext;

const DESCRIPTOR_AUTHORITY: Address = Address::new_from_array([13; 32]);
const RESERVATION_PAYER: Address = Address::new_from_array([14; 32]);
const SOL_LEG: InterfaceTransfer = InterfaceTransfer::SolDeposit { amount: 1 };
const SPL_LEG: InterfaceTransfer = InterfaceTransfer::SplDeposit {
    amount: 1,
    spl_interface_bump: 254,
};

fn certificate(spl: bool, own: bool, two_trees: bool) -> Vec<u8> {
    let zero = [0; 32];
    let proof = CustomRingProof::zeroed();
    let spp_proof = PlainGroth16Proof::zeroed();
    let record = vec![0; RING_RECORD_LEN];
    let sender = vec![0; SENDER_BUNDLE_LEN];
    let nullifiers = [[0; 32], [0; 32]];
    let context = TreeContext {
        utxo_tree_root_index: 11,
        nullifier_tree_root_index: 12,
    };
    let mut data = RingTransactData {
        rail: RingRail::Anonymous,
        n_in: if two_trees { 2 } else { 1 },
        n_out: 2,
        proof: &proof,
        tracking_revision: Revision::from(0),
        own_revision: own.then(|| Revision::from(0)),
        policy: None,
        spl_withdrawal_owners: &[],
        approval: ApprovalMask::default(),
        no_spend: true,
        public_owners: true,
        expiry_unix_ts: u32::MAX,
        tx_viewing_u: &zero,
        salt: &[0; 16],
        extensions: FrameExtensions::default(),
        interface_transfers: vec![if spl { SPL_LEG } else { SOL_LEG }],
        has_data: false,
        ring_data: false,
        entry: false,
        wide_owners: false,
        outputs: (0..2)
            .map(|_| RingOutput {
                hash: &zero,
                owner_tag: zero,
                body: SlotBody::Recipient(&record),
                record: &record,
            })
            .collect(),
        replies: None,
        sender: Some(FramedSenderBundle {
            tag: &zero,
            body: &sender,
        }),
        envelope: &[],
        recipient_keys: &[],
        vouched: false,
        private_tx_hash: &zero,
        anonymous: None,
        in_proof_owner: None,
        spp_proof: &spp_proof,
        nullifiers: &nullifiers[..if two_trees { 2 } else { 1 }],
        input_trees: if two_trees {
            InputTrees::Two {
                first: context,
                second: TreeContext {
                    utxo_tree_root_index: NO_UTXO_ROOT,
                    nullifier_tree_root_index: 9,
                },
                second_inputs: 2,
            }
        } else {
            InputTrees::One(context)
        },
    };
    let stream = data.audit_stream().unwrap();
    let envelope = vec![0; stream.envelope().len];
    let keys = vec![0; stream.keys_len()];
    data.envelope = &envelope;
    data.recipient_keys = &keys;
    [vec![InstructionTag::Transfer as u8], data.encode().unwrap()].concat()
}

fn descriptor() -> ActualOutputDescriptor {
    ActualOutputDescriptor {
        ring: CustomRing::new(Address::new_from_array([9; 32])),
        asset: DepositAsset::Sol,
        authority: DESCRIPTOR_AUTHORITY,
        reservation_payer: RESERVATION_PAYER,
        output_tree: pda::tree(1),
        registries: vec![Address::new_from_array([10; 32])],
        owner_utxo_hash: [7; 32],
        private_tx_blinding: [9; 32],
        zero_change_owner_utxo_hash: [8; 32],
        certificate: certificate(false, false, false),
        nullifier_root_index: 0x1234,
        reservation_proof: TransactProof {
            a: [10; 32],
            b: [11; 128],
            c: [12; 32],
        },
    }
}

#[test]
fn stock_parser_restores_exactly_the_omitted_proof_for_all_tree_forms() {
    for spl in [false, true] {
        for own in [false, true] {
            for two in [false, true] {
                let full = certificate(spl, own, two);
                let compact =
                    compact_certificate(&full, if spl { SPL_LEG } else { SOL_LEG }, own).unwrap();
                assert_eq!(full.len() - compact.len(), 128);
                let request = ActualOutputIxData {
                    format: ACTUAL_OUTPUT_FORMAT,
                    minimum_output: 1,
                    keep_lamports: 0,
                    owner_utxo_hash: [7; 32],
                    private_tx_blinding: [9; 32],
                    zero_change_owner_utxo_hash: [8; 32],
                    asset: if spl {
                        DepositAssetKind::Spl {
                            spl_interface_bump: 254,
                        }
                    } else {
                        DepositAssetKind::Sol
                    },
                    certificate: compact,
                    nullifier_root_index: 0,
                    reservation_proof: TransactProof::zeroed(),
                };
                assert_eq!(
                    &request.parse_certificate().unwrap().recovery_body()[9..],
                    full
                );
            }
        }
    }
}

#[test]
fn reservation_contains_only_a_native_address_and_compact_padding() {
    let ring = descriptor().ring;
    let (owner, input) = reservation_input(ring, [7; 32]).unwrap();
    assert_eq!(
        owner,
        Address::find_program_address(&[RESERVATION_OWNER_SEED], &ring.program_id()).0
    );
    assert!(input.is_address());
    assert!(!input.requires_inclusion());
    assert_eq!(input.tree_id, ADDRESS_TREE_ID);
    let inputs = reservation_inputs(input, Address::new_from_array([12; 32])).unwrap();
    assert_eq!(inputs.output_tree_id, ADDRESS_TREE_ID);
    assert_eq!(inputs.input_utxos.len(), 1);
    assert_eq!(inputs.output_utxos.len(), 2);
    assert!(inputs
        .output_utxos
        .iter()
        .all(SppProofOutputUtxo::is_compact));
    assert!(inputs.external_data.outputs.is_empty());
    assert!(inputs.external_data.interface_transfers.is_empty());
    assert_eq!(inputs.external_data.expiry_unix_ts, u64::MAX);
    assert_eq!(inputs.external_data.tx_viewing_pk[0], 4);
    let (_, again) = reservation_input(ring, [7; 32]).unwrap();
    assert_eq!(inputs.input_utxos[0].nullifier(), again.nullifier());
    assert!(reservation_input(ring, [0xff; 32]).is_err());
}

#[test]
fn settlement_round_trips_through_the_protocol_schema() {
    let descriptor = descriptor();
    let authority = Address::new_from_array([13; 32]);
    let payer = Address::new_from_array([14; 32]);
    let instruction = build_settle_actual_output_instruction(ActualOutputSettlementParams {
        descriptor: &descriptor,
        authority,
        reservation_payer: payer,
        asset: DepositAsset::Sol,
        minimum_output: (1 << 53) + 3,
        keep_lamports: 11,
    })
    .unwrap();
    assert_eq!(instruction.data[..2], [67, ACTUAL_OUTPUT_FORMAT]);
    let decoded = ActualOutputIxData::parse(&instruction.data[1..]).unwrap();
    assert_eq!(decoded.minimum_output, (1 << 53) + 3);
    assert_eq!(decoded.keep_lamports, 11);
    assert_eq!(decoded.owner_utxo_hash, descriptor.owner_utxo_hash);
    assert_eq!(decoded.nullifier_root_index, 0x1234);
    assert_eq!(decoded.reservation_proof, descriptor.reservation_proof);
    assert_eq!(instruction.accounts[2], AccountMeta::new(payer, true));
    assert_eq!(instruction.accounts[8], AccountMeta::new(authority, true));
    assert_eq!(instruction.accounts.len(), 13);
}

#[test]
fn refuses_zero_minimum_and_noncanonical_certificate() {
    let mut descriptor = descriptor();
    let build = |descriptor: &ActualOutputDescriptor, minimum_output| {
        build_settle_actual_output_instruction(ActualOutputSettlementParams {
            descriptor,
            authority: Address::new_from_array([13; 32]),
            reservation_payer: Address::new_from_array([14; 32]),
            asset: DepositAsset::Sol,
            minimum_output,
            keep_lamports: 0,
        })
    };
    assert!(build(&descriptor, 0).is_err());
    descriptor.certificate.push(0);
    assert!(build(&descriptor, 1).is_err());
}

#[test]
fn refuses_changes_to_prepared_authority_payer_or_asset() {
    let descriptor = descriptor();
    let other = Address::new_from_array([15; 32]);
    let spl = DepositAsset::Spl(crate::DepositSplAccounts {
        mint: other,
        user_token: Address::new_from_array([16; 32]),
        token_program: Address::new_from_array(SPL_TOKEN_PROGRAM_ID),
    });
    let params = || ActualOutputSettlementParams {
        descriptor: &descriptor,
        authority: DESCRIPTOR_AUTHORITY,
        reservation_payer: RESERVATION_PAYER,
        asset: DepositAsset::Sol,
        minimum_output: 1,
        keep_lamports: 0,
    };
    for changed in [
        ActualOutputSettlementParams {
            authority: other,
            ..params()
        },
        ActualOutputSettlementParams {
            reservation_payer: other,
            ..params()
        },
        ActualOutputSettlementParams {
            asset: spl,
            ..params()
        },
    ] {
        assert!(build_settle_actual_output_instruction(changed).is_err());
    }
}

#[test]
fn compact_certificate_requires_the_exact_asset_leg_and_own_revision() {
    let full = certificate(true, true, false);
    assert!(compact_certificate(&full, SPL_LEG, true).is_ok());
    assert!(compact_certificate(&full, SOL_LEG, true).is_err());
    assert!(compact_certificate(&full, SPL_LEG, false).is_err());
    let wrong_bump = InterfaceTransfer::SplDeposit {
        amount: 1,
        spl_interface_bump: 253,
    };
    assert!(compact_certificate(&full, wrong_bump, true).is_err());
}

/// Export an explicitly non-cryptographic transport vector for the TypeScript
/// compatibility test. No secrets, funded notes or valid proofs are exported.
#[test]
#[ignore = "requires an explicit output path for the Rust/TypeScript transport exchange"]
fn export_transport_vector_when_requested() {
    let path =
        std::env::var("RING_MEASURED_RUST_WIRE_VECTOR").expect("set the Rust vector output path");
    let descriptor = descriptor();
    let authority = Address::new_from_array([13; 32]);
    let payer = Address::new_from_array([14; 32]);
    let minimum = (1u64 << 53) + 3;
    let instruction = build_settle_actual_output_instruction(ActualOutputSettlementParams {
        descriptor: &descriptor,
        authority,
        reservation_payer: payer,
        asset: DepositAsset::Sol,
        minimum_output: minimum,
        keep_lamports: 11,
    })
    .unwrap();
    let vector = serde_json::json!({
        "kind": "measured-deposit-transport-test-only",
        "ringProgramId": descriptor.ring.program_id().to_string(),
        "asset": descriptor.asset.mint().to_string(),
        "outputTree": descriptor.output_tree.to_string(),
        "registries": descriptor.registries.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "ownerUtxoHash": hex::encode(descriptor.owner_utxo_hash),
        "privateTxBlinding": hex::encode(descriptor.private_tx_blinding),
        "zeroChangeOwnerUtxoHash": hex::encode(descriptor.zero_change_owner_utxo_hash),
        "certificate": hex::encode(&descriptor.certificate),
        "nullifierRootIndex": descriptor.nullifier_root_index,
        "proof": {"a": hex::encode(descriptor.reservation_proof.a),
                  "b": hex::encode(descriptor.reservation_proof.b),
                  "c": hex::encode(descriptor.reservation_proof.c)},
        "authority": authority.to_string(), "reservationPayer": payer.to_string(),
        "minimumOutput": minimum.to_string(), "keepLamports": "11",
        "data": hex::encode(instruction.data),
        "accounts": instruction.accounts.iter().map(|account| serde_json::json!({
            "address": account.pubkey.to_string(),
            "role": u8::from(account.is_writable) | (u8::from(account.is_signer) << 1),
        })).collect::<Vec<_>>(),
    });
    std::fs::write(path, serde_json::to_vec_pretty(&vector).unwrap()).unwrap();
}

/// Import the output of the existing TypeScript builder, not a second hand-coded codec.
#[test]
#[ignore = "requires the vector emitted by the TypeScript builder"]
fn import_typescript_transport_vector_when_requested() {
    let path = std::env::var("RING_MEASURED_TS_WIRE_VECTOR")
        .expect("set the TypeScript vector input path");
    let vector: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(vector["kind"], "measured-deposit-transport-test-only");
    let wire = hex::decode(vector["data"].as_str().unwrap()).unwrap();
    assert_eq!(wire[0], InstructionTag::SettleActualOutput as u8);
    let parsed = ActualOutputIxData::parse(&wire[1..]).unwrap();
    assert_eq!(wincode::serialize(&parsed).unwrap(), wire[1..]);
    let full = hex::decode(vector["certificate"].as_str().unwrap()).unwrap();
    assert_eq!(
        &parsed.parse_certificate().unwrap().recovery_body()[9..],
        full
    );
    assert_eq!(
        parsed.minimum_output,
        vector["minimumOutput"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    );
    assert_eq!(
        parsed.keep_lamports,
        vector["keepLamports"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    );
    assert_eq!(
        parsed.nullifier_root_index,
        vector["nullifierRootIndex"].as_u64().unwrap() as u16
    );
}

#[test]
fn certificate_refuses_a_nonzero_synthetic_spp_proof() {
    let mut full = certificate(false, false, false);
    let context = TreeContext {
        utxo_tree_root_index: 11,
        nullifier_tree_root_index: 12,
    };
    let offset = full.len() - 32 - wincode::serialize(&context).unwrap().len() - 128;
    full[offset] = 1;
    assert!(compact_certificate(&full, SOL_LEG, false).is_err());
}
