import {
  Reader,
  EncryptedScheme,
  addressBytes,
  concatBytes,
  decodeRingDepositOutput,
  equalBytes,
  hashBytes,
  poseidon,
  readOutputFrame,
  ZERO_32,
  type RingDepositOutput,
} from "@heliuslabs/spr/internal";
import { treeIdField, UTXO_DOMAIN, type Bytes32 } from "@heliuslabs/spr/interface";
import { assetField } from "@heliuslabs/spr/transaction";
import { RingError } from "../error.js";
import { ACTUAL_OUTPUT_FORMAT, RingInstructionTag } from "./instruction-tag.js";
import { compactMeasuredCertificate, parseMeasuredCertificate, taggedX25519 } from "./transact.js";

const RECOVERY_MAGIC = new TextEncoder().encode("CRADNOTE");
const DOMAIN = new Uint8Array(32);
DOMAIN.set(RECOVERY_MAGIC, 24);
export const MEASURED_DESCRIPTOR_SLOT = 1;

export function measuredDepositOutput(payload: Uint8Array): RingDepositOutput | undefined {
  if (payload[0] !== 1 || payload[5] !== EncryptedScheme.ringDeposit) return undefined;
  const event = decodeRingDepositOutput(readOutputFrame(payload).body);
  if (!equalBytes(event.encrypted.ciphertext.subarray(0, RECOVERY_MAGIC.length), RECOVERY_MAGIC))
    return undefined;
  if (event.dataHash !== undefined || !equalBytes(event.ringDataHash, DOMAIN) || event.amount <= 0n)
    throw invalidMeasuredDeposit();
  return event;
}

/** The published recovery body restores the stock zero SPP proof omitted by tag 67. */
export function measuredDescriptor(event: RingDepositOutput) {
  const ciphertext = event.encrypted.ciphertext;
  if (ciphertext[RECOVERY_MAGIC.length] !== MEASURED_DESCRIPTOR_SLOT)
    throw invalidMeasuredDeposit();
  const certificate = ciphertext.subarray(RECOVERY_MAGIC.length + 1);
  const data = parseMeasuredCertificate(certificate);
  const output = data.outputs[MEASURED_DESCRIPTOR_SLOT];
  const txViewingKey = taggedX25519(data.txViewingU);
  if (
    output === undefined ||
    !equalBytes(event.encrypted.salt, data.salt) ||
    !equalBytes(event.encrypted.txViewingPublicKey, txViewingKey)
  )
    throw invalidMeasuredDeposit();
  return {
    data,
    output,
    txViewingKey,
    certificate,
    body: concatBytes(output.record, output.body.payload),
  };
}

/** Independently rebuild both commitments from the public certified owner hash. */
export function checkMeasuredCommitments(
  event: RingDepositOutput,
  context: Readonly<{ treeId: number; hash: Bytes32 }>,
): void {
  if (event.dataHash !== undefined || !equalBytes(event.ringDataHash, DOMAIN) || event.amount <= 0n)
    throw invalidMeasuredDeposit();
  const { output } = measuredDescriptor(event);
  try {
    const ringId = hashBytes(addressBytes(event.ringProgramId));
    const tree = treeIdField(context.treeId);
    const asset = assetField(event.asset);
    const utxoHash = (amount: bigint, ringDataHash: Bytes32): Bytes32 =>
      poseidon([
        u64Field(BigInt(UTXO_DOMAIN)),
        tree,
        asset,
        u64Field(amount),
        ZERO_32,
        poseidon([ringDataHash, ringId]),
        event.ownerUtxoHash,
      ]) as Bytes32;
    if (
      !equalBytes(utxoHash(1n, ZERO_32), output.hash) ||
      !equalBytes(utxoHash(event.amount, DOMAIN as Bytes32), context.hash)
    )
      throw invalidMeasuredDeposit();
  } catch {
    throw invalidMeasuredDeposit();
  }
}

function u64Field(value: bigint): Bytes32 {
  if (value < 0n || value > 0xffff_ffff_ffff_ffffn) throw invalidMeasuredDeposit();
  const field = new Uint8Array(32);
  new DataView(field.buffer).setBigUint64(24, value);
  return field as Bytes32;
}

/** Bind the recovery body and actual amount to the direct measured-settlement invocation. */
export function checkMeasuredInvocation(instruction: Uint8Array, event: RingDepositOutput): void {
  const reader = new Reader(instruction);
  const tag = reader.u8("tag");
  const format = reader.u8("format");
  if (
    tag !== RingInstructionTag.settleActualOutput ||
    // Historical finalized v5 notes remain recoverable; new issuance uses v6 only.
    (format !== ACTUAL_OUTPUT_FORMAT && format !== 5)
  )
    throw invalidMeasuredDeposit();
  const minimumOutput = reader.u64("minimumOutput");
  const keepLamports = reader.u64("keepLamports");
  const ownerCommitment = reader.bytes(32, "ownerUtxoHash");
  reader.bytes(64, "certificateOpenings");
  const assetKind = reader.u8("asset.kind");
  const bump = assetKind === 1 ? reader.u8("asset.bump") : undefined;
  const compact = reader.bytes(reader.u16("certificate.length"), "certificate");
  reader.bytes(194, "nativeReservation");
  reader.done();
  const { certificate, data } = measuredDescriptor(event);
  const [leg] = data.interfaceTransfers;
  if (
    minimumOutput === 0n ||
    event.amount < minimumOutput ||
    !equalBytes(ownerCommitment, event.ownerUtxoHash) ||
    (assetKind !== 0 && assetKind !== 1) ||
    (assetKind === 0
      ? leg?.kind !== "solDeposit"
      : keepLamports !== 0n || leg?.kind !== "splDeposit" || leg.splInterfaceBump !== bump) ||
    !equalBytes(compact, compactMeasuredCertificate(certificate))
  )
    throw invalidMeasuredDeposit();
}

export function invalidMeasuredDeposit(): RingError {
  return new RingError("RING_ORIGIN_DECODE", { details: { path: "measuredDeposit.origin" } });
}
