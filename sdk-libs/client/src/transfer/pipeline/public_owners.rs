//! A spend whose owners all sign the transaction, the one path that spends a wallet's zero-key note.

use custom_ring_interface::RingMode;
use solana_address::Address;
use spr_interface::shape::Shape;
use spr_interface::ZERO_NULLIFIER_PUBKEY;
use spr_keypair::{viewing_key::Salt, PublicKey, ShieldedAddress};
use spr_transaction::{utxo::SppProofInputUtxo, TransactionError};
use zolana_ring_transaction::RingDelivery;

use super::{
    anonymous::{check_payment_ring, AnonymousPayment, TaggedPayments},
    canonical_shape,
    owner::Owner,
    sealed, OutputSeal, Rail, RailKind, RingTransfer, SealedOutputs, Spend, Staged,
};
use crate::{viewing_history::TransferTags, CustomRingConfig, RingError};

/// The named wallet becomes public, recipients stay hidden on an anonymous ring.
pub struct PublicOwners<'a> {
    pub(super) owner: Owner<'a>,
    wallet: Address,
    /// An unenrolled wallet's only key on a tracking root.
    zero_key_change: bool,
    /// In declared order, the order of their ring outputs.
    pub(super) payments: Vec<AnonymousPayment>,
    tags: Option<TransferTags>,
    measured_expiry_unix_ts: Option<u32>,
}

pub type PublicOwnerTransfer<'a> = RingTransfer<PublicOwners<'a>>;

impl sealed::Sealed for PublicOwners<'_> {}

impl Rail for PublicOwners<'_> {
    fn kind(&self) -> RailKind<'_> {
        RailKind::PublicOwners(self)
    }
}

impl<'a> RingTransfer<Owner<'a>> {
    /// `wallet` signs in public and may spend its zero-key notes, nothing selects them for it.
    ///
    /// A program owner names its PDA here and CPI signs, any [`super::RingSender`] whose address
    /// carries `PublicKey::from_pda` holds its keys. The program requires the owner's signer flag on
    /// either key class, only hidden authorization needs an Ed25519 key.
    pub fn spend_public(self, wallet: Address) -> RingTransfer<PublicOwners<'a>> {
        RingTransfer {
            ring: self.ring,
            co_signers: self.co_signers,
            priority_fee: self.priority_fee,
            rail: PublicOwners {
                owner: self.rail,
                wallet,
                zero_key_change: false,
                payments: Vec::new(),
                tags: None,
                measured_expiry_unix_ts: None,
            },
            list_salts: self.list_salts,
            ring_salt: self.ring_salt,
            approval: self.approval,
            seal_row: self.seal_row,
            program: self.program,
        }
    }
}

impl RingTransfer<PublicOwners<'_>> {
    /// For a wallet with no tracking row, a keyed change refuses at the output check.
    #[must_use = "use the updated transfer"]
    pub fn with_zero_key_change(mut self) -> Self {
        self.rail.zero_key_change = true;
        self
    }

    /// Every ring output owner other than the wallet is paid here, before the transaction is padded.
    pub fn with_payment(mut self, payment: AnonymousPayment) -> Result<Self, RingError> {
        check_payment_ring(&payment, self.ring)?;
        payment.add_to(&mut self.rail.owner.transaction)?;
        self.rail.payments.push(payment);
        Ok(self)
    }

    /// The wallet's sender tag, the first slot sealed to its key publishes it.
    #[must_use = "use the updated transfer"]
    pub fn with_tags(mut self, tags: TransferTags) -> Self {
        self.rail.tags = Some(tags);
        self
    }

    /// Internal certificate-only expiry. Applied before the external data is sealed.
    pub(crate) fn with_measured_expiry(mut self, expiry_unix_ts: u32) -> Self {
        self.rail.measured_expiry_unix_ts = Some(expiry_unix_ts);
        self
    }

    /// Unset, staging pads to the smallest supported shape.
    pub fn with_shape(mut self, shape: Shape) -> Result<Self, RingError> {
        if !shape.is_supported() {
            return Err(TransactionError::UnsupportedShape {
                n_in: shape.n_inputs(),
                n_out: shape.n_outputs(),
            }
            .into());
        }
        self.rail.owner.shape = Some(shape);
        Ok(self)
    }
}

impl PublicOwners<'_> {
    pub(super) async fn stage(
        &self,
        config: &CustomRingConfig,
        program_salt: Option<Salt>,
    ) -> Result<Staged<'_>, RingError> {
        let sender = self.sender()?;
        if config.mode != RingMode::Anonymous {
            return self.owner.stage_signers(sender, config, program_salt);
        }
        let SealedOutputs { rail, proof_inputs } =
            self.seal_anonymous(&sender, config, program_salt)?;
        Ok(Staged {
            authority: self.owner.authority()?,
            owner_signers: proof_inputs.owner_signer_pubkeys()?,
            proof_inputs,
            rail,
            sender,
            interface_transfer_accounts: self.owner.interface_transfer_accounts.clone(),
            spend: Spend::PublicOwners,
            presealed: None,
            list_salts: Vec::new(),
        })
    }

    pub(super) fn seal(
        &self,
        config: &CustomRingConfig,
        program_salt: Option<Salt>,
    ) -> Result<SealedOutputs, RingError> {
        let sender = self.sender()?;
        match config.mode {
            RingMode::Anonymous => self.seal_anonymous(&sender, config, program_salt),
            _ => self.owner.seal_signers(&sender, config, program_salt),
        }
    }

    fn sender(&self) -> Result<ShieldedAddress, RingError> {
        let mut sender = self.owner.sender.address()?;
        if self.zero_key_change {
            sender.nullifier_pubkey = ZERO_NULLIFIER_PUBKEY;
        }
        let named = sender.solana_address()?;
        if named != self.wallet {
            return Err(RingError::PublicSpendWalletMismatch {
                named: self.wallet,
                sender: named,
            });
        }
        if self.owner.in_proof_owner.is_some() {
            return Err(RingError::PublicSpendInProofOwner);
        }
        Ok(sender)
    }

    fn seal_anonymous(
        &self,
        sender: &ShieldedAddress,
        config: &CustomRingConfig,
        program_salt: Option<Salt>,
    ) -> Result<SealedOutputs, RingError> {
        self.owner.check_settlement_accounts()?;
        let transaction = self.owner.transaction.clone();
        let plan = TaggedPayments {
            transaction: &transaction,
            sender,
            payments: &self.payments,
            tags: self.tags.as_ref(),
        }
        .plan()?;
        // A program circuit keeps its zero change in the asset it spent.
        let spent = transaction
            .inputs()
            .iter()
            .find(|input| input.utxo.amount > 0);
        let plan = match program_salt.and(spent) {
            Some(input) => plan.with_change_asset(input.utxo.asset),
            None => plan,
        };
        let shape = match self.owner.shape {
            Some(shape) => shape,
            None => canonical_shape(&transaction, sender)?,
        };
        let mut sealed = OutputSeal {
            keys: self.owner.sender,
            sender,
            auditor: config.auditor_pubkey,
            delivery: RingDelivery::Anonymous(Box::new(plan)),
            shape,
            program_salt,
        }
        .seal(transaction)?;
        if let Some(expiry) = self.measured_expiry_unix_ts {
            sealed.proof_inputs.external_data.expiry_unix_ts = u64::from(expiry);
        }
        Ok(sealed)
    }
}

/// Only a spend that named its wallet takes a zero-key note of that wallet, an address slot spends no note.
pub(super) fn check_zero_key_inputs(
    inputs: &[SppProofInputUtxo],
    owner: &PublicKey,
) -> Result<(), RingError> {
    match inputs.iter().position(|input| {
        !input.is_dummy()
            && !input.is_address()
            && input.nullifier_pubkey == ZERO_NULLIFIER_PUBKEY
            && input.utxo.owner == *owner
    }) {
        Some(index) => Err(RingError::ZeroKeyInputUnnamed { index }),
        None => Ok(()),
    }
}

// Internal certificate-only entry point. Ordinary transfers always use `prove`,
// which generates and verifies both proofs; no public proof-skipping flag exists.
impl RingTransfer<PublicOwners<'_>> {
    pub(crate) async fn prove_measured_certificate<
        P: spr_client::AsyncRpc,
        I: crate::RingIndexerBackend,
    >(
        &self,
        client: &crate::RingClient<P, I>,
        asset: spr_transaction::Mint,
        intent_hash: [u8; 32],
    ) -> Result<crate::actual_output::MeasuredCertificate, RingError> {
        use crate::FrameEncode;
        use bytemuck::Zeroable;
        use custom_ring_interface::{
            storage::Revision, InstructionTag, NamedRoots, PlainGroth16Proof, RailAuthorization,
            RootRead,
        };
        use spr_transaction::{utxo::owner_utxo_hash, SOL_MINT};

        let mut assembled =
            crate::projection::retry_projection_lag(|| self.assemble(client)).await?;
        let frame = &assembled.frame;
        let parts = &frame.parts;
        let read = RootRead::transfer(&assembled.config, false);
        let invalid =
            || RingError::from(custom_ring_interface::CustomRingError::InvalidSettlementAccounts);
        let expected_roots = match read {
            RootRead::None => NamedRoots::TrackingOnly,
            RootRead::Own => NamedRoots::Own(Revision::from(0)),
            RootRead::Policy => return Err(invalid()),
        };
        if !assembled.config.measured_deposits_enabled()
            || assembled.config.has_policy()
            || assembled.config.co_signers.covered().is_some()
            || frame
                .proof_inputs
                .input_utxos
                .iter()
                .any(|input| !input.is_dummy())
            || !parts.no_spend
            || parts.authorization != RailAuthorization::AnonymousPublic
            || parts.has_data
            || parts.ring_data
            || parts.entry
            || parts.vouched
            || !parts.approval.is_empty()
            || parts.named_roots != expected_roots
            || !frame.accounts.owner_signers.is_empty()
            || !frame.accounts.co_signers.is_empty()
        {
            return Err(invalid());
        }
        let published: Vec<_> = frame
            .proof_inputs
            .output_utxos
            .iter()
            .filter(|output| !output.is_compact())
            .collect();
        let [change, output] = published.as_slice() else {
            return Err(invalid());
        };
        if change.is_dummy()
            || output.is_dummy()
            || change.asset.asset != SOL_MINT
            || change.amount != 0
            || output.asset != asset
            || output.amount != 1
            || change.ring_program_id != Some(self.ring.program_id())
            || output.ring_program_id != Some(self.ring.program_id())
        {
            return Err(invalid());
        }
        let output_owner_utxo_hash = owner_utxo_hash(&output.owner_hash()?, &output.blinding)?;
        let zero_change_owner_utxo_hash = owner_utxo_hash(&change.owner_hash()?, &change.blinding)?;
        // Exporting a private transaction blinding is safe only after the
        // dummy-only check above: this descriptor has no funded input to reveal.
        let private_tx_blinding = frame.proof_inputs.private_tx_blinding()?;
        let output_tree = frame.accounts.output_tree;
        assembled.bind_measured_intent(intent_hash, private_tx_blinding)?;
        let registries = assembled.config.root_registries(read).collect();
        let proof = {
            let request = assembled.request()?;
            request.prove(client).await?
        };
        assembled.frame.parts.proof = proof;
        assembled.frame.parts.spp_proof = PlainGroth16Proof::zeroed();
        let mut certificate = vec![InstructionTag::Transfer as u8];
        certificate.extend(assembled.frame.parts.data()?.encode()?);
        Ok(crate::actual_output::MeasuredCertificate {
            output_tree,
            registries,
            owner_utxo_hash: output_owner_utxo_hash,
            private_tx_blinding,
            zero_change_owner_utxo_hash,
            certificate,
        })
    }
}
