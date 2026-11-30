import { beforeAll, describe, expect, it, vi } from "vitest";
import { getBase58Decoder, getBase58Encoder } from "@solana/kit";

import { initializePoseidon } from "@heliuslabs/spr";
import { ShieldedAddress, X25519Keypair } from "@heliuslabs/spr/keypair";
import {
  addressBytes,
  associatedTokenAddress,
  encodeRingDepositInstructionData,
  concatBytes,
  equalBytes,
  SYSTEM_PROGRAM,
  hashBytes,
  poseidon,
  ringAuthAddress,
  splAssetRegistryAddress,
  Writer,
  ZERO_32,
  ZERO_NULLIFIER_PK,
} from "@heliuslabs/spr/internal";
import {
  InstructionTag,
  NO_UTXO_ROOT,
  SHIELDED_POOL_PROGRAM_ID,
  SOL_INTERFACE,
  SPL_TOKEN_PROGRAM_ID,
  StateDiscriminator,
  type Address,
  type Bytes32,
  treeIdField,
  UTXO_DOMAIN,
} from "@heliuslabs/spr/interface";
import {
  assetField,
  AssetRegistry,
  SOL_MINT,
  type SppProofInputs,
  Wallet,
  type IndexedShieldedTransaction,
} from "@heliuslabs/spr/transaction";
import { auditRing } from "../../src/operations/audit/audit.js";
import { bootstrapSlotTag } from "../../src/crypto/derivation/ring-stream.js";
import { RingAddress, RingPaymentRequest } from "../../src/crypto/keys/ring-address.js";
import {
  buildSettleActualOutputInstruction,
  prepareActualOutputDescriptor,
} from "../../src/operations/payments/actual-output.js";
import {
  actualOutputCandidate,
  openActualOutputForAuditor,
} from "../../src/state/actual-output-recovery.js";
import { ringProofInput } from "../../src/operations/workflow/selection.js";
import { RingInstructionTag } from "../../src/protocol/transaction/instruction-tag.js";
import { hashMeasuredSettlementIntent } from "../../src/protocol/transaction/measured-intent.js";
import {
  checkMeasuredCommitments,
  measuredDepositOutput,
} from "../../src/protocol/transaction/measured-deposit.js";
import { RingTransactData, taggedX25519 } from "../../src/protocol/transaction/transact.js";
import { ringPolicyPda } from "../../src/protocol/pda/index.js";
import { AnonymousSync } from "../../src/state/anonymous-sync.js";
import { AnonymousWallet } from "../../src/state/anonymous-wallet.js";
import { zeroKeyNullifier } from "../../src/state/exposed-notes.js";
import { LocalRingKeys } from "../../src/state/ring-keys.js";
import { syncRingWallet } from "../../src/state/ring-sync.js";
import { ViewingHistory } from "../../src/state/viewing-history.js";
import { BLOCKHASH, solanaRpcReads } from "../../../../zolana/sdk-libs/ts/test/helpers/clients.js";
import { ringAuditReader } from "../helpers/clients.js";
import { ownedAccount, ringPolicyData } from "../helpers/ring-accounts.js";
import {
  itemAt,
  PROOF_SERVICE,
  SPP_PROOF,
  randomAddress,
  ringFixture,
  small,
  TREE,
  TREE_ID,
} from "../helpers/ring-pipeline.js";
import { keypair, ScanIndexer, signature } from "../helpers/ring-scan.js";
import { transactionItems } from "../../../../zolana/sdk-libs/ts/test/helpers/pages.js";

const base58 = getBase58Decoder();
const encodeBase58 = getBase58Encoder();
const ACTUAL_AMOUNT = 9_007_199_254_740_993n;
const MEASURED_RING_DATA_HASH = Uint8Array.of(
  ...new Uint8Array(24),
  67,
  82,
  65,
  68,
  78,
  79,
  84,
  69,
) as Bytes32;

beforeAll(initializePoseidon);

function keysFor(seed: number): LocalRingKeys {
  const original = keypair(seed);
  try {
    return LocalRingKeys.fromKeypair(original);
  } finally {
    original.destroy();
  }
}

async function fixture(
  asset: Address = SOL_MINT,
  recipientKey: "enrolled" | "zero" = "enrolled",
  options: Readonly<{
    measuredDepositEnabled?: boolean;
    ringDataHash?: Bytes32;
    recipientTag?: "request" | "bootstrap" | "none";
    switchFundingWallet?: boolean;
  }> = {},
) {
  const {
    measuredDepositEnabled = true,
    ringDataHash = MEASURED_RING_DATA_HASH,
    recipientTag = "request",
  } = options;
  const original = keysFor(39);
  const ring = await ringFixture({ mode: "anonymous" });
  const ringProgramId = ring.ringProgramId;
  const [policy, bump] = await ringPolicyPda(ringProgramId);
  ring.accounts.set(
    policy,
    ownedAccount(
      ringProgramId,
      ringPolicyData({
        bump,
        roles: { admin: ring.authority },
        auditorPublicKey: ring.auditor.publicKey().toBytes(),
        mode: "anonymous",
        measuredDepositEnabled,
        tracking: ring.trackingRegistry,
      }),
    ),
  );
  if (asset !== SOL_MINT) {
    ring.accounts.set(asset, ownedAccount(SPL_TOKEN_PROGRAM_ID, new Uint8Array(82)));
    const data = new Writer()
      .u8(StateDiscriminator.splAssetRegistry, "discriminator")
      .bytes(new Uint8Array(7))
      .bytes(addressBytes(asset))
      .u64(2n, "asset id")
      .finish();
    ring.accounts.set(
      await splAssetRegistryAddress(asset),
      ownedAccount(SHIELDED_POOL_PROGRAM_ID, data),
    );
  }
  const address = original.address();
  if (recipientKey === "enrolled") ring.enroll(address);
  const funder = {
    address: ring.authority,
    signTransactions: vi.fn(() => {
      throw new Error("preparation must not sign");
    }),
  };
  const client = {
    ...ring.client,
    proofDataSource: "prover",
    proofService: PROOF_SERVICE,
    getLatestBlockhash: async () => BLOCKHASH,
    async proveTransact(inputs: SppProofInputs) {
      if (options.switchFundingWallet) funder.address = randomAddress();
      const [address] = inputs.inputUtxos;
      if (address === undefined) throw new Error("missing reservation fixture input");
      return {
        circuit: { kind: "confidentialSigner", inputs: 1, outputs: 2, publicAssetSlots: 3 },
        inputs: [{ treeIndex: 0, nullifierHash: address.nullifier() }],
        treeContexts: [{ utxoTreeRootIndex: NO_UTXO_ROOT, nullifierTreeRootIndex: 1 }],
        privateTxHash: inputs.privateTxHash(),
        expiryUnixTs: inputs.externalData.expiryUnixTs,
        txViewingPk: inputs.externalData.txViewingPublicKey.toBytes(),
        salt: inputs.externalData.salt,
        interfaceTransfers: [],
        outputs: [],
        messages: [],
        proof: SPP_PROOF,
      } as const;
    },
  } as const;
  const request = await ViewingHistory.create(address.viewingPublicKey, 0n).requestTag(original);
  const tag =
    recipientTag === "request"
      ? request.tag
      : recipientTag === "bootstrap"
        ? bootstrapSlotTag(address.viewingPublicKey.u())
        : undefined;
  const params = {
    client,
    ringProgramId,
    asset,
    feePayer: ring.authority,
    ...(options.switchFundingWallet ? { depositor: funder } : {}),
    recipient: {
      kind: "anonymousPayment",
      to: new RingPaymentRequest({
        address: new RingAddress({
          recipient:
            recipientKey === "zero"
              ? ShieldedAddress.fromPublicKeys(
                  address.signingPublicKey,
                  ZERO_NULLIFIER_PK as Bytes32,
                  address.viewingPublicKey,
                )
              : address,
          ringProgramId,
          listSalt:
            recipientKey === "zero" ? (ZERO_32 as Bytes32) : await original.listSalt(ringProgramId),
        }),
        tag,
      }),
    },
  } as const;
  const deposit = await prepareActualOutputDescriptor({
    ...params,
    minimumOutput: ACTUAL_AMOUNT,
    keepLamports: 0n,
    expiryUnixTs: 0xffff_ffff,
  }).finally(() => original.destroy());
  const data = RingTransactData.parse(deposit.certificate.subarray(1), "anonymous");
  const value = new Uint8Array(32);
  new DataView(value.buffer).setBigUint64(24, ACTUAL_AMOUNT);
  const ringHash = poseidon([ringDataHash, hashBytes(addressBytes(ringProgramId))]);
  const hash = poseidon([
    small(UTXO_DOMAIN),
    treeIdField(TREE_ID),
    assetField(asset),
    value,
    ZERO_32,
    ringHash,
    deposit.ownerUtxoHash,
  ]);
  const ciphertext = new Writer()
    .bytes(new TextEncoder().encode("CRADNOTE"))
    .u8(1, "slot")
    .bytes(deposit.certificate)
    .finish();
  const body = new Writer()
    .u8(8, "scheme")
    .bytes(deposit.ownerUtxoHash)
    .bytes(addressBytes(asset))
    .u64(ACTUAL_AMOUNT, "amount")
    .u8(0, "data hash")
    .bytes(addressBytes(ringProgramId))
    .bytes(ringDataHash)
    .u8(4, "X25519")
    .bytes(data.txViewingU)
    .bytes(data.salt)
    .u32(ciphertext.length, "ciphertext length")
    .bytes(ciphertext)
    .finish();
  const payload = new Writer()
    .u8(1, "encrypted")
    .u32(body.length, "body length")
    .bytes(body)
    .finish();
  const auth = await ringAuthAddress(ringProgramId);
  const slot = {
    viewTag: itemAt(data.outputs, 1).ownerTag,
    payload,
    outputContext: { hash, tree: TREE, treeId: TREE_ID, leafIndex: 39n },
  };
  const row: IndexedShieldedTransaction = {
    txSignature: signature(39n),
    eventIndex: 1,
    slot: 9n,
    proofless: true,
    ringProgramId,
    ringConfig: auth,
    nullifiers: [],
    messages: [],
    outputSlots: [slot],
  };
  const event = new Writer()
    .u8(InstructionTag.emitEvent, "emit")
    .u8(1, "deposit event")
    .u32(0, "inputs")
    .u32(1, "outputs")
    .bytes(slot.viewTag)
    .bytes(hash)
    .u32(payload.length, "payload")
    .bytes(payload)
    .u32(0, "messages")
    .bytes(new Uint8Array(49))
    .u64(slot.outputContext.leafIndex, "first leaf")
    .bytes(addressBytes(TREE))
    .u32(1, "settlement legs")
    .u8(1, "deposit")
    .u64(ACTUAL_AMOUNT, "amount")
    .u8(asset === SOL_MINT ? 0 : 1, "mint option");
  if (asset !== SOL_MINT) event.bytes(addressBytes(asset));
  const emit = {
    programIdIndex: 0,
    accounts: [],
    data: base58.decode(event.finish()),
    stackHeight: 3,
  };
  const sourceTokenAccount = await associatedTokenAddress(
    ring.authority,
    asset,
    SPL_TOKEN_PROGRAM_ID,
  );
  const settle = await buildSettleActualOutputInstruction({
    descriptor: deposit,
    authority: ring.authority,
    reservationPayer: ring.authority,
    minimumOutput: ACTUAL_AMOUNT,
    keepLamports: 0n,
    expiryUnixTs: deposit.expiryUnixTs,
    ...(asset === SOL_MINT ? {} : { sourceTokenAccount, tokenProgram: SPL_TOKEN_PROGRAM_ID }),
  });
  const sourcePrefix = [TREE, ring.authority, auth, SHIELDED_POOL_PROGRAM_ID];
  const [leg] = data.interfaceTransfers;
  const sourceAccounts =
    leg?.kind === "splDeposit"
      ? [...sourcePrefix, SPL_TOKEN_PROGRAM_ID, asset, sourceTokenAccount, randomAddress()]
      : [...sourcePrefix, SYSTEM_PROGRAM, SOL_INTERFACE];
  const ringDeposit = encodeRingDepositInstructionData({
    assets: [
      leg?.kind === "splDeposit"
        ? { kind: "spl", splInterfaceBump: leg.splInterfaceBump }
        : { kind: "sol" },
    ],
    deposits: [
      {
        assetIndex: 0,
        viewTag: slot.viewTag,
        ownerUtxoHash: deposit.ownerUtxoHash,
        amount: ACTUAL_AMOUNT,
        ringDataHash,
        encrypted: {
          txViewingPublicKey: taggedX25519(data.txViewingU),
          salt: data.salt,
          ciphertext,
        },
      },
    ],
  });
  const accountKeys = [...new Set([SHIELDED_POOL_PROGRAM_ID, ringProgramId, ...sourceAccounts])];
  const canonical = {
    version: 1,
    slot: row.slot,
    transaction: {
      signatures: [row.txSignature],
      message: {
        accountKeys,
        instructions: [
          {
            programIdIndex: 0,
            accounts: [],
            data: base58.decode(Uint8Array.of(InstructionTag.transact)),
          },
          {
            programIdIndex: 1,
            accounts: [],
            data: base58.decode(settle.data!),
          },
        ],
      },
    },
    meta: {
      err: null,
      innerInstructions: [
        { index: 0, instructions: [{ ...emit, stackHeight: 2 }] },
        {
          index: 1,
          instructions: [
            {
              programIdIndex: 0,
              accounts: sourceAccounts.map((address) => accountKeys.indexOf(address)),
              data: base58.decode(
                concatBytes(Uint8Array.of(InstructionTag.ringDeposit), ringDeposit),
              ),
              stackHeight: 2,
            },
            emit,
          ],
        },
      ],
    },
  };
  return { row, slot, canonical, ring, data, funder, deposit };
}

function recoveryClient(row: IndexedShieldedTransaction, canonical: unknown) {
  const indexer = new ScanIndexer();
  indexer.publish(row);
  const getTransaction = vi.fn(() => ({ send: async () => canonical }));
  const reads = indexer.client();
  const client = {
    ...reads,
    solanaRpc: solanaRpcReads({ getTransaction }),
    getShieldedTransactionsByTags: async (
      ...args: Parameters<typeof reads.getShieldedTransactionsByTags>
    ) => {
      const [request] = args;
      if (request.ringProgramId !== undefined) return reads.getShieldedTransactionsByTags(...args);
      const { gt } = request.filters?.slot ?? {};
      const matches = indexer.transactions.filter(
        (row) =>
          (gt === undefined || row.slot > gt) &&
          row.outputSlots.some((slot) => request.tags.some((tag) => equalBytes(tag, slot.viewTag))),
      );
      return {
        context: { slot: indexer.transactions.at(-1)?.slot ?? 0n, blockTime: 0n },
        paginationToken: null,
        data: transactionItems(matches),
      };
    },
    getEncryptedUtxosByTags: async (...args: Parameters<typeof reads.getEncryptedUtxosByTags>) => {
      const reply = await reads.getEncryptedUtxosByTags(...args);
      const slot = indexer.transactions.reduce((high, tx) => (tx.slot > high ? tx.slot : high), 0n);
      return { ...reply, context: { ...reply.context, slot } };
    },
  };
  return { client, indexer, getTransaction };
}

function wallet(keys: LocalRingKeys, ring: IndexedShieldedTransaction) {
  if (ring.ringProgramId === undefined) throw new Error("missing Ring");
  const address = keys.address();
  return AnonymousWallet.create(
    new Wallet({ identity: address }),
    ViewingHistory.create(address.viewingPublicKey, 0n)
      .withRequestCount(1n)
      .withRing(ring.ringProgramId),
  );
}

describe("canonical actual-output recovery", () => {
  it("retains the original funder when the wallet switches accounts during proving", async () => {
    const { ring, funder, deposit } = await fixture(SOL_MINT, "enrolled", {
      switchFundingWallet: true,
    });
    expect(funder.address).not.toBe(ring.authority);
    expect(deposit.authority).toBe(ring.authority);
  });

  it("requires the immutable measured-deposit opt-in and its reserved event field", async () => {
    await expect(
      fixture(SOL_MINT, "enrolled", { measuredDepositEnabled: false }),
    ).rejects.toMatchObject({ code: "RING_BUILD_DEPOSIT" });
    for (const recipientTag of ["none", "bootstrap"] as const)
      await expect(fixture(SOL_MINT, "enrolled", { recipientTag })).rejects.toMatchObject({
        code: "RING_BUILD_DEPOSIT",
      });
    for (const ringDataHash of [ZERO_32, small(1)]) {
      const { row } = await fixture(SOL_MINT, "enrolled", { ringDataHash });
      expect(() => actualOutputCandidate(row)).toThrow(
        expect.objectContaining({ code: "RING_ORIGIN_DECODE" }),
      );
    }
  });

  it("finds a measured payment to the wallet's zero-key address as exposed if spent", async () => {
    const { row, canonical } = await fixture(SOL_MINT, "zero");
    const { client } = recoveryClient(row, canonical);
    const keys = keysFor(39);
    try {
      const scanned = wallet(keys, row);
      const scan = AnonymousSync.create(keys, scanned.wallet.registry);
      await scanned.absorb(await scan.fetch(client, scanned.history()));
      const synced = wallet(keys, row);
      await syncRingWallet({ wallet: synced, keys, client });
      for (const document of [scanned, synced]) {
        expect(document.balances().get(SOL_MINT)).toEqual({
          spendable: 0n,
          exposedIfSpent: ACTUAL_AMOUNT,
        });
        const note = itemAt(document.notes(), 0);
        const proof = ringProofInput(note, keys.address(), { tree: TREE, treeId: TREE_ID });
        expect(proof.nullifierPublicKey).toEqual(ZERO_NULLIFIER_PK);
        expect(proof.ringDataHash).toEqual(MEASURED_RING_DATA_HASH);
        expect(proof.nullifier()).toEqual(zeroKeyNullifier(proof.hash(), note.utxo.blinding));
      }
    } finally {
      keys.destroy();
    }
  });

  it("includes the effective deposit in standard finalized auditor history", async () => {
    const { row, slot, canonical, ring } = await fixture(SOL_MINT, "zero");
    const { client, getTransaction } = recoveryClient(row, canonical);
    const page = await auditRing({
      client: ringAuditReader({
        getShieldedTransactionsByTags: client.getShieldedTransactionsByTags,
        solanaRpc: { getTransaction },
      }),
      auditor: ring.auditor,
      ringProgramId: ring.ringProgramId,
    });
    expect(page.skipped).toEqual([]);
    expect(page.transactions).toMatchObject([
      {
        signature: row.txSignature,
        inputs: [],
        entries: [],
        outputCommitments: [slot.outputContext.hash],
        measuredOwnerOpening: "verified",
        payloadErrors: [],
        outputs: [
          {
            slotIndex: 0,
            opening: {
              kind: "ring",
              utxo: {
                amount: ACTUAL_AMOUNT,
                mint: SOL_MINT,
                ringDataHash: MEASURED_RING_DATA_HASH,
              },
            },
          },
        ],
      },
    ]);
    expect(getTransaction).toHaveBeenCalledWith(row.txSignature, {
      commitment: "finalized",
      encoding: "json",
      maxSupportedTransactionVersion: 1,
    });
  });

  it("checks certified and effective public commitments for keyed and zero-key notes", async () => {
    for (const recipientKey of ["enrolled", "zero"] as const) {
      const { row, slot, canonical, ring } = await fixture(SOL_MINT, recipientKey);
      const event = measuredDepositOutput(slot.payload);
      expect(event).toBeDefined();
      if (event === undefined) throw new Error("missing measured event");
      expect(() => checkMeasuredCommitments(event, slot.outputContext)).not.toThrow();
      const audited = await openActualOutputForAuditor({
        transaction: row,
        solanaRpc: recoveryClient(row, canonical).client.solanaRpc,
        auditor: ring.auditor,
      });
      expect(audited?.ownerOpening).toBe(recipientKey === "zero" ? "verified" : "unresolved");
    }
  });

  it("rejects inconsistent amount, asset, tree, ring, owner, marker and output hash", async () => {
    const { slot, data } = await fixture();
    const event = measuredDepositOutput(slot.payload);
    expect(event).toBeDefined();
    if (event === undefined) throw new Error("missing measured event");
    const changed = (value: Uint8Array) => {
      const copy = value.slice() as Bytes32;
      copy[31] = (copy[31] ?? 0) ^ 1;
      return copy;
    };
    const changedHash = changed(slot.outputContext.hash);
    const cases = [
      { event: { ...event, amount: ACTUAL_AMOUNT + 1n }, context: slot.outputContext },
      { event: { ...event, asset: randomAddress() }, context: slot.outputContext },
      { event: { ...event, ringProgramId: randomAddress() }, context: slot.outputContext },
      {
        event: { ...event, ownerUtxoHash: changed(event.ownerUtxoHash) },
        context: slot.outputContext,
      },
      { event: { ...event, ringDataHash: small(1) }, context: slot.outputContext },
      { event: { ...event, dataHash: small(1) }, context: slot.outputContext },
      { event, context: { ...slot.outputContext, treeId: slot.outputContext.treeId + 1 } },
      { event, context: { ...slot.outputContext, hash: changedHash } },
    ];
    for (const candidate of cases)
      expect(() => checkMeasuredCommitments(candidate.event, candidate.context)).toThrow(
        expect.objectContaining({ code: "RING_ORIGIN_DECODE" }),
      );

    const encrypted = event.encrypted.ciphertext.slice();
    const descriptorHash = itemAt(data.outputs, 1).hash;
    let descriptorAt = -1;
    for (let index = 0; index <= encrypted.length - descriptorHash.length; index++) {
      if (equalBytes(encrypted.subarray(index, index + descriptorHash.length), descriptorHash)) {
        descriptorAt = index;
        break;
      }
    }
    expect(descriptorAt).toBeGreaterThan(0);
    encrypted[descriptorAt] = (encrypted[descriptorAt] ?? 0) ^ 1;
    expect(() =>
      checkMeasuredCommitments(
        { ...event, encrypted: { ...event.encrypted, ciphertext: encrypted } },
        slot.outputContext,
      ),
    ).toThrow(expect.objectContaining({ code: "RING_ORIGIN_DECODE" }));
  });

  it("rejects a finalized-looking event whose public hash does not match its measured note", async () => {
    const { row, slot, canonical, ring } = await fixture();
    const changedHash = slot.outputContext.hash.slice() as Bytes32;
    changedHash[31] = (changedHash[31] ?? 0) ^ 1;
    const altered = structuredClone(canonical);
    const emitted = itemAt(itemAt(altered.meta.innerInstructions, 1).instructions, 1);
    const bytes = Uint8Array.from(encodeBase58.encode(emitted.data));
    bytes[42] = (bytes[42] ?? 0) ^ 1;
    emitted.data = base58.decode(bytes);
    const indexed = {
      ...row,
      outputSlots: [{ ...slot, outputContext: { ...slot.outputContext, hash: changedHash } }],
    };
    await expect(
      openActualOutputForAuditor({
        transaction: indexed,
        solanaRpc: recoveryClient(indexed, altered).client.solanaRpc,
        auditor: ring.auditor,
      }),
    ).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });
  });

  it("recovers a finalized measured deposit through both synchronization paths and reconciles its nullifier after spending", async () => {
    const { row, slot, canonical, ring, data, deposit } = await fixture();
    expect(ring.ringRequests.map((request) => request.kind)).toEqual(["transfer"]);
    expect(ring.sppCalls).toHaveLength(0);
    const [proofRequest] = ring.ringRequests;
    if (proofRequest?.kind !== "transfer") throw new Error("missing certificate proof");
    expect(proofRequest.addressChain).toEqual(
      hashMeasuredSettlementIntent({
        ringProgramId: ring.ringProgramId,
        authority: ring.authority,
        source: ring.authority,
        asset: { kind: "sol" },
        outputTree: deposit.outputTree,
        reservationPayer: deposit.reservationPayer,
        minimumOutput: deposit.minimumOutput,
        keepLamports: deposit.keepLamports,
        expiryUnixTs: deposit.expiryUnixTs,
      }),
    );
    expect(proofRequest.privateTxHash).toEqual(data.privateTxHash);
    expect(data.expiryUnixTs).toBe(deposit.expiryUnixTs);
    expect(data.sppProof.every((byte) => byte === 0)).toBe(true);
    expect(data.proof.some((byte) => byte !== 0)).toBe(true);
    const { client, indexer, getTransaction } = recoveryClient(row, canonical);
    const keys = keysFor(39);
    const document = wallet(keys, row);
    const scan = AnonymousSync.create(keys, document.wallet.registry);

    const recovered = await scan.fetch(client, document.history());
    expect(recovered.utxos.map((note) => note.utxo.amount)).toEqual([ACTUAL_AMOUNT]);
    const nullifier = itemAt(recovered.utxos, 0).nullifier;
    expect(recovered.found[0]?.stream.kind).toBe("fullScan");
    expect(getTransaction).toHaveBeenCalledWith(row.txSignature, {
      encoding: "json",
      commitment: "finalized",
      maxSupportedTransactionVersion: 1,
    });
    await document.absorb(recovered);
    expect(document.notes().map((note) => note.outputContext.hash)).toEqual([
      slot.outputContext.hash,
    ]);

    const core = wallet(keys, row);
    await syncRingWallet({ wallet: core, keys, client });
    expect(core.notes().map((note) => note.nullifier)).toEqual([nullifier]);

    // These openings differ solely in the hash domain. Both use stock UTXO and nullifier formulas.
    const holder = keypair(39);
    const nullifierKey = holder.nullifierKey();
    try {
      for (const synced of [document, core]) {
        const restored = AnonymousWallet.fromJson(synced.toJson());
        const note = itemAt(restored.notes(), 0);
        const proof = ringProofInput(note, keys.address(), { tree: TREE, treeId: TREE_ID });
        const conventionalHash = note.utxo.hash(keys.address().nullifierPublicKey, TREE_ID);
        expect(proof.ringDataHash).toEqual(MEASURED_RING_DATA_HASH);
        expect(proof.hash()).toEqual(slot.outputContext.hash);
        expect(proof.hash()).not.toEqual(conventionalHash);
        expect(proof.nullifier()).toEqual(nullifierKey.nullifier(proof.hash(), note.utxo.blinding));
        expect(proof.nullifier()).not.toEqual(
          nullifierKey.nullifier(conventionalHash, note.utxo.blinding),
        );
      }
    } finally {
      nullifierKey.destroy();
      holder.destroy();
    }

    indexer.publish({
      ...row,
      txSignature: signature(40n),
      slot: 10n,
      proofless: false,
      eventIndex: 0,
      outputSlots: [],
      nullifiers: [nullifier],
    });
    const spent = await scan.withHeldNotes(document.notes()).fetch(client, document.history());
    expect(spent.spentNullifiers).toEqual([nullifier]);
    await document.absorb(spent);
    expect(document.notes().every((note) => note.spent)).toBe(true);

    await expect(
      openActualOutputForAuditor({
        transaction: row,
        solanaRpc: client.solanaRpc,
        auditor: ring.auditor,
      }),
    ).resolves.toMatchObject({ amount: ACTUAL_AMOUNT, ringDataHash: MEASURED_RING_DATA_HASH });
    const otherAuditor = X25519Keypair.generate();
    try {
      await expect(
        openActualOutputForAuditor({
          transaction: row,
          solanaRpc: client.solanaRpc,
          auditor: otherAuditor,
        }),
      ).rejects.toThrow();
    } finally {
      otherAuditor.destroy();
    }
  });

  it("retries an unavailable finalized transaction without advancing the wallet", async () => {
    const { row, canonical, ring } = await fixture();
    const { client, getTransaction } = recoveryClient(row, null);
    const keys = keysFor(39);
    const scanWallet = wallet(keys, row);
    const coreWallet = wallet(keys, row);
    const initialHistory = coreWallet.history().toJson();
    const scan = AnonymousSync.create(keys, scanWallet.wallet.registry);
    const fullScan = () => scan.fullScanWallet(client, scanWallet, ring.ringProgramId);
    const coreSync = () => syncRingWallet({ wallet: coreWallet, keys, client });

    for (const read of [fullScan, coreSync])
      await expect(read()).rejects.toMatchObject({ code: "RING_ORIGIN_UNAVAILABLE" });
    for (const document of [scanWallet, coreWallet]) {
      expect(document.history().toJson()).toEqual(initialHistory);
      expect(document.notes()).toEqual([]);
      expect(document.pendingOpenings()).toEqual([]);
    }

    getTransaction.mockReturnValue({
      send: async () => ({ ...canonical, slot: String(row.slot) }),
    });
    const recovered = await fullScan();
    expect(recovered.found[0]?.stream.kind).toBe("fullScan");
    await scanWallet.absorb(recovered);
    await coreSync();
    for (const document of [scanWallet, coreWallet])
      expect(document.notes().map((note) => note.utxo.amount)).toEqual([ACTUAL_AMOUNT]);
  });

  it("keeps a measured SPL opening pending and promotes its spent note without inflating balance", async () => {
    const asset = randomAddress();
    const { row, canonical } = await fixture(asset);
    const { client, indexer, getTransaction } = recoveryClient(row, canonical);
    const keys = keysFor(39);
    const scanWallet = wallet(keys, row);
    const coreWallet = wallet(keys, row);
    const scan = AnonymousSync.create(keys, scanWallet.wallet.registry);

    const recovered = await scan.fetchWallet(client, scanWallet);
    expect(recovered.unknownMints).toEqual([asset]);
    await scanWallet.absorb(recovered);
    const report = await syncRingWallet({ wallet: coreWallet, keys, client });
    expect(report.unknownAssetFields).toEqual([assetField(asset)]);

    const nullifier = itemAt(scanWallet.pendingOpenings(), 0).nullifier;
    for (const document of [scanWallet, coreWallet]) {
      expect(document.notes()).toEqual([]);
      expect(document.pendingOpenings()).toMatchObject([
        { nullifier, spent: false, utxo: { asset, amount: ACTUAL_AMOUNT } },
      ]);
    }

    indexer.publish({
      ...row,
      txSignature: signature(40n),
      slot: 10n,
      proofless: false,
      eventIndex: 0,
      outputSlots: [],
      nullifiers: [nullifier],
    });
    getTransaction.mockClear();
    scanWallet.wallet.ensureAsset(2n, asset);
    coreWallet.wallet.ensureAsset(2n, asset);
    await scanWallet.absorb(await scan.fetchWallet(client, scanWallet));
    await syncRingWallet({ wallet: coreWallet, keys, client });
    expect(getTransaction).not.toHaveBeenCalled();
    for (const document of [scanWallet, coreWallet]) {
      expect(document.pendingOpenings()).toEqual([]);
      expect(document.notes()).toMatchObject([{ nullifier, spent: true }]);
      expect(document.wallet.balance(asset).amount).toBe(0n);
    }
  });

  it("refuses unavailable finality, a different leaf, or an event emitted by the wrong caller", async () => {
    const { row, slot, canonical, ring } = await fixture();
    const keys = keysFor(39);
    const document = wallet(keys, row);
    const scan = AnonymousSync.create(keys, new AssetRegistry());
    const read = (event: IndexedShieldedTransaction, record: unknown) =>
      scan.fetch(recoveryClient(event, record).client, document.history());
    await expect(read(row, null)).rejects.toMatchObject({ code: "RING_ORIGIN_UNAVAILABLE" });
    await expect(
      read(
        {
          ...row,
          outputSlots: [
            {
              ...slot,
              outputContext: {
                ...slot.outputContext,
                leafIndex: slot.outputContext.leafIndex + 1n,
              },
            },
          ],
        },
        canonical,
      ),
    ).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });
    const wrongTag = recoveryClient(
      { ...row, outputSlots: [{ ...slot, viewTag: ZERO_32 }] },
      canonical,
    );
    const tagOnly = wallet(keys, row);
    await syncRingWallet({ wallet: tagOnly, keys, client: wrongTag.client });
    expect(tagOnly.notes()).toEqual([]);
    expect(wrongTag.getTransaction).not.toHaveBeenCalled();
    await expect(
      scan.fullScanWallet(wrongTag.client, document, ring.ringProgramId),
    ).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });

    await expect(read({ ...row, eventIndex: 0 }, canonical)).rejects.toMatchObject({
      code: "RING_ORIGIN_DECODE",
    });
    const wrong = structuredClone(canonical);
    itemAt(wrong.transaction.message.instructions, 1).data = base58.decode(
      Uint8Array.of(RingInstructionTag.transfer),
    );
    await expect(read(row, wrong)).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });
    await expect(
      openActualOutputForAuditor({
        transaction: row,
        solanaRpc: recoveryClient(row, wrong).client.solanaRpc,
        auditor: ring.auditor,
      }),
    ).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });

    const wrongSource = structuredClone(canonical);
    const source = itemAt(itemAt(wrongSource.meta.innerInstructions, 1).instructions, 0);
    const sourceBytes = Uint8Array.from(encodeBase58.encode(source.data));
    sourceBytes[5] = (sourceBytes[5] ?? 0) ^ 1;
    source.data = base58.decode(sourceBytes);
    await expect(read(row, wrongSource)).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });

    const differentCertificate = structuredClone(canonical);
    const wrapper = itemAt(differentCertificate.transaction.message.instructions, 1);
    const wrapperBytes = Uint8Array.from(encodeBase58.encode(wrapper.data));
    wrapperBytes[124] = (wrapperBytes[124] ?? 0) ^ 1;
    wrapper.data = base58.decode(wrapperBytes);
    await expect(read(row, differentCertificate)).rejects.toMatchObject({
      code: "RING_ORIGIN_DECODE",
    });

    const unsupported = structuredClone(canonical);
    for (const format of [1, 2, 3, 4, 0xff]) {
      itemAt(unsupported.transaction.message.instructions, 1).data = base58.decode(
        Uint8Array.of(RingInstructionTag.settleActualOutput, format),
      );
      await expect(read(row, unsupported)).rejects.toMatchObject({ code: "RING_ORIGIN_DECODE" });
    }

    const stranger = keysFor(40);
    const unrelated = recoveryClient(row, null);
    const found = await AnonymousSync.create(stranger, new AssetRegistry()).fetch(
      unrelated.client,
      wallet(stranger, row).history(),
    );
    expect(found.utxos).toEqual([]);
    expect(unrelated.getTransaction).not.toHaveBeenCalled();
  });
});
