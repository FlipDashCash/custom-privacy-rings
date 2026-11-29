import {
  Reader,
  EncryptedScheme,
  concatBytes,
  decodeRingDepositOutput,
  equalBytes,
  readOutputFrame,
  type RingDepositOutput,
} from "@heliuslabs/spr/internal";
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

/** Bind the recovery body and actual amount to the direct measured-settlement invocation. */
export function checkMeasuredInvocation(instruction: Uint8Array, event: RingDepositOutput): void {
  const reader = new Reader(instruction);
  if (
    reader.u8("tag") !== RingInstructionTag.settleActualOutput ||
    reader.u8("format") !== ACTUAL_OUTPUT_FORMAT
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
