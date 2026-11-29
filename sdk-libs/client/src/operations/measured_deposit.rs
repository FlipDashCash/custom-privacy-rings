//! Open the proof-authenticated descriptor in a finalized measured SPP deposit.

use async_trait::async_trait;
use borsh::BorshDeserialize;
use custom_ring_interface::{
    actual_output::{ActualOutputIxData, MEASURED_NOTE_RING_DATA_HASH},
    stream::{DeliveredSlot, SlotSecret},
    AuditorMessage, InstructionTag, ParsedTransact, RecordForm, RecordKind, RingRail,
    RingTransactData, SlotBody,
};
use solana_address::Address;
use solana_signature::Signature;
use spr_event::{
    EncryptedRingDepositOutput, EventKind, GeneralEvent, OutputDataEncoding, SplTransfer,
    ENCRYPTED_RING_DEPOSIT_SCHEME,
};
use spr_event_parser::ParsedInstruction;
use spr_hasher::{
    primitives::{hash_bytes, is_canonical_bn254_scalar_be, right_align},
    Hasher, Poseidon,
};
use spr_interface::{
    instruction::{DepositAssetKind, RingDepositIxDataRef},
    pda,
    tree_slot::tree_id_field,
    UTXO_DOMAIN,
};
use spr_keypair::{hash::owner_hash, ShieldedAddress, X25519Keypair, X25519Pubkey};
use spr_transaction::{utxo::owner_utxo_hash, OutputSlot, ShieldedTransaction, SOL_MINT};
use zeroize::Zeroizing;
use zolana_ring_keys::{RingDeliveryRequest, RingKeys};
use zolana_ring_transaction::{
    is_contributory, open_recipient_body, published_nullifier_pk, AnonymousOutput, OpenedBody,
    OpenedRecipientBody, RingAssets,
};

use crate::{
    disclosure::{canonical, AuditEnvelope},
    exactly_one,
    origin::{ConfirmedEventKind, RingOrigin, TransactionOrigin},
    AnonymousError, AuditError, AuditedOutput, AuditedTransaction, AuditedUtxo, OutputOpening,
    RingOwnerTag, UtxoOwner,
};

const RECOVERY_MAGIC: &[u8; 8] = b"CRADNOTE";
const DESCRIPTOR_SLOT: u8 = 1;

/// A trusted provider of finalized Solana instruction and event history for measured recovery.
#[async_trait]
pub trait MeasuredDepositOrigin: Sync {
    async fn measured_origin(
        &self,
        signature: Signature,
        event_index: u16,
        ring: Address,
    ) -> Result<RingOrigin, AuditError>;
}

#[async_trait]
impl<T: TransactionOrigin> MeasuredDepositOrigin for T {
    async fn measured_origin(
        &self,
        signature: Signature,
        event_index: u16,
        ring: Address,
    ) -> Result<RingOrigin, AuditError> {
        self.finalized_origin(signature, event_index, ring).await
    }
}

fn invalid() -> AuditError {
    AuditError::ConfirmedEventMismatch
}

fn decode(payload: &[u8]) -> Result<Option<EncryptedRingDepositOutput>, AuditError> {
    if payload.first() != Some(&OutputDataEncoding::ENCRYPTED_TAG)
        || payload.get(5) != Some(&ENCRYPTED_RING_DEPOSIT_SCHEME)
    {
        return Ok(None);
    }
    let OutputDataEncoding::Encrypted(body) =
        OutputDataEncoding::try_from_slice(payload).map_err(|_| invalid())?
    else {
        return Err(invalid());
    };
    let deposit = EncryptedRingDepositOutput::try_from_slice(&body[1..]).map_err(|_| invalid())?;
    if !deposit.encrypted.ciphertext.starts_with(RECOVERY_MAGIC) {
        return Ok(None);
    }
    if deposit.data_hash.is_some()
        || deposit.ring_data_hash != MEASURED_NOTE_RING_DATA_HASH
        || deposit.amount == 0
    {
        return Err(invalid());
    }
    Ok(Some(deposit))
}

pub(crate) struct MeasuredDeposit<'a> {
    transaction: &'a ShieldedTransaction,
    slot: &'a OutputSlot,
    body: EncryptedRingDepositOutput,
    ring: Address,
    event_index: u16,
}

impl<'a> MeasuredDeposit<'a> {
    pub(crate) fn of(transaction: &'a ShieldedTransaction) -> Result<Option<Self>, AuditError> {
        let mut decoded = None;
        for slot in &transaction.output_slots {
            if let Some(body) = decode(&slot.payload)? {
                decoded = Some((slot, body));
                break;
            }
        }
        let Some((slot, body)) = decoded else {
            return Ok(None);
        };
        let ring = Address::new_from_array(body.ring_program_id);
        let event_index = transaction
            .event_index
            .ok_or(AuditError::MissingEventIndex)?;
        if transaction.output_slots.len() != 1
            || transaction.ring_program_id != Some(ring)
            || !transaction.proofless
            || !transaction.nullifiers.is_empty()
            || !transaction.messages.is_empty()
            || transaction.tx_viewing_pk.is_some()
            || transaction.salt.is_some()
        {
            return Err(invalid());
        }
        Ok(Some(Self {
            transaction,
            slot,
            body,
            ring,
            event_index,
        }))
    }

    fn descriptor(&self) -> Result<ParsedTransact<'_>, AuditError> {
        let Some((&selector, frame)) =
            self.body.encrypted.ciphertext[RECOVERY_MAGIC.len()..].split_first()
        else {
            return Err(invalid());
        };
        let Some((&tag, frame)) = frame.split_first() else {
            return Err(invalid());
        };
        if selector != DESCRIPTOR_SLOT || tag != InstructionTag::Transfer as u8 {
            return Err(invalid());
        }
        let parsed = RingTransactData::parse(frame, RingRail::Anonymous)
            .map_err(|error| AuditError::InvalidTransactData(error.to_string()))?;
        let data = parsed.data();
        if !data.no_spend
            || !data.public_owners
            || data.has_data
            || data.ring_data
            || data.entry
            || data.vouched
            || data.outputs.len() != 2
            || data.outputs.iter().any(|output| output.is_exit())
            || self.body.encrypted.salt != *data.salt
            || self.body.encrypted.tx_viewing_pk
                != custom_ring_interface::tagged_x25519(data.tx_viewing_u)
        {
            return Err(invalid());
        }
        Ok(parsed)
    }

    fn open_descriptor(
        &self,
        parsed: &ParsedTransact<'_>,
        secret: &SlotSecret,
    ) -> Result<OpenedRecipientBody, AuditError> {
        let output = &parsed.data().outputs[usize::from(DESCRIPTOR_SLOT)];
        let SlotBody::Recipient(ciphertext) = output.body else {
            return Err(invalid());
        };
        let opened = open_recipient_body(ciphertext, secret, RecordForm::default())?;
        if opened.record.kind != RecordKind::Ring
            || opened.record.amount != 1
            || opened.record.mint != self.body.asset
        {
            return Err(invalid());
        }
        Ok(opened)
    }

    fn bind(&self, origin: &RingOrigin) -> Result<(), AuditError> {
        if origin.event.kind() != ConfirmedEventKind::MeasuredDeposit {
            return Err(invalid());
        }
        origin.bind_indexed(self.transaction, self.ring)
    }

    pub(crate) fn commitment(&self) -> &[u8; 32] {
        &self.slot.output_context.hash
    }

    pub(crate) async fn open_for_wallet<K: RingKeys + ?Sized>(
        &self,
        keys: &K,
        address: &ShieldedAddress,
        assets: &RingAssets,
        viewing_pubkey: X25519Pubkey,
        check_tag: bool,
        origin: Option<&dyn MeasuredDepositOrigin>,
    ) -> Result<Option<OpenedBody>, AnonymousError> {
        let opening = self
            .open_for_key(keys, address, assets, viewing_pubkey, check_tag)
            .map_err(|error| AnonymousError::MeasuredDeposit(Box::new(error)))?;
        if opening.is_none() {
            return Ok(None);
        }
        let signature = self.transaction.tx_signature;
        let bound = match origin {
            Some(origin) => {
                origin
                    .measured_origin(signature, self.event_index, self.ring)
                    .await
            }
            None => Err(AuditError::Unavailable {
                signature,
                message: "measured recovery requires finalized Solana RPC history".into(),
            }),
        }
        .map_err(|error| AnonymousError::MeasuredDeposit(Box::new(error)))?;
        self.bind(&bound)
            .map_err(|error| AnonymousError::MeasuredDeposit(Box::new(error)))?;
        Ok(opening)
    }

    fn open_for_key<K: RingKeys + ?Sized>(
        &self,
        keys: &K,
        address: &ShieldedAddress,
        assets: &RingAssets,
        viewing_pubkey: X25519Pubkey,
        check_tag: bool,
    ) -> Result<Option<OpenedBody>, AuditError> {
        let parsed = self.descriptor()?;
        let data = parsed.data();
        let tx_viewing_pk = X25519Pubkey::from_bytes(self.body.encrypted.tx_viewing_pk)?;
        if !is_contributory(&tx_viewing_pk) {
            return Err(invalid());
        }
        let first_nullifier = *data.first_nullifier().map_err(|_| invalid())?;
        if !is_canonical_bn254_scalar_be(&first_nullifier) {
            return Err(invalid());
        }
        let secret = Zeroizing::new(exactly_one(keys.ring_delivery_secrets(&[
            RingDeliveryRequest {
                viewing_pubkey,
                tx_viewing_pk,
                salt: self.body.encrypted.salt,
                output_index: DESCRIPTOR_SLOT.into(),
                first_nullifier,
            },
        ])?)?);
        let secret = SlotSecret::new(*secret)?;
        if check_tag && secret.anonymous_slot_tag()? != self.slot.view_tag {
            return Ok(None);
        }
        let Ok(mut opened) = self.open_descriptor(&parsed, &secret) else {
            return Ok(None);
        };
        let mut reader = AnonymousOutput {
            owner: address,
            assets,
            ring: self.ring,
            tree_id: self.slot.output_context.tree_id,
            utxo_hash: data.outputs[usize::from(DESCRIPTOR_SLOT)].hash,
        };
        let Some(OpenedBody::Note(note) | OpenedBody::UnknownMint(note)) =
            reader.open_body(&opened)?
        else {
            return Ok(None);
        };
        let owner = owner_hash(&address.signing_pubkey, &note.nullifier_pk)?;
        if owner_utxo_hash(&owner, &note.utxo.blinding)? != self.body.owner_utxo_hash {
            return Ok(None);
        }
        reader.utxo_hash = self.commitment();
        opened.record.amount = self.body.amount;
        opened.record.ring_data_hash = self.body.ring_data_hash;
        Ok(reader.open_body(&opened)?)
    }
}

/// Open the single published deposit for its configured auditor, using only finalized provenance.
pub fn open_measured_deposit_for_auditor(
    transaction: &ShieldedTransaction,
    origin: &RingOrigin,
    auditor: &X25519Keypair,
) -> Result<AuditedTransaction, AuditError> {
    let deposit = MeasuredDeposit::of(transaction)?.ok_or_else(invalid)?;
    deposit.bind(origin)?;
    let parsed = deposit.descriptor()?;
    let data = parsed.data();
    let layout = parsed.audit_stream();
    let message = data.auditor_message();
    let message = AuditorMessage::parse(&message, layout, 0).ok_or(AuditError::DisclosureLayout)?;
    let tx_viewing_pk = X25519Pubkey::from_bytes(deposit.body.encrypted.tx_viewing_pk)?;
    let opened = AuditEnvelope {
        eph_u: X25519Pubkey::from_bytes(*message.eph_pk)?.u(),
        salt: data.salt,
        ciphertext: message.envelope,
    }
    .open(auditor, layout)?;
    if opened.tx_viewing_key.pubkey() != tx_viewing_pk {
        return Err(AuditError::TxViewingKeyMismatch);
    }
    if opened.real_inputs != 0 {
        return Err(invalid());
    }
    let recipients = opened.recipient_keys(message.recipient_keys)?;
    let recipient = recipients
        .get(usize::from(DESCRIPTOR_SLOT))
        .ok_or(AuditError::DisclosureLayout)?;
    let agreement = Zeroizing::new(opened.tx_viewing_key.ecdh(recipient)?);
    let secret = DeliveredSlot {
        agreement: &agreement,
        tx_viewing_pk: tx_viewing_pk.as_bytes(),
        recipient_viewing_pk: recipient.as_bytes(),
        salt: data.salt,
        output_index: DESCRIPTOR_SLOT.into(),
        first_nullifier: data.first_nullifier().map_err(|_| invalid())?,
    }
    .secret()?;
    let record = deposit.open_descriptor(&parsed, &secret)?.record;
    canonical(record.blinding)?;
    let owner = published_nullifier_pk(&record).map_or(UtxoOwner::Unresolved, |nullifier_pk| {
        UtxoOwner::Keyed { nullifier_pk }
    });
    let utxo = AuditedUtxo {
        owner_key: record.owner_key,
        owner,
        asset: hash_bytes(&record.mint)?,
        mint: Some(Address::new_from_array(record.mint)),
        amount: deposit.body.amount,
        blinding: record.blinding,
        data_hash: Some([0; 32]),
        ring_data_hash: Some(MEASURED_NOTE_RING_DATA_HASH),
    };
    let context = &deposit.slot.output_context;
    if owner.nullifier_pk().is_some()
        && utxo.commitment(context.tree_id, Some(deposit.ring))? != Some(context.hash)
    {
        return Err(invalid());
    }
    Ok(AuditedTransaction {
        tx_signature: transaction.tx_signature,
        slot: transaction.slot,
        tx_viewing_pk,
        outputs: vec![AuditedOutput {
            slot_index: 0,
            context: context.clone(),
            opening: OutputOpening::Ring {
                utxo,
                owner_tag: RingOwnerTag(deposit.slot.view_tag),
            },
        }],
        payload_errors: Vec::new(),
        real_inputs: 0,
        nullifiers: Vec::new(),
        entries: Vec::new(),
        voucher: None,
    })
}

/// Match the event to the direct Custom Ring caller and the exact deposit it forwarded.
pub(crate) fn validate_measured_event(
    ring: Address,
    caller: &ParsedInstruction,
    source: &ParsedInstruction,
    emitted: &ParsedInstruction,
    event: &GeneralEvent,
) -> Result<(), AuditError> {
    let request = ActualOutputIxData::parse(&caller.data[1..]).map_err(|_| invalid())?;
    let cert = request.parse_certificate().map_err(|_| invalid())?;
    let deposit = RingDepositIxDataRef::from_bytes(&source.data[1..]).map_err(|_| invalid())?;
    let ([asset], [entry], [output], [settled]) = (
        deposit.assets.as_slice(),
        deposit.deposits.as_slice(),
        event.outputs.as_slice(),
        event.spl_transfers.as_slice(),
    ) else {
        return Err(invalid());
    };
    let (mint, transfer_asset) = match (asset, source.accounts.get(4..)) {
        (DepositAssetKind::Sol, Some([_, _])) => (SOL_MINT.to_bytes(), None),
        (DepositAssetKind::Spl { .. }, Some([_, mint, _, _])) => {
            (mint.to_bytes(), Some(mint.to_bytes()))
        }
        _ => return Err(invalid()),
    };
    let body = decode(&output.data)?.ok_or_else(invalid)?;
    let data = cert.transact().data();
    let descriptor = data
        .outputs
        .get(usize::from(DESCRIPTOR_SLOT))
        .ok_or_else(invalid)?;
    if emitted.data.get(1) != Some(&(EventKind::Deposit as u8))
        || source.accounts.first().map(|address| address.to_bytes()) != Some(event.output_tree)
        || source.accounts.get(2) != Some(&pda::ring_auth(&ring).0)
        || !event.inputs.is_empty()
        || !event.messages.is_empty()
        || event.tx_viewing_pk != [0; 33]
        || event.salt != [0; 16]
        || *asset != request.asset
        || entry.asset_index != 0
        || entry.amount < request.minimum_output
        || body.amount != entry.amount
        || body.asset != mint
        || body.ring_program_id != ring.to_bytes()
        || body.owner_utxo_hash != *entry.owner_utxo_hash
        || body.owner_utxo_hash != request.owner_utxo_hash
        || body.ring_data_hash != *entry.ring_data_hash
        || body.encrypted.ciphertext != entry.encrypted.ciphertext
        || body.encrypted.ciphertext != cert.recovery_body()
        || body.encrypted.tx_viewing_pk != custom_ring_interface::tagged_x25519(data.tx_viewing_u)
        || body.encrypted.tx_viewing_pk != *entry.encrypted.tx_viewing_pk
        || body.encrypted.salt != *entry.encrypted.salt
        || body.encrypted.salt != *data.salt
        || output.view_tag != *entry.view_tag
        || output.view_tag != descriptor.owner_tag
        || *settled
            != (SplTransfer {
                is_deposit: true,
                amount: body.amount,
                asset: transfer_asset,
            })
    {
        return Err(invalid());
    }
    Ok(())
}

/// Both hashes have the same owner/blinding commitment, certified on-chain at amount one.
pub(crate) fn check_commitment(
    transaction: &ShieldedTransaction,
    ring: Address,
) -> Result<(), AuditError> {
    let deposit = MeasuredDeposit::of(transaction)?.ok_or_else(invalid)?;
    if deposit.ring != ring || transaction.ring_config != Some(pda::ring_auth(&ring).0) {
        return Err(invalid());
    }
    let parsed = deposit.descriptor()?;
    let descriptor = parsed.data().outputs[usize::from(DESCRIPTOR_SLOT)];
    let tree = tree_id_field(deposit.slot.output_context.tree_id);
    let asset = hash_bytes(&deposit.body.asset)?;
    let ring_id = hash_bytes(ring.as_array())?;
    let hash = |amount: u64, ring_data: &[u8; 32]| -> Result<[u8; 32], AuditError> {
        let ring_hash = Poseidon::hashv(&[ring_data, &ring_id])?;
        Ok(Poseidon::hashv(&[
            &right_align(&UTXO_DOMAIN.to_be_bytes()),
            &tree,
            &asset,
            &right_align(&amount.to_be_bytes()),
            &[0; 32],
            &ring_hash,
            &deposit.body.owner_utxo_hash,
        ])?)
    };
    if hash(1, &[0; 32])? != *descriptor.hash
        || hash(deposit.body.amount, &MEASURED_NOTE_RING_DATA_HASH)? != *deposit.commitment()
    {
        return Err(invalid());
    }
    Ok(())
}
