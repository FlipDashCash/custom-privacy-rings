import { readFileSync } from "node:fs";
import { beforeAll, describe, expect, it } from "vitest";
import { hexToBytes, bytesToHex } from "@noble/hashes/utils.js";
import { initializePoseidon } from "@heliuslabs/spr";
import { encodeBase58, equalBytes, privateTxHash, ZERO_32 } from "@heliuslabs/spr/internal";
import type { Address, Bytes32 } from "@heliuslabs/spr/interface";

import {
  encodeMeasuredSettlementIntent,
  hashMeasuredSettlementIntent,
} from "../../../src/protocol/transaction/measured-intent.js";

const vector = JSON.parse(
  readFileSync(new URL("../../fixtures/actual-output-intent-v6.json", import.meta.url), "utf8"),
) as Readonly<{
  ring_program_id: string;
  authority: string;
  source: string;
  mint: string;
  token_program: string;
  output_tree: string;
  reservation_payer: string;
  minimum_output: string;
  keep_lamports: string;
  expiry_unix_ts: number;
  preimage_hex: string;
  intent_hash_hex: string;
  private_tx_hash_fixture: Readonly<{
    output_hashes: readonly string[];
    private_tx_blinding: string;
    private_tx_hash_hex: string;
  }>;
}>;
const address = (hex: string): Address => encodeBase58(hexToBytes(hex)) as Address;
const field = (hex: string): Bytes32 => hexToBytes(hex) as Bytes32;

beforeAll(initializePoseidon);

describe("measured settlement intent V6", () => {
  const intent = {
    ringProgramId: address(vector.ring_program_id),
    authority: address(vector.authority),
    source: address(vector.source),
    asset: {
      kind: "spl" as const,
      mint: address(vector.mint),
      tokenProgram: address(vector.token_program),
    },
    outputTree: address(vector.output_tree),
    reservationPayer: address(vector.reservation_payer),
    minimumOutput: BigInt(vector.minimum_output),
    keepLamports: BigInt(vector.keep_lamports),
    expiryUnixTs: vector.expiry_unix_ts,
  };

  it("matches Rust's 278-byte preimage, intent hash and certificate private hash", () => {
    expect(bytesToHex(encodeMeasuredSettlementIntent(intent))).toBe(vector.preimage_hex);
    const hash = hashMeasuredSettlementIntent(intent);
    expect(bytesToHex(hash)).toBe(vector.intent_hash_hex);
    const fixture = vector.private_tx_hash_fixture;
    const outputs = fixture.output_hashes.map(field);
    const blinding = field(fixture.private_tx_blinding);
    const one = privateTxHash({
      inputHashes: [ZERO_32],
      outputHashes: outputs,
      addressNullifiers: [hash],
      blinding,
    });
    expect(bytesToHex(one)).toBe(fixture.private_tx_hash_hex);
    // A measured own-registry read adds a dummy context, not another intent.
    const two = privateTxHash({
      inputHashes: [ZERO_32, ZERO_32],
      outputHashes: outputs,
      addressNullifiers: [hash, ZERO_32],
      blinding,
    });
    expect(two).toEqual(one);
  });

  it("binds every term and rejects invalid bounds", () => {
    const original = hashMeasuredSettlementIntent(intent);
    for (const changed of [
      { ringProgramId: address(vector.authority) },
      { authority: address(vector.ring_program_id) },
      { source: address(vector.authority) },
      { asset: { ...intent.asset, mint: address(vector.token_program) } },
      { asset: { ...intent.asset, tokenProgram: address(vector.mint) } },
      { outputTree: address(vector.reservation_payer) },
      { reservationPayer: address(vector.output_tree) },
      { minimumOutput: intent.minimumOutput + 1n },
      { expiryUnixTs: intent.expiryUnixTs + 1 },
    ]) {
      expect(equalBytes(hashMeasuredSettlementIntent({ ...intent, ...changed }), original)).toBe(
        false,
      );
    }
    for (const minimumOutput of [0n, -1n, 1n << 64n])
      expect(() => encodeMeasuredSettlementIntent({ ...intent, minimumOutput })).toThrow();
    for (const expiryUnixTs of [-1, 0x1_0000_0000, 1.5])
      expect(() => encodeMeasuredSettlementIntent({ ...intent, expiryUnixTs })).toThrow();
    expect(() =>
      encodeMeasuredSettlementIntent({
        ...intent,
        source: intent.authority,
        asset: { kind: "sol" },
        keepLamports: 1n,
      }),
    ).not.toThrow();
    expect(() =>
      encodeMeasuredSettlementIntent({
        ...intent,
        asset: { kind: "sol" },
      }),
    ).toThrow();
  });
});
