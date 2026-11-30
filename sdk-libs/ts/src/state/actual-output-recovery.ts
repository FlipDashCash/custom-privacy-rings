/** Wallet and auditor openings of authenticated measured-note disclosures. */
import { initializePoseidon } from "@heliuslabs/spr";
import { equalBytes, type SolanaRpc, type RingDepositOutput } from "@heliuslabs/spr/internal";
import type { Bytes32, RequestContext } from "@heliuslabs/spr/interface";
import {
  ownerHash,
  solanaOwnerIdentity,
  X25519PublicKey,
  type X25519Keypair,
} from "@heliuslabs/spr/keypair";
import {
  ownerUtxoHash,
  type AssetRegistry,
  type IndexedShieldedTransaction,
} from "@heliuslabs/spr/transaction";
import { parseAuditorMessage } from "../crypto/audit/audit.js";
import {
  canonicalViewingKey,
  openOutputSlot,
  openRingDisclosure,
} from "../crypto/audit/ring-disclosure.js";
import { openRecipientNote, type OpenedRingNote } from "../crypto/derivation/blinding.js";
import { txKeySlotSecret } from "../crypto/derivation/ring-stream.js";
import { isSmallOrder } from "../crypto/keys/x25519.js";
import { namedNullifierPk, RecordKind, type OutputRecord } from "../protocol/codec/audit-stream.js";
import { RingError } from "../protocol/error.js";
import {
  checkMeasuredCommitments,
  invalidMeasuredDeposit,
  MEASURED_DESCRIPTOR_SLOT,
  measuredDepositOutput,
  measuredDescriptor,
} from "../protocol/transaction/measured-deposit.js";
import {
  RpcTransactionOrigin,
  type VerifyFinalizedTransfer,
} from "../protocol/transaction/origin.js";
import { RingTransactData, taggedX25519 } from "../protocol/transaction/transact.js";
import { answered, decoded } from "./batch.js";
import type { RingKeys } from "./ring-keys.js";

type OutputSlot = IndexedShieldedTransaction["outputSlots"][number];

interface ActualOutputCandidate {
  readonly transaction: IndexedShieldedTransaction;
  readonly event: RingDepositOutput;
  readonly slot: OutputSlot;
}

/** Full history and tagged discovery both retain the event's canonical ordinal. */
export function actualOutputCandidate(
  transaction: IndexedShieldedTransaction,
): ActualOutputCandidate | undefined {
  const [slot] = transaction.outputSlots;
  if (slot === undefined) return undefined;
  const event = measuredDepositOutput(slot.payload);
  if (event === undefined) return undefined;
  if (
    transaction.outputSlots.length !== 1 ||
    !transaction.proofless ||
    transaction.eventIndex === undefined ||
    transaction.ringProgramId !== event.ringProgramId ||
    transaction.nullifiers.length !== 0 ||
    transaction.messages.length !== 0 ||
    transaction.txViewingPublicKey !== undefined ||
    transaction.salt !== undefined
  )
    throw invalidMeasuredDeposit();
  return { transaction, event, slot };
}

/** Try ownership before requesting finalized history. A matching note always needs provenance. */
export async function openFinalizedActualOutput(
  candidate: ActualOutputCandidate,
  input: Readonly<{
    verify?: VerifyFinalizedTransfer | undefined;
    keys: RingKeys;
    assets: AssetRegistry;
    viewingPublicKeys: readonly X25519PublicKey[];
  }>,
  context?: RequestContext,
): Promise<Readonly<{ note: OpenedRingNote; viewingPublicKey: X25519PublicKey }> | undefined> {
  const { event, slot } = candidate;
  const cert = deliveryOf(event);
  if (isSmallOrder(cert.delivery.txViewingPublicKey)) return undefined;
  await initializePoseidon();
  const owner = input.keys.address();
  const reader = {
    owner,
    ring: event.ringProgramId,
    treeId: slot.outputContext.treeId,
    assets: input.assets,
  };
  const secrets = await input.keys.ringDeliverySecrets(
    input.viewingPublicKeys.map((viewingPublicKey) => ({ ...cert.delivery, viewingPublicKey })),
    context,
  );
  let found: Readonly<{ note: OpenedRingNote; viewingPublicKey: X25519PublicKey }> | undefined;
  try {
    for (const [viewingPublicKey, secret] of answered(input.viewingPublicKeys, secrets)) {
      const note = decoded(() => {
        const opened = openDescriptorRecord(cert.body, event.asset, secret);
        const synthetic = openRecipientNote({ ...reader, commitment: cert.output.hash }, opened);
        if (synthetic === undefined) return undefined;
        const effectiveOwnerHash = ownerHash(
          owner.signingPublicKey.ownerProofInputHash(),
          synthetic.nullifierPublicKey,
        ) as Bytes32;
        const ownerCommitment = ownerUtxoHash(effectiveOwnerHash, synthetic.utxo.blinding);
        if (!equalBytes(ownerCommitment, event.ownerUtxoHash)) return undefined;
        return openRecipientNote(
          { ...reader, commitment: slot.outputContext.hash },
          { ...opened, record: effectiveRecord(opened.record, event) },
        );
      });
      if (note !== undefined) {
        found = { note, viewingPublicKey };
        break;
      }
    }
  } finally {
    for (const secret of secrets) secret.fill(0);
  }
  if (found !== undefined) {
    if (input.verify === undefined)
      throw new RingError("RING_ORIGIN_UNAVAILABLE", {
        details: { transactionId: candidate.transaction.txSignature },
      });
    await input.verify(candidate.transaction, event.ringProgramId, context);
    checkMeasuredCommitments(event, slot.outputContext);
  }
  return found;
}

/** Opens a measured deposit for the configured auditor after binding it to finalized Solana history. */
export async function openActualOutputForAuditor(
  input: Readonly<{
    transaction: IndexedShieldedTransaction;
    solanaRpc: SolanaRpc;
    auditor: X25519Keypair;
  }>,
  context?: RequestContext,
): Promise<MeasuredAuditorRecord | undefined> {
  const candidate = actualOutputCandidate(input.transaction);
  if (candidate === undefined) return undefined;
  const origin = new RpcTransactionOrigin(input.solanaRpc, "finalized");
  const confirmed = await origin.confirmedTransaction(
    input.transaction,
    candidate.event.ringProgramId,
    context,
  );
  if (confirmed?.kind !== "measuredDeposit") throw invalidMeasuredDeposit();
  await initializePoseidon();
  const [slot] = confirmed.transaction.outputSlots;
  if (slot === undefined) throw invalidMeasuredDeposit();
  const { record, ownerOpening } = openMeasuredAuditRecord(
    confirmed.deposit,
    input.auditor,
    slot.outputContext,
  );
  return Object.freeze({ ...record, ownerOpening });
}

/** @internal Opens the descriptor from provenance checked by the caller. */
export function openMeasuredAuditRecord(
  event: RingDepositOutput,
  auditor: X25519Keypair,
  context: OutputSlot["outputContext"],
) {
  checkMeasuredCommitments(event, context);
  const { data, delivery, body } = deliveryOf(event);
  const layout = RingTransactData.streamLayout(data);
  const disclosure = openRingDisclosure(auditor, {
    layout,
    salt: delivery.salt,
    message: parseAuditorMessage(RingTransactData.auditorMessage(data), layout, 0),
  });
  const txKey = canonicalViewingKey(disclosure.envelope.txViewingSecret);
  let secret: Bytes32 | undefined;
  try {
    const recipient = disclosure.recipientKeys[MEASURED_DESCRIPTOR_SLOT];
    if (recipient === undefined || !txKey.publicKey().equals(delivery.txViewingPublicKey))
      throw invalidMeasuredDeposit();
    secret = txKeySlotSecret({
      ...delivery,
      txViewingKey: txKey,
      recipientViewingKey: X25519PublicKey.fromBytes(taggedX25519(recipient)),
    });
    const { record, payload } = openDescriptorRecord(body, event.asset, secret);
    const ownerOpening = checkPublishedOwner(record, event);
    return {
      record: effectiveRecord(record, event),
      ownerOpening,
      payload,
      txViewingPublicKey: delivery.txViewingPublicKey,
    };
  } finally {
    secret?.fill(0);
    txKey.destroy();
  }
}

/** A nonzero Ring key is unpublished; its owner opening needs a separate trusted resolution. */
export type MeasuredAuditorRecord = OutputRecord &
  Readonly<{ ownerOpening: "verified" | "unresolved" }>;

function checkPublishedOwner(
  record: OutputRecord,
  event: RingDepositOutput,
): "verified" | "unresolved" {
  const nullifierPk = namedNullifierPk(record.key);
  if (nullifierPk === undefined) return "unresolved";
  try {
    const owner = ownerHash(solanaOwnerIdentity(record.ownerKey), nullifierPk) as Bytes32;
    if (!equalBytes(ownerUtxoHash(owner, record.blinding), event.ownerUtxoHash))
      throw invalidMeasuredDeposit();
    return "verified";
  } catch {
    throw invalidMeasuredDeposit();
  }
}

function deliveryOf(event: RingDepositOutput) {
  const descriptor = measuredDescriptor(event);
  return {
    ...descriptor,
    delivery: {
      txViewingPublicKey: X25519PublicKey.fromBytes(descriptor.txViewingKey),
      salt: descriptor.data.salt,
      outputIndex: MEASURED_DESCRIPTOR_SLOT,
      firstNullifier: RingTransactData.firstNullifier(descriptor.data),
    },
  };
}

function openDescriptorRecord(
  body: Uint8Array,
  asset: RingDepositOutput["asset"],
  secret: Bytes32,
) {
  const opened = openOutputSlot(secret, body, { data: false, ringData: false });
  if (
    opened.record.kind !== RecordKind.ring ||
    opened.record.amount !== 1n ||
    opened.record.mint !== asset
  )
    throw invalidMeasuredDeposit();
  return opened;
}

function effectiveRecord(record: OutputRecord, event: RingDepositOutput): OutputRecord {
  return Object.freeze({ ...record, amount: event.amount, ringDataHash: event.ringDataHash });
}
