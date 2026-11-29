//! Native preparation of measured deposits. No funds are moved by preparation.
//!
//! The amount-one certificate authenticates ownership and auditor access; it is not a
//! spend authorization. The native SPP reservation and measured settlement execute
//! atomically in the Ring program. Applications must approve the complete transaction.

use custom_ring_interface::{
    actual_output::{ActualOutputIxData, ACTUAL_OUTPUT_FORMAT},
    storage::StorageRegistry,
    CustomRingError, InputTrees, InstructionTag, PlainGroth16Proof, RingAccount, RingRail,
    RingTransactData, RootRead, MEMBER_REGISTRY_EMPTY_ROOT, STORAGE_PROGRAM_ID,
};
use solana_address::Address;
use solana_instruction::{AccountMeta, Instruction};
use spr_client::{
    prover::indexed::{IndexedTransferPreparation, IndexedTransferRail},
    AsyncRpc,
};
use spr_interface::{
    instruction::{CircuitId, DepositAssetKind, InterfaceTransfer, TransactProof, NO_UTXO_ROOT},
    pda, N_PUBLIC_SLOTS, PROGRAM_ID_PUBKEY, SOL_INTERFACE, SPL_TOKEN_2022_PROGRAM_ID,
    SPL_TOKEN_PROGRAM_ID,
};
use spr_keypair::{NullifierKey, PublicKey, ShieldedKeypair};
use spr_program::{
    instruction::{
        DepositAsset, TransactInterfaceTransferAccounts, TransactSolTransferAccounts,
        TransactSplDepositAccounts,
    },
    program::ACCOUNT_BLINDING_SEED,
    ADDRESS_TREE_ID,
};
use spr_transaction::{
    instructions::transact::{ConfidentialTransaction, ExternalData, SppProofInputs},
    utxo::{derive_output_blinding_seed, derive_transact_output_blinding, SppProofInputUtxo},
    Mint, SppProofOutputUtxo, SOL_MINT,
};
use zolana_ring_keys::RingAddress;

use crate::{
    client::{RingClient, RingIndexerBackend},
    fetch_asset_id_async,
    pipeline::{AnonymousPayment, HiddenOwner, NoteData},
    tree_id, CustomRing, CustomRingTransfer, CustomRingTransferInput, RingError,
};

const RESERVATION_OWNER_SEED: &[u8] = b"actual_output_reservation";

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

/// Public certificate material. Never populate this with a funded spend's private blinding.
#[derive(Clone)]
pub struct ActualOutputDescriptor {
    pub ring: CustomRing,
    pub asset: Address,
    pub output_tree: Address,
    pub registries: Vec<Address>,
    pub owner_utxo_hash: [u8; 32],
    pub private_tx_blinding: [u8; 32],
    pub zero_change_owner_utxo_hash: [u8; 32],
    /// Tagged canonical stock frame; the builder omits only its zero SPP proof slot.
    pub certificate: Vec<u8>,
    pub nullifier_root_index: u16,
    pub reservation_proof: TransactProof,
}

/// Unsigned settlement parameters. The caller retains responsibility for signing,
/// source-account isolation, simulation, expiry and the surrounding composition.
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
        || params.recipient.ring_program_id != params.ring.program_id()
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
        let account = rpc.get_account(policy.records).await?.ok_or_else(invalid)?;
        if account.owner != STORAGE_PROGRAM_ID {
            return Err(invalid());
        }
        let records = StorageRegistry::from_data(&account.data).ok_or_else(invalid)?;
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
    let mint_address = asset_mint(params.asset);
    let mint = Mint::new(mint_address, fetch_asset_id_async(rpc, mint_address).await?);
    let mut transaction = ConfidentialTransaction::new_deposit_with_ring(
        tree_id(rpc, params.output_tree).await?,
        params.reservation_payer,
        params.ring.program_id(),
    )?;
    let settlement = match params.asset {
        DepositAsset::Sol => {
            transaction.deposit_sol(1, params.authority)?;
            TransactInterfaceTransferAccounts::Sol(TransactSolTransferAccounts {
                recipient: params.authority,
            })
        }
        DepositAsset::Spl(spl) => {
            check_token_program(spl.token_program)?;
            transaction.deposit(mint, 1, spl.user_token)?;
            TransactInterfaceTransferAccounts::SplDeposit(TransactSplDepositAccounts {
                mint: spl.mint,
                spl_interface: pda::spl_interface(&spl.mint),
                token_authority: params.authority,
                user_token_account: spl.user_token,
                token_program: spl.token_program,
            })
        }
    };
    // Match PreparedRingDeposit: a fresh, unenrolled zero-key sender owns only
    // the synthetic zero-SOL change. It never signs a public transaction.
    let mut sender = ShieldedKeypair::new_ed25519()?;
    sender.nullifier_key = NullifierKey::from_secret([0; 31]);
    let transfer = CustomRingTransfer::new(CustomRingTransferInput {
        ring: params.ring,
        sender: &sender,
        nullifier_key: Some(&sender.nullifier_key),
        transaction,
    })
    .with_interface_transfer_accounts(vec![settlement])
    .spend_public(sender.shielded_address()?.solana_address()?)
    .with_payment(AnonymousPayment {
        to: RingAddress {
            recipient: params.recipient.recipient,
            ring_program_id: params.recipient.ring_program_id,
            list_salt: params.recipient.list_salt,
        },
        asset: mint,
        amount: 1,
        reply: None,
        data: NoteData::default(),
    })?;
    let certificate = transfer.prove_measured_certificate(client).await?;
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
        asset: mint_address,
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
    let prepared = IndexedTransferPreparation {
        transaction: reservation_inputs(input, payer)?,
        rail: IndexedTransferRail::Confidential,
    }
    .prepare(&NullifierKey::from_secret([0; 31]))?;
    let proven = client.prover().prove_indexed(&prepared).await?;
    let data = proven.data;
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
        || proven.input_tree_ids != [ADDRESS_TREE_ID]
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
        || asset_mint(params.asset) != descriptor.asset
    {
        return Err(invalid());
    }
    let system = solana_sdk_ids::system_program::ID;
    let (kind, group) = match params.asset {
        DepositAsset::Sol => (
            DepositAssetKind::Sol,
            vec![
                AccountMeta::new_readonly(system, false),
                AccountMeta::new(Address::new_from_array(SOL_INTERFACE), false),
            ],
        ),
        DepositAsset::Spl(spl) => {
            check_token_program(spl.token_program)?;
            if params.keep_lamports != 0 {
                return Err(invalid());
            }
            (
                DepositAssetKind::Spl {
                    spl_interface_bump: pda::spl_interface_bump(spl.mint.as_array()),
                },
                vec![
                    AccountMeta::new_readonly(spl.token_program, false),
                    AccountMeta::new_readonly(spl.mint, false),
                    AccountMeta::new(spl.user_token, false),
                    AccountMeta::new(pda::spl_interface(&spl.mint), false),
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
    let body = wincode::serialize(&request).map_err(|_| invalid())?;
    ActualOutputIxData::parse(&body)?;
    let restored = request.parse_certificate()?.recovery_body();
    if restored.get(9..) != Some(descriptor.certificate.as_slice()) {
        return Err(invalid());
    }
    let (owner, input) = reservation_input(descriptor.ring, descriptor.owner_utxo_hash)?;
    let tree = pda::tree(ADDRESS_TREE_ID);
    let mut accounts = vec![AccountMeta::new_readonly(descriptor.ring.policy_pda(), false)];
    accounts.extend(descriptor.registries.iter().map(|key| AccountMeta::new_readonly(*key, false)));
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
    data.extend(body);
    Ok(Instruction { program_id: descriptor.ring.program_id(), accounts, data })
}

fn compact_certificate(certificate: &[u8]) -> Result<Vec<u8>, RingError> {
    let (&tag, frame) = certificate.split_first().ok_or_else(invalid)?;
    if tag != InstructionTag::Transfer as u8 {
        return Err(invalid());
    }
    let parsed = RingTransactData::parse(frame, RingRail::Anonymous)?;
    let data = parsed.data();
    if !data.no_spend || !data.public_owners || data.has_data || data.ring_data
        || data.entry || data.vouched || data.policy.is_some() || !data.approval.is_empty()
        || data.own_revision.is_some_and(|revision| revision.value() != 0)
        || data.outputs.len() != 2 || data.outputs.iter().any(|output| output.is_exit())
        || !matches!(data.interface_transfers.as_slice(),
            [InterfaceTransfer::SolDeposit { amount: 1 }]
            | [InterfaceTransfer::SplDeposit { amount: 1, .. }])
        || bytemuck::bytes_of(data.spp_proof).iter().any(|byte| *byte != 0)
        || data.encode()?.as_slice() != frame
    {
        return Err(invalid());
    }
    // The stock frame ends in nullifiers and TreeContext values. Use the stock
    // TreeContext codec for their variable widths, never search for zero bytes.
    let encode_context = |context| wincode::serialize(&context).map_err(|_| invalid());
    let trees_len = match data.input_trees {
        InputTrees::One(context) => encode_context(context)?.len(),
        InputTrees::Two { first, second, .. } => data.nullifiers.len().div_ceil(8)
            + encode_context(first)?.len() + encode_context(second)?.len(),
    };
    let width = core::mem::size_of::<PlainGroth16Proof>();
    let offset = certificate.len()
        .checked_sub(data.nullifiers.len() * 32 + trees_len + width)
        .ok_or_else(invalid)?;
    if certificate[offset..offset + width].iter().any(|byte| *byte != 0) {
        return Err(invalid());
    }
    Ok([&certificate[..offset], &certificate[offset + width..]].concat())
}

fn asset_mint(asset: DepositAsset) -> Address {
    match asset { DepositAsset::Sol => SOL_MINT, DepositAsset::Spl(spl) => spl.mint }
}

fn check_token_program(program: Address) -> Result<(), RingError> {
    if program.as_array() != &SPL_TOKEN_PROGRAM_ID
        && program.as_array() != &SPL_TOKEN_2022_PROGRAM_ID {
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
