/** Cross-language transport only. The fixture explicitly contains non-executable proofs. */
import { readFileSync, writeFileSync } from "node:fs";
import { address } from "@solana/kit";
import { describe, expect, it } from "vitest";
import type { Bytes32, TransactProof } from "@heliuslabs/spr/interface";
import {
  buildSettleActualOutputInstruction,
  type ActualOutputDescriptor,
} from "../../../src/operations/payments/actual-output.js";

interface Vector {
  kind: "measured-deposit-transport-test-only";
  ringProgramId: string;
  asset: string;
  outputTree: string;
  registries: string[];
  ownerUtxoHash: string;
  privateTxBlinding: string;
  zeroChangeOwnerUtxoHash: string;
  certificate: string;
  nullifierRootIndex: number;
  proof: { a: string; b: string; c: string };
  authority: string;
  reservationPayer: string;
  minimumOutput: string;
  keepLamports: string;
  data: string;
  accounts: { address: string; role: number }[];
}

function bytes(value: string, length?: number): Uint8Array {
  if (!/^(?:[0-9a-f]{2})*$/.test(value)) throw new Error("noncanonical fixture hex");
  const decoded = Uint8Array.from(Buffer.from(value, "hex"));
  if (length !== undefined && decoded.length !== length) throw new Error("fixture width");
  return decoded;
}

const path = process.env["RING_MEASURED_RUST_WIRE_VECTOR"];

describe("native Rust measured deposit transport", () => {
  it.skipIf(path === undefined)(
    "matches the Rust builder byte-for-byte and by account privilege",
    async () => {
      if (path === undefined) throw new Error("missing Rust transport fixture");
      const vector = JSON.parse(readFileSync(path, "utf8")) as Vector;
      expect(vector.kind).toBe("measured-deposit-transport-test-only");
      const descriptor: ActualOutputDescriptor = {
        ringProgramId: address(vector.ringProgramId),
        asset: address(vector.asset),
        outputTree: address(vector.outputTree),
        registries: vector.registries.map((value) => address(value)),
        ownerUtxoHash: bytes(vector.ownerUtxoHash, 32) as Bytes32,
        privateTxBlinding: bytes(vector.privateTxBlinding, 32) as Bytes32,
        zeroChangeOwnerUtxoHash: bytes(vector.zeroChangeOwnerUtxoHash, 32) as Bytes32,
        certificate: bytes(vector.certificate),
        nativeReservation: {
          nullifierRootIndex: vector.nullifierRootIndex,
          proof: {
            a: bytes(vector.proof.a, 32) as TransactProof["a"],
            b: bytes(vector.proof.b, 128) as TransactProof["b"],
            c: bytes(vector.proof.c, 32) as TransactProof["c"],
          },
        },
      };
      const built = await buildSettleActualOutputInstruction({
        descriptor,
        authority: address(vector.authority),
        reservationPayer: address(vector.reservationPayer),
        minimumOutput: BigInt(vector.minimumOutput),
        keepLamports: BigInt(vector.keepLamports),
      });
      expect(built.programAddress).toBe(vector.ringProgramId);
      expect(built.data).toEqual(bytes(vector.data));
      expect(built.accounts).toEqual(vector.accounts);
      const exportPath = process.env["RING_MEASURED_TS_WIRE_VECTOR"];
      if (exportPath !== undefined) {
        if (built.data === undefined) throw new Error("missing settlement data");
        writeFileSync(
          exportPath,
          JSON.stringify(
            {
              ...vector,
              data: Buffer.from(built.data).toString("hex"),
              accounts: built.accounts,
            },
            null,
            2,
          ),
        );
      }
    },
  );
});
