//! Native preparation of measured deposits. No funds are moved by preparation.
//!
//! The amount-one certificate authenticates ownership and auditor access; it is not a
//! spend authorization. The native SPP reservation and measured settlement execute
//! atomically in the Ring program. Applications must approve the complete transaction.

use custom_ring_interface::{
    actual_output::{ActualOutputIntent, ActualOutputIxData, ACTUAL_OUTPUT_FORMAT},
    CustomRingError, InstructionTag, RingMode, RingRail, RingTransactData, RootRead,
    MEMBER_REGISTRY_EMPTY_ROOT,
};
use solana_address::Address;
use solana_instruction::{AccountMeta, Instruction};
use spl_token_2022_interface::{
    extension::{
        transfer_fee::TransferFeeConfig, BaseStateWithExtensions, ExtensionType,
        PodStateWithExtensions,
    },
    pod::PodMint,
};
use spr_client::{AsyncRpc, IndexerRpcConfig};
use spr_interface::{
    instruction::{
        instruction_data::transact::NO_UTXO_ROOT, CircuitId, DepositAssetKind, TransactProof,
    },
    pda, N_PUBLIC_SLOTS, PROGRAM_ID_PUBKEY, SPL_TOKEN_2022_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID,
};
use spr_keypair::{viewing_key::ViewTag, NullifierKey, PublicKey};
use spr_program::{instruction::DepositAsset, ADDRESS_TREE_ID};
use spr_transaction::{
    instructions::transact::{ExternalData, SppProofInputs},
    utxo::{derive_output_blinding_seed, derive_transact_output_blinding, SppProofInputUtxo},
    SppProofOutputUtxo, SOL_MINT,
};
use zolana_ring_keys::RingAddress;

use crate::{
    client::{RingClient, RingIndexerBackend},
    deposit::PreparedRingDeposit,
    live_registry,
    pipeline::HiddenOwner,
    tree_id, CustomRing, FrameEncode, RingError,
};

const RESERVATION_OWNER_SEED: &[u8] = b"actual_output_reservation";
// spr_program::program::ACCOUNT_BLINDING_SEED, which is gated on the
// on-chain compression feature. SPP interprets this as a big-endian field.
const ACCOUNT_BLINDING_SEED: [u8; 32] = {
    let mut seed = [0; 32];
    seed[31] = 1;
    seed
};

/// Inputs for an amount-one certificate, not the amount ultimately deposited.
/// The recipient and its viewing keys must not be used as public funders or payers.
pub struct ActualOutputDescriptorParams<'a> {
    pub ring: CustomRing,
    pub recipient: &'a RingAddress,
    /// The recipient's one-use request tag. Bootstrap tags are refused.
    pub request_tag: ViewTag,
    pub output_tree: Address,
    pub asset: DepositAsset,
    pub authority: Address,
    pub reservation_payer: Address,
    pub minimum_output: u64,
    /// SOL only; measured after reservation and tree fees.
    pub keep_lamports: u64,
    /// Exact on-chain certificate expiry, in Unix seconds.
    pub expiry_unix_ts: u32,
}

/// A prepared certificate and its one-use SPP address proof.
#[derive(Clone)]
pub struct ActualOutputDescriptor {
    ring: CustomRing,
    asset: DepositAsset,
    authority: Address,
    reservation_payer: Address,
    minimum_output: u64,
    keep_lamports: u64,
    expiry_unix_ts: u32,
    output_tree: Address,
    registries: Vec<Address>,
    owner_utxo_hash: [u8; 32],
    private_tx_blinding: [u8; 32],
    zero_change_owner_utxo_hash: [u8; 32],
    /// Tagged canonical stock frame; the builder omits only its zero SPP proof slot.
    certificate: Vec<u8>,
    nullifier_root_index: u16,
    reservation_proof: TransactProof,
}

impl ActualOutputDescriptor {
    /// The certified owner commitment that selects the one-use reservation.
    pub fn owner_utxo_hash(&self) -> [u8; 32] {
        self.owner_utxo_hash
    }
}

/// The source and signers must match preparation. The caller retains responsibility
/// for signing, source-account isolation, simulation, expiry and the composition.
pub struct ActualOutputSettlementParams<'a> {
    pub descriptor: &'a ActualOutputDescriptor,
    pub authority: Address,
    pub reservation_payer: Address,
    pub asset: DepositAsset,
    pub minimum_output: u64,
    /// SOL only. Measured after the reservation, including any tree-fee debit.
    pub keep_lamports: u64,
    pub expiry_unix_ts: u32,
}

/// Private bridge from the existing public-owner transfer pipeline.
pub(crate) struct MeasuredCertificate {
    pub output_tree: Address,
    pub registries: Vec<Address>,
    pub owner_utxo_hash: [u8; 32],
    pub private_tx_blinding: [u8; 32],
    pub zero_change_owner_utxo_hash: [u8; 32],
    pub certificate: Vec<u8>,
}

/// Prepare one Ring certificate and one native SPP reservation proof. No synthetic
/// deposit SPP proof is generated, and neither transaction is submitted here.
pub async fn prepare_actual_output_descriptor<R: AsyncRpc, I: RingIndexerBackend>(
    client: &RingClient<R, I>,
    params: ActualOutputDescriptorParams<'_>,
) -> Result<ActualOutputDescriptor, RingError> {
    let rpc = client.zolana();
    let config = params.ring.require_config(rpc).await?;
    let policy = config.account();
    if config.mode != RingMode::Anonymous
        || !policy.measured_deposits_enabled()
        || config.has_policy
        || config.co_signer_classes.is_some()
    {
        return Err(invalid());
    }
    params.ring.require_active(rpc).await?;
    HiddenOwner::of(&params.recipient.recipient.signing_pubkey)?
        .check_signers([params.authority, params.reservation_payer])?;
    let read = RootRead::transfer(policy, false);
    if read == RootRead::Policy {
        return Err(invalid());
    }
    if read == RootRead::Own {
        let records = live_registry(policy.records, rpc).await?;
        let newest = records.newest();
        if records.ring_id != params.ring.ring_id()?
            || records.tracking_registry != policy.tracking
            || records.tracking_floor.value() != 0
            || records.next_index() != 1
            || newest.revision.value() != 0
            || newest.expires_at() != 0
            || newest.hash != MEMBER_REGISTRY_EMPTY_ROOT
        {
            return Err(invalid());
        }
    }
    let output_tree_id = tree_id(rpc, params.output_tree).await?;
    if pda::tree(output_tree_id) != params.output_tree {
        return Err(invalid());
    }
    if let DepositAsset::Spl(spl) = params.asset {
        if spl.mint == SOL_MINT || spl.user_token == pda::spl_interface(&spl.mint) {
            return Err(invalid());
        }
        check_token_program(spl.token_program)?;
        let mint = rpc.get_account(spl.mint).await?.ok_or_else(invalid)?;
        if mint.owner != spl.token_program {
            return Err(invalid());
        }
        if spl.token_program == SPL_TOKEN_2022_PROGRAM_ID.into() {
            reject_positive_transfer_fee(&mint.data, spl.mint)?;
        }
    }
    let (source, asset_kind, mint, token_program) = match params.asset {
        DepositAsset::Sol => (params.authority.to_bytes(), 0, [0; 32], [0; 32]),
        DepositAsset::Spl(spl) => (
            spl.user_token.to_bytes(),
            1,
            spl.mint.to_bytes(),
            spl.token_program.to_bytes(),
        ),
    };
    let intent_hash = ActualOutputIntent {
        ring_program_id: params.ring.program_id().to_bytes(),
        authority: params.authority.to_bytes(),
        source,
        asset_kind,
        mint,
        token_program,
        output_tree: params.output_tree.to_bytes(),
        reservation_payer: params.reservation_payer.to_bytes(),
        minimum_output: params.minimum_output,
        keep_lamports: params.keep_lamports,
        expiry_unix_ts: params.expiry_unix_ts,
    }
    .hash()?;
    let prepared = PreparedRingDeposit::draw_measured(&params, output_tree_id, rpc).await?;
    let certificate = prepared
        .prove_measured_certificate(client, intent_hash)
        .await?;
    if certificate.output_tree != params.output_tree
        || certificate.registries != policy.root_registries(read).collect::<Vec<_>>()
    {
        return Err(invalid());
    }
    let (nullifier_root_index, reservation_proof) = prove_reservation(
        client,
        params.ring,
        certificate.owner_utxo_hash,
        params.reservation_payer,
    )
    .await?;
    Ok(ActualOutputDescriptor {
        ring: params.ring,
        asset: params.asset,
        authority: params.authority,
        reservation_payer: params.reservation_payer,
        minimum_output: params.minimum_output,
        keep_lamports: params.keep_lamports,
        expiry_unix_ts: params.expiry_unix_ts,
        output_tree: certificate.output_tree,
        registries: certificate.registries,
        owner_utxo_hash: certificate.owner_utxo_hash,
        private_tx_blinding: certificate.private_tx_blinding,
        zero_change_owner_utxo_hash: certificate.zero_change_owner_utxo_hash,
        certificate: certificate.certificate,
        nullifier_root_index,
        reservation_proof,
    })
}

fn reject_positive_transfer_fee(data: &[u8], mint: Address) -> Result<(), RingError> {
    let state = PodStateWithExtensions::<PodMint>::unpack(data).map_err(|_| invalid())?;
    if !state
        .get_extension_types()
        .map_err(|_| invalid())?
        .contains(&ExtensionType::TransferFeeConfig)
    {
        return Ok(());
    }
    let fee = state
        .get_extension::<TransferFeeConfig>()
        .map_err(|_| invalid())?;
    if [&fee.older_transfer_fee, &fee.newer_transfer_fee]
        .into_iter()
        .any(|schedule| {
            u64::from(schedule.maximum_fee) > 0 && u16::from(schedule.transfer_fee_basis_points) > 0
        })
    {
        return Err(RingError::MeasuredTransferFeeUnsupported { mint });
    }
    Ok(())
}

fn reservation_input(
    ring: CustomRing,
    commitment: [u8; 32],
) -> Result<(Address, SppProofInputUtxo), RingError> {
    let owner = Address::find_program_address(&[RESERVATION_OWNER_SEED], &ring.program_id()).0;
    Ok((
        owner,
        SppProofInputUtxo::new_address(PublicKey::from_pda(&owner), commitment, ADDRESS_TREE_ID)?,
    ))
}

fn reservation_inputs(
    input: SppProofInputUtxo,
    payer: Address,
) -> Result<SppProofInputs, RingError> {
    let seed = derive_output_blinding_seed(&input.nullifier(), &ACCOUNT_BLINDING_SEED)?;
    let mut tx_viewing_pk = [0; 33];
    tx_viewing_pk[0] = custom_ring_interface::VIEWING_PUBKEY_TAG;
    let output_utxos = (0..2)
        .map(|index| {
            Ok(SppProofOutputUtxo {
                blinding: derive_transact_output_blinding(&input.nullifier(), &seed, index)?,
                compact: true,
                ..Default::default()
            })
        })
        .collect::<Result<Vec<_>, RingError>>()?;
    Ok(SppProofInputs {
        payer,
        input_utxos: vec![input],
        output_utxos,
        blinding_seed: ACCOUNT_BLINDING_SEED,
        output_tree_id: ADDRESS_TREE_ID,
        external_data: ExternalData::new(tx_viewing_pk, [0; 16], vec![], vec![], vec![]),
        cache_accounts: Default::default(),
    })
}

async fn prove_reservation<R: AsyncRpc, I: RingIndexerBackend>(
    client: &RingClient<R, I>,
    ring: CustomRing,
    commitment: [u8; 32],
    payer: Address,
) -> Result<(u16, TransactProof), RingError> {
    let (_, input) = reservation_input(ring, commitment)?;
    let nullifier = input.nullifier();
    let rpc = client.zolana();
    let data = rpc
        .prove_transact(
            reservation_inputs(input, payer)?,
            Some(IndexerRpcConfig::at_slot(rpc.get_slot().await?)),
            &NullifierKey::from_secret([0; 31]),
        )
        .await?;
    let ([input], [root]) = (data.inputs.as_slice(), data.tree_contexts.as_slice()) else {
        return Err(invalid());
    };
    if data.circuit != CircuitId::ConfidentialSigner(1, 2, N_PUBLIC_SLOTS as u8)
        || input.tree_index != 0
        || input.nullifier_hash != nullifier
        || !data.outputs.is_empty()
        || !data.interface_transfers.is_empty()
        || !data.messages.is_empty()
        || root.utxo_tree_root_index != NO_UTXO_ROOT
    {
        return Err(invalid());
    }
    Ok((root.nullifier_tree_root_index, data.proof))
}

/// Construct the unsigned instruction. The stock wincode schema owns the ABI;
/// the compact certificate is round-tripped through the unchanged program parser.
pub fn build_settle_actual_output_instruction(
    params: ActualOutputSettlementParams<'_>,
) -> Result<Instruction, RingError> {
    let descriptor = params.descriptor;
    if params.minimum_output != descriptor.minimum_output
        || params.keep_lamports != descriptor.keep_lamports
        || params.expiry_unix_ts != descriptor.expiry_unix_ts
        || !(1..=2).contains(&descriptor.registries.len())
        || params.asset != descriptor.asset
        || params.authority != descriptor.authority
        || params.reservation_payer != descriptor.reservation_payer
    {
        return Err(invalid());
    }
    let system = solana_sdk_ids::system_program::ID;
    let (kind, group) = match descriptor.asset {
        DepositAsset::Sol => (
            DepositAssetKind::Sol,
            vec![
                AccountMeta::new_readonly(system, false),
                AccountMeta::new(pda::sol_interface(), false),
            ],
        ),
        DepositAsset::Spl(spl) => {
            if params.keep_lamports != 0 {
                return Err(invalid());
            }
            let (interface, bump) = pda::spl_interface_with_bump(&spl.mint);
            (
                DepositAssetKind::Spl {
                    spl_interface_bump: bump,
                },
                vec![
                    AccountMeta::new_readonly(spl.token_program, false),
                    AccountMeta::new_readonly(spl.mint, false),
                    AccountMeta::new(spl.user_token, false),
                    AccountMeta::new(interface, false),
                ],
            )
        }
    };
    let request = ActualOutputIxData {
        format: ACTUAL_OUTPUT_FORMAT,
        minimum_output: params.minimum_output,
        keep_lamports: params.keep_lamports,
        owner_utxo_hash: descriptor.owner_utxo_hash,
        private_tx_blinding: descriptor.private_tx_blinding,
        zero_change_owner_utxo_hash: descriptor.zero_change_owner_utxo_hash,
        asset: kind,
        certificate: compact_certificate(&descriptor.certificate)?,
        nullifier_root_index: descriptor.nullifier_root_index,
        reservation_proof: descriptor.reservation_proof,
    };
    let parsed = request.parse_certificate()?;
    if parsed.transact().data().expiry_unix_ts != descriptor.expiry_unix_ts {
        return Err(invalid());
    }
    let restored = parsed.transact().data().encode()?;
    if descriptor.certificate.get(1..) != Some(restored.as_slice()) {
        return Err(invalid());
    }
    let (owner, input) = reservation_input(descriptor.ring, descriptor.owner_utxo_hash)?;
    let tree = pda::tree(ADDRESS_TREE_ID);
    let mut accounts = vec![AccountMeta::new_readonly(
        descriptor.ring.policy_pda(),
        false,
    )];
    accounts.extend(
        descriptor
            .registries
            .iter()
            .map(|key| AccountMeta::new_readonly(*key, false)),
    );
    accounts.extend([
        AccountMeta::new(params.reservation_payer, true),
        AccountMeta::new_readonly(system, false),
        AccountMeta::new(tree, false),
        AccountMeta::new(pda::nullifier_pda(&tree, &input.nullifier()).0, false),
        AccountMeta::new_readonly(owner, false),
        AccountMeta::new(descriptor.output_tree, false),
        AccountMeta::new(params.authority, true),
        AccountMeta::new_readonly(descriptor.ring.ring_auth_pda(), false),
        AccountMeta::new_readonly(PROGRAM_ID_PUBKEY, false),
    ]);
    accounts.extend(group);
    let mut data = vec![InstructionTag::SettleActualOutput as u8];
    data.extend(wincode::serialize(&request).map_err(|_| invalid())?);
    Ok(Instruction {
        program_id: descriptor.ring.program_id(),
        accounts,
        data,
    })
}

fn compact_certificate(certificate: &[u8]) -> Result<Vec<u8>, RingError> {
    let (&tag, frame) = certificate.split_first().ok_or_else(invalid)?;
    if tag != InstructionTag::Transfer as u8 {
        return Err(invalid());
    }
    let parsed = RingTransactData::parse(frame, RingRail::Anonymous)?;
    let proof = bytemuck::bytes_of(parsed.data().spp_proof);
    if proof.iter().any(|byte| *byte != 0) {
        return Err(invalid());
    }
    // The canonical parser borrows the proof slot from the variable-length frame.
    let start = proof
        .as_ptr()
        .addr()
        .checked_sub(certificate.as_ptr().addr())
        .ok_or_else(invalid)?;
    let end = start.checked_add(proof.len()).ok_or_else(invalid)?;
    let prefix = certificate.get(..start).ok_or_else(invalid)?;
    let suffix = certificate.get(end..).ok_or_else(invalid)?;
    Ok([prefix, suffix].concat())
}

fn check_token_program(program: Address) -> Result<(), RingError> {
    if program.as_array() != &SPL_TOKEN_PROGRAM_ID
        && program.as_array() != &SPL_TOKEN_2022_PROGRAM_ID
    {
        return Err(invalid());
    }
    Ok(())
}

fn invalid() -> RingError {
    CustomRingError::InvalidSettlementAccounts.into()
}

#[cfg(test)]
mod transfer_fee_tests {
    use super::*;
    use spl_token_2022_interface::extension::{
        metadata_pointer::MetadataPointer, BaseStateWithExtensionsMut, PodStateWithExtensionsMut,
    };

    fn mint_data(older: u16, newer: u16) -> Vec<u8> {
        let mut data = vec![
            0;
            ExtensionType::try_calculate_account_len::<PodMint>(&[
                ExtensionType::TransferFeeConfig,
            ])
            .unwrap()
        ];
        let mut state =
            PodStateWithExtensionsMut::<PodMint>::unpack_uninitialized(&mut data).unwrap();
        let fee = state.init_extension::<TransferFeeConfig>(false).unwrap();
        fee.older_transfer_fee.maximum_fee = 100u64.into();
        fee.older_transfer_fee.transfer_fee_basis_points = older.into();
        fee.newer_transfer_fee.maximum_fee = 100u64.into();
        fee.newer_transfer_fee.transfer_fee_basis_points = newer.into();
        state.base.is_initialized = true.into();
        state.init_account_type().unwrap();
        data
    }

    #[test]
    fn zero_fee_extension_is_supported() {
        assert!(
            reject_positive_transfer_fee(&mint_data(0, 0), Address::new_from_array([7; 32]))
                .is_ok()
        );
    }

    #[test]
    fn either_positive_fee_schedule_is_rejected() {
        let mint = Address::new_from_array([7; 32]);
        for data in [mint_data(250, 0), mint_data(0, 250)] {
            assert!(matches!(
                reject_positive_transfer_fee(&data, mint),
                Err(RingError::MeasuredTransferFeeUnsupported { mint: found }) if found == mint
            ));
        }
    }

    #[test]
    fn metadata_pointer_mint_is_supported() {
        let mut data = vec![
            0;
            ExtensionType::try_calculate_account_len::<PodMint>(&[
                ExtensionType::MetadataPointer,
            ])
            .unwrap()
        ];
        let mut state =
            PodStateWithExtensionsMut::<PodMint>::unpack_uninitialized(&mut data).unwrap();
        state.init_extension::<MetadataPointer>(false).unwrap();
        state.base.is_initialized = true.into();
        state.init_account_type().unwrap();
        assert!(reject_positive_transfer_fee(&data, Address::new_from_array([7; 32])).is_ok());
    }

    #[test]
    fn malformed_mint_is_refused() {
        assert!(reject_positive_transfer_fee(&[1, 2], Address::new_from_array([7; 32])).is_err());
    }
}
