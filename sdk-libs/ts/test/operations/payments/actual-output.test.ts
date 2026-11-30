import { readFileSync } from "node:fs";
import { hexToBytes } from "@noble/hashes/utils.js";
import { AccountRole, getProgramDerivedAddress } from "@solana/kit";
import { beforeAll, describe, expect, it } from "vitest";
import { initializePoseidon } from "@heliuslabs/spr";

import {
  NO_UTXO_ROOT,
  SHIELDED_POOL_PROGRAM_ID,
  SPL_TOKEN_2022_PROGRAM_ID,
  SPL_TOKEN_PROGRAM_ID,
  type Bytes32,
  type InterfaceTransfer,
  type TransactProof,
} from "@heliuslabs/spr/interface";
import {
  concatBytes,
  privateTxHash,
  Reader,
  SYSTEM_PROGRAM,
  nullifierPdaAddress,
  ringAuthAddress,
  splInterfaceWithBump,
  treeAddress,
  ZERO_32,
  type RingDepositOutput,
} from "@heliuslabs/spr/internal";
import { ShieldedPublicKey } from "@heliuslabs/spr/keypair";
import { ProofInputUtxo, SOL_MINT, type SppProofInputs } from "@heliuslabs/spr/transaction";

import {
  buildSettleActualOutputInstruction,
  type ActualOutputDescriptor,
} from "../../../src/operations/payments/actual-output.js";
import { proveActualOutputReservation } from "../../../src/operations/payments/actual-output-reservation.js";
import { ringPolicyAddress } from "../../../src/protocol/pda/index.js";
import { CUSTOM_RING_PROOF_LENGTH } from "../../../src/protocol/codec/ring-codecs.js";
import {
  compactMeasuredCertificate,
  parseMeasuredCertificate,
  PLAIN_GROTH16_PROOF_LENGTH,
  taggedX25519,
  type RingTransactData,
} from "../../../src/protocol/transaction/transact.js";
import { checkMeasuredInvocation } from "../../../src/protocol/transaction/measured-deposit.js";
import { ringFrame, ringInstructionData } from "../../helpers/ring-frame.js";
import { hashMeasuredSettlementIntent } from "../../../src/protocol/transaction/measured-intent.js";
import { filled, randomAddress, TREE } from "../../helpers/ring-pipeline.js";

function measuredFrame(leg: InterfaceTransfer, withRecords: boolean): RingTransactData {
  const { ownRevision: _ownRevision, ...frame } = ringFrame({
    rail: "anonymous",
    inputs: withRecords ? 2 : 1,
    outputs: 2,
    publicOwners: true,
  });
  return {
    ...frame,
    ...(withRecords ? { ownRevision: 0n } : {}),
    noSpend: true,
    interfaceTransfers: [leg],
    ...(withRecords
      ? {
          inputTrees: {
            kind: "two",
            first:
              frame.inputTrees.kind === "one" ? frame.inputTrees.context : frame.inputTrees.first,
            second: { utxoTreeRootIndex: 0xffff, nullifierTreeRootIndex: 9 },
            secondInputs: 2n,
          },
        }
      : {}),
  };
}

const proof: TransactProof = {
  a: filled(10),
  b: new Uint8Array(128).fill(11) as TransactProof["b"],
  c: filled(12),
};
const funding = {
  authority: randomAddress(),
  reservationPayer: randomAddress(),
};
const tokenSource = {
  sourceTokenAccount: randomAddress(),
  tokenProgram: SPL_TOKEN_2022_PROGRAM_ID,
};
const descriptor: ActualOutputDescriptor = {
  ...funding,
  ...tokenSource,
  ringProgramId: randomAddress(),
  asset: randomAddress(),
  outputTree: TREE,
  minimumOutput: (1n << 53n) + 3n,
  keepLamports: 0n,
  expiryUnixTs: 0xffff_ffff,
  registries: [randomAddress()],
  ownerUtxoHash: filled(7),
  privateTxBlinding: filled(9),
  zeroChangeOwnerUtxoHash: filled(8),
  certificate: ringInstructionData(
    measuredFrame({ kind: "splDeposit", amount: 1n, splInterfaceBump: 39 }, false),
  ),
  nativeReservation: { nullifierRootIndex: 0x1234, proof },
};
const request = {
  descriptor,
  ...funding,
  ...tokenSource,
  minimumOutput: (1n << 53n) + 3n,
  keepLamports: 0n,
  expiryUnixTs: 0xffff_ffff,
};

beforeAll(async () => {
  await initializePoseidon();
  const frame = measuredFrame({ kind: "splDeposit", amount: 1n, splInterfaceBump: 39 }, false);
  const intentHash = hashMeasuredSettlementIntent({
    ringProgramId: descriptor.ringProgramId,
    authority: descriptor.authority,
    source: descriptor.sourceTokenAccount!,
    asset: { kind: "spl", mint: descriptor.asset, tokenProgram: descriptor.tokenProgram! },
    outputTree: descriptor.outputTree,
    reservationPayer: descriptor.reservationPayer,
    minimumOutput: descriptor.minimumOutput,
    keepLamports: descriptor.keepLamports,
    expiryUnixTs: descriptor.expiryUnixTs,
  });
  Object.assign(descriptor, {
    certificate: ringInstructionData({
      ...frame,
      expiryUnixTs: descriptor.expiryUnixTs,
      privateTxHash: privateTxHash({
        inputHashes: [ZERO_32],
        outputHashes: frame.outputs.map((output) => output.hash),
        addressNullifiers: [intentHash],
        blinding: descriptor.privateTxBlinding,
      }),
    }),
  });
});

/** Synthetic Groth16 bytes exercise transport only. */
function rustVector(asset: "spl" | "sol") {
  const name = asset === "spl" ? "rust" : "rust-sol";
  const vector = JSON.parse(
    readFileSync(
      new URL(`../../fixtures/measured-deposit-pr45-${name}.json`, import.meta.url),
      "utf8",
    ),
  ) as Readonly<{
    settlementHex: string;
    certificateHex: string;
    viewTagHex: string;
    ownerUtxoHashHex: string;
  }>;
  const settlement = hexToBytes(vector.settlementHex);
  const certificate = hexToBytes(vector.certificateHex);
  const parsed = parseMeasuredCertificate(certificate);
  expect(parsed.outputs[1]?.ownerTag).toEqual(hexToBytes(vector.viewTagHex));
  const reader = new Reader(settlement);
  expect(reader.u8("tag")).toBe(67);
  expect(reader.u8("format")).toBe(5);
  const minimumOutput = reader.u64("minimumOutput");
  const keepLamports = reader.u64("keepLamports");
  const ownerUtxoHash = reader.bytes(32, "ownerUtxoHash") as Bytes32;
  expect(ownerUtxoHash).toEqual(hexToBytes(vector.ownerUtxoHashHex));
  const privateTxBlinding = reader.bytes(32, "privateTxBlinding") as Bytes32;
  const zeroChangeOwnerUtxoHash = reader.bytes(32, "zeroChangeOwnerUtxoHash") as Bytes32;
  expect(reader.u8("asset")).toBe(asset === "sol" ? 0 : 1);
  if (asset === "spl") {
    const [leg] = parsed.interfaceTransfers;
    expect(leg?.kind).toBe("splDeposit");
    expect(reader.u8("splInterfaceBump")).toBe(
      leg?.kind === "splDeposit" ? leg.splInterfaceBump : -1,
    );
  }
  expect(reader.bytes(reader.u16("certificateLength"), "compactCertificate")).toEqual(
    compactMeasuredCertificate(certificate),
  );
  const nullifierRootIndex = reader.u16("nullifierRootIndex");
  const proof = {
    a: reader.bytes(32, "proof.a") as TransactProof["a"],
    b: reader.bytes(128, "proof.b") as TransactProof["b"],
    c: reader.bytes(32, "proof.c") as TransactProof["c"],
  };
  reader.done();
  return {
    settlement,
    minimumOutput,
    keepLamports,
    descriptor: {
      registries:
        parsed.ownRevision === undefined ? [randomAddress()] : [randomAddress(), randomAddress()],
      ownerUtxoHash,
      privateTxBlinding,
      zeroChangeOwnerUtxoHash,
      certificate,
      nativeReservation: { nullifierRootIndex, proof },
    },
  };
}

describe("runtime amount deposits", () => {
  it("matches the Rust SPL settlement's PR45 certificate framing", () => {
    rustVector("spl");
  });

  it("decodes a historical Rust v5 settlement and certificate for finalized recovery", () => {
    const vector = rustVector("sol");
    const data = parseMeasuredCertificate(vector.descriptor.certificate);
    const event: RingDepositOutput = {
      ownerUtxoHash: vector.descriptor.ownerUtxoHash,
      asset: SOL_MINT,
      amount: vector.minimumOutput,
      ringProgramId: descriptor.ringProgramId,
      ringDataHash: Uint8Array.of(
        ...new Uint8Array(24),
        ...new TextEncoder().encode("CRADNOTE"),
      ) as Bytes32,
      encrypted: {
        txViewingPublicKey: taggedX25519(data.txViewingU),
        salt: data.salt,
        ciphertext: concatBytes(
          new TextEncoder().encode("CRADNOTE"),
          Uint8Array.of(1),
          vector.descriptor.certificate,
        ),
      },
    };
    expect(() => checkMeasuredInvocation(vector.settlement, event)).not.toThrow();
    const future = vector.settlement.slice();
    future[1] = 7;
    expect(() => checkMeasuredInvocation(future, event)).toThrow();
  });

  it("keeps the Rust v5 SOL frame decodable but refuses legacy unbound issuance", async () => {
    const vector = rustVector("sol");
    const { sourceTokenAccount: _source, tokenProgram: _program, ...solDescriptor } = descriptor;
    const expiryUnixTs = parseMeasuredCertificate(vector.descriptor.certificate).expiryUnixTs;
    await expect(
      buildSettleActualOutputInstruction({
        descriptor: {
          ...solDescriptor,
          ...vector.descriptor,
          asset: SOL_MINT,
          minimumOutput: vector.minimumOutput,
          keepLamports: vector.keepLamports,
          expiryUnixTs,
        },
        authority: request.authority,
        reservationPayer: request.reservationPayer,
        minimumOutput: vector.minimumOutput,
        keepLamports: vector.keepLamports,
        expiryUnixTs,
      }),
    ).rejects.toMatchObject({ code: "RING_BUILD_DEPOSIT" });
  });

  it("encodes the canonical SPL wire and account roster", async () => {
    const [vault, bump] = await splInterfaceWithBump(descriptor.asset);
    const [owner] = await getProgramDerivedAddress({
      programAddress: descriptor.ringProgramId,
      seeds: ["actual_output_reservation"],
    });
    const { data, accounts } = await buildSettleActualOutputInstruction(request);
    if (data === undefined) throw new Error("missing settlement data");
    const tree = treeAddress(0);
    const slot = ProofInputUtxo.address(ShieldedPublicKey.fromPda(owner), descriptor.ownerUtxoHash);
    expect(data.subarray(0, 2)).toEqual(Uint8Array.of(67, 6));
    expect(new DataView(Uint8Array.from(data).buffer).getBigUint64(2, true)).toBe(
      request.minimumOutput,
    );
    expect(data.subarray(18, 50)).toEqual(descriptor.ownerUtxoHash);
    expect(data.subarray(50, 82)).toEqual(descriptor.privateTxBlinding);
    expect(data.subarray(82, 114)).toEqual(descriptor.zeroChangeOwnerUtxoHash);
    expect(data.subarray(114, 116)).toEqual(Uint8Array.of(1, bump));
    const tail = new Reader(Uint8Array.from(data.subarray(116)));
    const compact = tail.bytes(tail.u16("certificate.length"), "certificate");
    expect(compact).toEqual(compactMeasuredCertificate(descriptor.certificate));
    expect(compact.length).toBe(descriptor.certificate.length - 128);
    expect(tail.u16("nullifier root index")).toBe(0x1234);
    expect(tail.bytes(192, "reservation proof")).toEqual(
      Uint8Array.of(...proof.a, ...proof.b, ...proof.c),
    );
    tail.done();
    expect(accounts).toEqual([
      { address: await ringPolicyAddress(descriptor.ringProgramId), role: AccountRole.READONLY },
      { address: descriptor.registries[0], role: AccountRole.READONLY },
      { address: request.reservationPayer, role: AccountRole.WRITABLE_SIGNER },
      { address: SYSTEM_PROGRAM, role: AccountRole.READONLY },
      { address: tree, role: AccountRole.WRITABLE },
      { address: await nullifierPdaAddress(tree, slot.nullifier()), role: AccountRole.WRITABLE },
      { address: owner, role: AccountRole.READONLY },
      { address: descriptor.outputTree, role: AccountRole.WRITABLE },
      { address: request.authority, role: AccountRole.WRITABLE_SIGNER },
      { address: await ringAuthAddress(descriptor.ringProgramId), role: AccountRole.READONLY },
      { address: SHIELDED_POOL_PROGRAM_ID, role: AccountRole.READONLY },
      { address: request.tokenProgram, role: AccountRole.READONLY },
      { address: descriptor.asset, role: AccountRole.READONLY },
      { address: request.sourceTokenAccount, role: AccountRole.WRITABLE },
      { address: vault, role: AccountRole.WRITABLE },
    ]);
  });

  it.each([
    { kind: "solDeposit", amount: 1n },
    { kind: "splDeposit", amount: 1n, splInterfaceBump: 220 },
  ] as const)("omits only the stock proof bytes for $kind with and without an own root", (leg) => {
    for (const withRecords of [false, true]) {
      const frame = measuredFrame(leg, withRecords);
      const full = ringInstructionData(frame);
      const compact = compactMeasuredCertificate(full);
      const afterProof = frame.nullifiers.length * 32 + (withRecords ? 9 : 4);
      const offset = full.length - afterProof - PLAIN_GROTH16_PROOF_LENGTH;
      expect(compact).toEqual(
        concatBytes(full.subarray(0, offset), full.subarray(offset + PLAIN_GROTH16_PROOF_LENGTH)),
      );
      expect(compact.length).toBe(full.length - 128);
    }
  });

  it("rejects certificates with a nonzero proof, omitted bytes in the wrong section, or noncanonical framing", () => {
    const frame = measuredFrame({ kind: "solDeposit", amount: 1n }, false);
    const full = ringInstructionData(frame);
    const nonzero = frame.sppProof.slice();
    nonzero[0] = 1;
    expect(() =>
      compactMeasuredCertificate(ringInstructionData({ ...frame, sppProof: nonzero })),
    ).toThrow();
    expect(() =>
      compactMeasuredCertificate(ringInstructionData({ ...frame, noSpend: false })),
    ).toThrow();
    const misplaced = concatBytes(full.subarray(0, 1), full.subarray(129));
    const extensionsAt = 1 + 5 + CUSTOM_RING_PROOF_LENGTH + 8 + 4 + 32 + 16;
    const redundantExtension = concatBytes(
      full.subarray(0, extensionsAt),
      Uint8Array.of(0),
      full.subarray(extensionsAt),
    );
    redundantExtension[1] = (redundantExtension[1] ?? 0) | 0x80;
    for (const invalid of [full.subarray(0, -1), misplaced, redundantExtension]) {
      expect(() => compactMeasuredCertificate(invalid)).toThrow();
    }
  });

  it("requests a stock 1×2 proof without a funded input, owner key, or published output", async () => {
    const result = await proveActualOutputReservation(
      {
        proveTransact(inputs: SppProofInputs, keys) {
          expect(keys).toEqual([]);
          expect(inputs.payer).toBe(request.reservationPayer);
          expect(inputs.outputTreeId).toBe(0);
          const [address] = inputs.inputUtxos;
          if (address === undefined) throw new Error("missing reservation");
          expect(inputs.inputUtxos).toHaveLength(1);
          expect(address.isAddress()).toBe(true);
          expect(address.utxo.owner.signatureType()).toBe("pda");
          expect(inputs.outputs.map((slot) => slot.isCompact())).toEqual([true, true]);
          expect(inputs.externalData.outputs).toEqual([]);
          expect(inputs.externalData.txViewingPublicKey.toBytes()).toEqual(
            Uint8Array.of(4, ...new Uint8Array(32)),
          );
          expect(inputs.externalData.expiryUnixTs).toBe(0xffff_ffff_ffff_ffffn);
          return Promise.resolve({
            circuit: { kind: "confidentialSigner", inputs: 1, outputs: 2, publicAssetSlots: 3 },
            inputs: [{ nullifierHash: address.nullifier(), treeIndex: 0 }],
            treeContexts: [{ utxoTreeRootIndex: NO_UTXO_ROOT, nullifierTreeRootIndex: 0x1234 }],
            privateTxHash: inputs.privateTxHash(),
            expiryUnixTs: inputs.externalData.expiryUnixTs,
            txViewingPk: inputs.externalData.txViewingPublicKey.toBytes(),
            salt: inputs.externalData.salt,
            interfaceTransfers: [],
            outputs: [],
            messages: [],
            proof,
          });
        },
      },
      descriptor.ringProgramId,
      descriptor.ownerUtxoHash,
      request.reservationPayer,
    );
    expect(result).toEqual(descriptor.nativeReservation);
  });

  it.each([
    { authority: randomAddress() },
    { reservationPayer: randomAddress() },
    { sourceTokenAccount: randomAddress() },
    { tokenProgram: SPL_TOKEN_PROGRAM_ID },
  ])(
    "rejects a settlement that differs from the prepared funding accounts (%o)",
    async (change) => {
      await expect(
        buildSettleActualOutputInstruction({ ...request, ...change }),
      ).rejects.toMatchObject({
        code: "RING_BUILD_DEPOSIT",
      });
    },
  );

  it("rejects a zero minimum or inconsistent asset and reserve", async () => {
    for (const invalid of [
      { ...request, minimumOutput: 0n },
      { ...request, keepLamports: 1n },
      { ...request, tokenProgram: SYSTEM_PROGRAM },
      { ...request, descriptor: { ...descriptor, asset: SOL_MINT } },
    ]) {
      await expect(buildSettleActualOutputInstruction(invalid)).rejects.toMatchObject({
        code: "RING_BUILD_DEPOSIT",
      });
    }
  });
});
