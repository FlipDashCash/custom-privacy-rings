//! Native preparation of measured deposits. No funds are moved by preparation.
//!
//! The amount-one certificate authenticates ownership and auditor access; it is not a
//! spend authorization. The native SPP reservation and measured settlement execute
//! atomically in the Ring program. Applications must approve the complete transaction.

use custom_ring_interface::{
    actual_output::{ActualOutputIxData, ACTUAL_OUTPUT_FORMAT},
    CustomRingError, InstructionTag, RingRail, RingTransactData, RootRead,
    MEMBER_REGISTRY_EMPTY_ROOT,
};
use solana_address::Address;
use solana_instruction::{AccountMeta, Instruction};
use spr_client::{AsyncRpc, IndexerRpcConfig};
use spr_interface::{
    instruction::{
        instruction_data::transact::NO_UTXO_ROOT, CircuitId, DepositAssetKind, InterfaceTransfer,
        TransactProof,
    },
    pda, N_PUBLIC_SLOTS, PROGRAM_ID_PUBKEY, SPL_TOKEN_2022_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID,
};
use spr_keypair::{NullifierKey, PublicKey};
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
    tree_id, CustomRing, RingError,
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
    pub output_tree: Address,
    pub asset: DepositAsset,
    pub authority: Address,
    pub reservation_payer: Address,
}

/// A prepared certificate and its one-use SPP address proof.
#[derive(Clone)]
pub struct ActualOutputDescriptor {
    ring: CustomRing,
    asset: DepositAsset,
    authority: Address,
    reservation_payer: Address,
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
    if !policy.measured_deposits_enabled()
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
    }
    let prepared = PreparedRingDeposit::draw_measured(&params, output_tree_id, rpc).await?;
    let certificate = prepared.prove_measured_certificate(client).await?;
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
    if params.minimum_output == 0
        || !(1..=2).contains(&descriptor.registries.len())
        || params.asset != descriptor.asset
        || params.authority != descriptor.authority
        || params.reservation_payer != descriptor.reservation_payer
    {
        return Err(invalid());
    }
    let system = solana_sdk_ids::system_program::ID;
    let (kind, leg, group) = match descriptor.asset {
        DepositAsset::Sol => (
            DepositAssetKind::Sol,
            InterfaceTransfer::SolDeposit { amount: 1 },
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
                InterfaceTransfer::SplDeposit {
                    amount: 1,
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
        certificate: compact_certificate(
            &descriptor.certificate,
            leg,
            descriptor.registries.len() == 2,
        )?,
        nullifier_root_index: descriptor.nullifier_root_index,
        reservation_proof: descriptor.reservation_proof,
    };
    let restored = request.parse_certificate()?.transact().data().encode()?;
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

fn compact_certificate(
    certificate: &[u8],
    leg: InterfaceTransfer,
    own: bool,
) -> Result<Vec<u8>, RingError> {
    let (&tag, frame) = certificate.split_first().ok_or_else(invalid)?;
    if tag != InstructionTag::Transfer as u8 {
        return Err(invalid());
    }
    let parsed = RingTransactData::parse(frame, RingRail::Anonymous)?;
    let data = parsed.data();
    let proof = bytemuck::bytes_of(data.spp_proof);
    if !data.no_spend
        || !data.public_owners
        || data.has_data
        || data.ring_data
        || data.entry
        || data.vouched
        || data.policy.is_some()
        || !data.approval.is_empty()
        || data.own_revision.map(|revision| revision.value()) != own.then_some(0)
        || data.outputs.len() != 2
        || data.outputs.iter().any(|output| output.is_exit())
        || data.interface_transfers.as_slice() != [leg]
        || proof.iter().any(|byte| *byte != 0)
        || data.encode()?.as_slice() != frame
    {
        return Err(invalid());
    }
    // The stock parser borrows the proof from the original frame. Use that
    // byte range directly, including when the variable-length tail changes.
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
#[path = "actual_output_tests.rs"]
mod tests;
