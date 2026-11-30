/** Canonical measured-settlement intent, bound by the certificate-only AddressChain. */
import { addressBytes, equalBytes, hashBytes, ZERO_32 } from "@heliuslabs/spr/internal";
import type { Address, Bytes32 } from "@heliuslabs/spr/interface";

import { RingError } from "../error.js";
import { ACTUAL_OUTPUT_FORMAT } from "./instruction-tag.js";

const DOMAIN = new TextEncoder().encode("CRAD_MEASURED_INTENT_V6");
export const MEASURED_INTENT_BYTES = 278;
const U64_MAX = (1n << 64n) - 1n;
const U32_MAX = 0xffff_ffff;

export interface MeasuredCertificateTerms {
  readonly minimumOutput: bigint;
  readonly keepLamports: bigint;
  readonly expiryUnixTs: number;
}

export interface MeasuredSettlementIntent extends MeasuredCertificateTerms {
  readonly ringProgramId: Address;
  readonly authority: Address;
  readonly source: Address;
  readonly asset:
    | Readonly<{ kind: "sol" }>
    | Readonly<{ kind: "spl"; mint: Address; tokenProgram: Address }>;
  readonly outputTree: Address;
  readonly reservationPayer: Address;
}

/** The Rust `ActualOutputIntent::encode` layout; all integers use little endian. */
export function encodeMeasuredSettlementIntent(intent: MeasuredSettlementIntent): Uint8Array {
  const { minimumOutput, keepLamports, expiryUnixTs } = intent;
  if (
    minimumOutput <= 0n ||
    minimumOutput > U64_MAX ||
    keepLamports < 0n ||
    keepLamports > U64_MAX ||
    !Number.isInteger(expiryUnixTs) ||
    expiryUnixTs < 0 ||
    expiryUnixTs > U32_MAX ||
    (intent.asset.kind === "sol" && intent.source !== intent.authority) ||
    (intent.asset.kind === "spl" && keepLamports !== 0n)
  )
    throw invalid();
  const encoded = new Uint8Array(MEASURED_INTENT_BYTES);
  encoded.set(DOMAIN);
  encoded[32] = ACTUAL_OUTPUT_FORMAT;
  let offset = 33;
  const writeAddress = (address: Address) => {
    encoded.set(addressBytes(address), offset);
    offset += 32;
  };
  writeAddress(intent.ringProgramId);
  writeAddress(intent.authority);
  writeAddress(intent.source);
  encoded[offset++] = intent.asset.kind === "sol" ? 0 : 1;
  if (intent.asset.kind === "sol") offset += 64;
  else {
    writeAddress(intent.asset.mint);
    writeAddress(intent.asset.tokenProgram);
  }
  writeAddress(intent.outputTree);
  writeAddress(intent.reservationPayer);
  const view = new DataView(encoded.buffer);
  view.setBigUint64(offset, minimumOutput, true);
  offset += 8;
  view.setBigUint64(offset, keepLamports, true);
  offset += 8;
  view.setUint32(offset, expiryUnixTs, true);
  return encoded;
}

/** SPP's packed-field hash of the full preimage, never an unchecked caller-supplied digest. */
export function hashMeasuredSettlementIntent(intent: MeasuredSettlementIntent): Bytes32 {
  const hash = hashBytes(encodeMeasuredSettlementIntent(intent)) as Bytes32;
  if (equalBytes(hash, ZERO_32)) throw invalid();
  return hash;
}

function invalid(): RingError {
  return new RingError("RING_BUILD_DEPOSIT", {
    details: { reason: "invalid measured settlement intent" },
  });
}
