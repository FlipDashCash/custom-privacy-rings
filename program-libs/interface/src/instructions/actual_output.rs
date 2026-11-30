//! Compact certificate and native SPP reservation proof for an actual-output settlement.

use spr_hasher::primitives::hash_bytes;
use spr_interface::instruction::{instruction_data::transact::TransactProof, DepositAssetKind};
use wincode::{containers, len::FixIntLen, SchemaRead, SchemaWrite};

use crate::{CustomRingError, InstructionTag, ParsedTransact, RingTransactData};

pub const ACTUAL_OUTPUT_FORMAT: u8 = 6;
const RECOVERY_MAGIC: &[u8; 8] = b"CRADNOTE";
/// Fixed-width, domain-separated encoding for the certificate-only AddressChain witness.
/// This is not a synthetic SPP address and does not change the native reservation namespace.
pub const SETTLEMENT_INTENT_DOMAIN: &[u8] = b"CRAD_MEASURED_INTENT_V6";
pub const SETTLEMENT_INTENT_BYTES: usize = 278;
/// The canonical field reserved for measured notes on a measured-enabled ring.
pub const MEASURED_NOTE_RING_DATA_HASH: [u8; 32] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'C', b'R', b'A', b'D',
    b'N', b'O', b'T', b'E',
];
const DESCRIPTOR_SLOT: u8 = 1;

/// Every field is known before proving and reconstructed from the settlement's real accounts.
/// SOL uses kind 0, source == authority, and zero mint/token-program fields; SPL uses kind 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActualOutputIntent {
    pub ring_program_id: [u8; 32],
    pub authority: [u8; 32],
    pub source: [u8; 32],
    pub asset_kind: u8,
    pub mint: [u8; 32],
    pub token_program: [u8; 32],
    pub output_tree: [u8; 32],
    pub reservation_payer: [u8; 32],
    pub minimum_output: u64,
    pub keep_lamports: u64,
    pub expiry_unix_ts: u32,
}

impl ActualOutputIntent {
    pub fn encode(&self) -> [u8; SETTLEMENT_INTENT_BYTES] {
        let mut out = [0u8; SETTLEMENT_INTENT_BYTES];
        out[..SETTLEMENT_INTENT_DOMAIN.len()].copy_from_slice(SETTLEMENT_INTENT_DOMAIN);
        let mut offset = 32;
        out[offset] = ACTUAL_OUTPUT_FORMAT;
        offset += 1;
        for address in [self.ring_program_id, self.authority, self.source] {
            out[offset..offset + 32].copy_from_slice(&address);
            offset += 32;
        }
        out[offset] = self.asset_kind;
        offset += 1;
        for address in [
            self.mint,
            self.token_program,
            self.output_tree,
            self.reservation_payer,
        ] {
            out[offset..offset + 32].copy_from_slice(&address);
            offset += 32;
        }
        out[offset..offset + 8].copy_from_slice(&self.minimum_output.to_le_bytes());
        offset += 8;
        out[offset..offset + 8].copy_from_slice(&self.keep_lamports.to_le_bytes());
        offset += 8;
        out[offset..offset + 4].copy_from_slice(&self.expiry_unix_ts.to_le_bytes());
        out
    }

    pub fn hash(&self) -> Result<[u8; 32], CustomRingError> {
        if self.asset_kind > 1
            || self.minimum_output == 0
            || (self.asset_kind == 0
                && (self.source != self.authority
                    || self.mint != [0; 32]
                    || self.token_program != [0; 32]))
            || (self.asset_kind == 1 && self.keep_lamports != 0)
        {
            return Err(CustomRingError::InvalidInstructionData);
        }
        let field = hash_bytes(&self.encode())?;
        if field == [0; 32] {
            return Err(CustomRingError::InvalidInstructionData);
        }
        Ok(field)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct ActualOutputIxData {
    pub format: u8,
    pub minimum_output: u64,
    /// Explicit reserve retained by the signing SOL authority. Must be zero for SPL.
    pub keep_lamports: u64,
    pub owner_utxo_hash: [u8; 32],
    /// Safe only for this no-input certificate, never publish a spend's private blinding.
    pub private_tx_blinding: [u8; 32],
    /// Owner commitment of the stock frame's zero-SOL change. Never deposited by settlement.
    pub zero_change_owner_utxo_hash: [u8; 32],
    pub asset: DepositAssetKind,
    /// Tagged stock Ring transfer frame with the unused SPP proof omitted.
    #[wincode(with = "containers::Vec<u8, FixIntLen<u16>>")]
    pub certificate: Vec<u8>,
    pub nullifier_root_index: u16,
    pub reservation_proof: TransactProof,
}

impl ActualOutputIxData {
    pub fn parse(data: &[u8]) -> Result<Self, CustomRingError> {
        let request: Self = wincode::deserialize_exact(data)
            .map_err(|_| CustomRingError::InvalidInstructionData)?;
        if request.format != ACTUAL_OUTPUT_FORMAT
            || request.minimum_output == 0
            || (request.asset != DepositAssetKind::Sol && request.keep_lamports != 0)
        {
            return Err(CustomRingError::InvalidInstructionData);
        }
        Ok(request)
    }

    pub fn parse_certificate(&self) -> Result<ActualOutputCertificate<'_>, CustomRingError> {
        let (tag, frame) = self
            .certificate
            .split_first()
            .ok_or(CustomRingError::InvalidInstructionData)?;
        if *tag != InstructionTag::Transfer as u8 {
            return Err(CustomRingError::InvalidSettlementAccounts);
        }
        let (transact, offset) = RingTransactData::parse_certificate(frame)?;
        Ok(ActualOutputCertificate {
            transact,
            wire: &self.certificate,
            omitted_spp_proof_at: 1 + offset,
        })
    }
}

pub struct ActualOutputCertificate<'a> {
    transact: ParsedTransact<'a>,
    wire: &'a [u8],
    omitted_spp_proof_at: usize,
}

impl<'a> ActualOutputCertificate<'a> {
    pub fn transact(&self) -> &ParsedTransact<'a> {
        &self.transact
    }

    /// Embed the stock frame so recipients and the auditor can open the descriptor from SPP history.
    pub fn recovery_body(&self) -> Vec<u8> {
        let proof = bytemuck::bytes_of(self.transact.data().spp_proof);
        let (prefix, suffix) = self.wire.split_at(self.omitted_spp_proof_at);
        let mut body = Vec::with_capacity(RECOVERY_MAGIC.len() + 1 + self.wire.len() + proof.len());
        body.extend_from_slice(RECOVERY_MAGIC);
        body.push(DESCRIPTOR_SLOT);
        body.extend_from_slice(prefix);
        body.extend_from_slice(proof);
        body.extend_from_slice(suffix);
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settlement_wire_pins_token_kind_and_refuses_other_layouts() {
        let request = ActualOutputIxData {
            format: ACTUAL_OUTPUT_FORMAT,
            minimum_output: (1 << 53) + 3,
            keep_lamports: 0,
            owner_utxo_hash: [7; 32],
            private_tx_blinding: [9; 32],
            zero_change_owner_utxo_hash: [8; 32],
            asset: DepositAssetKind::Spl {
                spl_interface_bump: 253,
            },
            certificate: vec![4, 5, 6],
            nullifier_root_index: 0x1234,
            reservation_proof: TransactProof {
                a: [8; 32],
                b: [9; 128],
                c: [10; 32],
            },
        };
        let encoded = wincode::serialize(&request).unwrap();
        assert_eq!(encoded[0], ACTUAL_OUTPUT_FORMAT);
        assert_eq!(&encoded[1..9], &request.minimum_output.to_le_bytes());
        assert_eq!(&encoded[9..17], &[0; 8]);
        assert_eq!(&encoded[17..49], &[7; 32]);
        assert_eq!(&encoded[49..81], &[9; 32]);
        assert_eq!(&encoded[81..113], &[8; 32]);
        assert_eq!(&encoded[113..120], &[1, 253, 3, 0, 4, 5, 6]);
        assert_eq!(&encoded[120..122], &[0x34, 0x12]);
        assert_eq!(&encoded[122..154], &[8; 32]);
        assert_eq!(&encoded[154..282], &[9; 128]);
        assert_eq!(&encoded[282..], &[10; 32]);
        assert_eq!(ActualOutputIxData::parse(&encoded), Ok(request));
        for invalid in (0..ACTUAL_OUTPUT_FORMAT)
            .map(|format| [&[format], &encoded[1..]].concat())
            .chain([
                [&[u8::MAX], &encoded[1..]].concat(),
                encoded[..encoded.len() - 1].to_vec(),
                [&encoded[..1], &[0; 8], &encoded[9..]].concat(),
                [&encoded[..9], &1u64.to_le_bytes(), &encoded[17..]].concat(),
                [&encoded[..], &[0]].concat(),
            ])
        {
            assert!(ActualOutputIxData::parse(&invalid).is_err());
        }
    }

    #[test]
    fn settlement_intent_is_fixed_width_and_sensitive_to_every_field() {
        let intent = ActualOutputIntent {
            ring_program_id: [1; 32],
            authority: [2; 32],
            source: [3; 32],
            asset_kind: 1,
            mint: [4; 32],
            token_program: [5; 32],
            output_tree: [6; 32],
            reservation_payer: [7; 32],
            minimum_output: (1u64 << 53) + 3,
            keep_lamports: 0,
            expiry_unix_ts: 0x1234_5678,
        };
        let bytes = intent.encode();
        assert_eq!(bytes.len(), SETTLEMENT_INTENT_BYTES);
        assert_eq!(
            &bytes[..SETTLEMENT_INTENT_DOMAIN.len()],
            SETTLEMENT_INTENT_DOMAIN
        );
        assert_eq!(bytes[32], ACTUAL_OUTPUT_FORMAT);
        assert_eq!(&bytes[258..266], &intent.minimum_output.to_le_bytes());
        assert_eq!(&bytes[266..274], &[0; 8]);
        assert_eq!(&bytes[274..278], &intent.expiry_unix_ts.to_le_bytes());
        let committed = intent.hash().unwrap();
        assert_ne!(committed, [0; 32]);
        for altered in [
            ActualOutputIntent {
                ring_program_id: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                authority: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                source: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                mint: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                token_program: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                output_tree: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                reservation_payer: [8; 32],
                ..intent
            },
            ActualOutputIntent {
                minimum_output: intent.minimum_output + 1,
                ..intent
            },
            ActualOutputIntent {
                expiry_unix_ts: intent.expiry_unix_ts + 1,
                ..intent
            },
        ] {
            assert_ne!(altered.hash().unwrap(), committed);
        }
        assert!(ActualOutputIntent {
            keep_lamports: 1,
            ..intent
        }
        .hash()
        .is_err());
        assert!(ActualOutputIntent {
            asset_kind: 2,
            ..intent
        }
        .hash()
        .is_err());
    }
}
