// Opt in with a stock Localnet fixture and independently replayed providers. See measured-output.md.
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { performance } from "node:perf_hooks";
import { promisify } from "node:util";

import { LocalKeys, ShieldedKeypair, SigningKey, Wallet, type Bytes32 } from "@heliuslabs/spr";
import {
  associatedTokenAddress,
  compileUnsignedTransaction,
  createAssociatedTokenAccountInstruction,
  createSplInterfaceInstruction,
  decodeRingDepositOutput,
  readOutputFrame,
  SOL_INTERFACE,
  splInterfaceWithBump,
  ZERO_NULLIFIER_PK,
} from "@heliuslabs/spr/internal";
import {
  decodeTreeFees,
  SHIELDED_POOL_PROGRAM_ID,
  SPL_TOKEN_2022_PROGRAM_ID,
  SPL_TOKEN_PROGRAM_ID,
  TRANSACTION_SIZE_LIMIT,
} from "@heliuslabs/spr/interface";
import { ShieldedAddress, X25519Keypair } from "@heliuslabs/spr/keypair";
import { ownerUtxoHash, SOL_MINT } from "@heliuslabs/spr/transaction";
import { getTransferSolInstruction } from "@solana-program/system";
import {
  AuthorityType,
  getSetAuthorityInstruction,
  getTransferCheckedInstruction,
} from "@solana-program/token";
import {
  address,
  createKeyPairSignerFromBytes,
  generateKeyPairSigner,
  getBase58Encoder,
  getBase64EncodedWireTransaction,
  signTransactionWithSigners,
  type Address,
  type Instruction,
  type Signature,
  type TransactionPartialSigner,
} from "@solana/kit";
import { describe, expect, it, vi } from "vitest";

import {
  AnonymousWallet,
  buildSettleActualOutputInstruction,
  createRingMergeSubmission,
  createRingWithdrawalSubmission,
  fetchRingPolicy,
  messageSignerReader,
  messageSignerSpendSigner,
  openActualOutputForAuditor,
  prepareActualOutputDescriptor,
  PreparedRingDeposit,
  RingReaderGrantRequest,
  RingRpc,
  syncRingWallet,
  ViewingHistory,
} from "../../src/ring/index.js";
import { nullifierKeyMergeSealer } from "../../src/ring/advanced.js";
import { RingAddress, RingPaymentRequest } from "../../src/crypto/keys/ring-address.js";
import { extended } from "../../src/operations/workflow/extended.js";
import { actualOutputReservationAddresses } from "../../src/operations/payments/actual-output-reservation.js";
import { createCustomRingClient, type CustomRingClient } from "../../src/rpc/client.js";
import { zeroKeyNullifier } from "../../src/state/exposed-notes.js";
import { authoritySigner } from "./localnet-kms.js";
import { requiredEnv, type Actor } from "./live-helpers.js";
import {
  airdrop,
  enroll,
  freshActor,
  ringKeys,
  settle,
  waitForAudited,
} from "./ring-live-helpers.js";

const CU_LIMIT = 1_400_000;
const FIXTURE_MINIMUM = 1_000n;
const RECORD_TAG = new TextEncoder().encode("CRADNOTE");
const ZERO_HASH = new Uint8Array(32);
const MEASURED_HASH = new Uint8Array(32);
MEASURED_HASH.set(RECORD_TAG, 24);
const RING_SETTLEMENT_ERROR = { InstructionError: [1n, { Custom: 8242n }] };
const SPP_RESERVATION_EXISTS = { InstructionError: [1n, { Custom: 7043n }] };

type Endpoints = Readonly<{ rpcUrl: string; indexerUrl: string; proverUrl: string }>;
type Asset = Readonly<{ name: string; mint: Address; tokenProgram?: Address }>;
interface Fixture extends Endpoints {
  readonly genesisHash: string;
  readonly ringProgram: string;
  readonly tree: string;
  readonly ringRpcUrl: string;
  readonly closedServices: readonly string[];
  readonly payerFile: string;
  readonly rustOwnerFile: string;
  readonly assetFile: string;
  readonly custodyFile: string;
  readonly kmsUrl: string;
  readonly switchCommand: string;
  readonly independentNetworkFile: string;
  readonly nativeToTsOwnerFile?: string;
  readonly nativeIssuanceEvidenceFile?: string;
}

function loopback(value: string): string {
  const url = new URL(value);
  expect(url.origin).toBe(value);
  expect(url.protocol).toBe("http:");
  expect(["127.0.0.1", "localhost"]).toContain(url.hostname);
  expect(url.port).not.toBe("");
  return value;
}

async function readJson<T>(path: string): Promise<T> {
  return JSON.parse(await readFile(path, "utf8")) as T;
}

function metric(name: string, values: Readonly<Record<string, unknown>>) {
  process.stdout.write(`${JSON.stringify({ measured: name, ...values })}\n`);
}

async function measuredClient(
  fixture: Fixture,
  endpoints: Endpoints,
  originReads?: { count: number },
) {
  for (const endpoint of Object.values(endpoints)) loopback(endpoint);
  const client = await createCustomRingClient({
    solanaRpcUrl: endpoints.rpcUrl,
    indexerUrl: endpoints.indexerUrl,
    proverUrl: endpoints.proverUrl,
    tree: address(fixture.tree),
    commitment: "finalized",
    proofDataSource: "prover",
    indexerConfig: { poll: { numRetries: 180, delayMs: 250n, maxDelayMs: 2_000n } },
    fetch(input, init) {
      const url = new URL(input instanceof Request ? input.url : input);
      expect(Object.values(endpoints)).toContain(url.origin);
      if (originReads && url.origin === endpoints.rpcUrl && typeof init?.body === "string") {
        const { method } = JSON.parse(init.body) as { method?: string };
        if (method === "getTransaction") originReads.count++;
      }
      return globalThis.fetch(input, init);
    },
  });
  expect(await client.solanaRpc.getGenesisHash().send()).toBe(fixture.genesisHash);
  return client;
}

async function finalized(client: CustomRingClient, signature: Signature) {
  const deadline = performance.now() + 75_000;
  while (performance.now() < deadline) {
    const info = await client.solanaRpc
      .getTransaction(signature, {
        commitment: "finalized",
        encoding: "json",
        maxSupportedTransactionVersion: 1,
      })
      .send();
    if (info?.meta !== null && info?.meta !== undefined) return { ...info, meta: info.meta };
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error("The validator did not finalize the transaction");
}

async function land(
  client: CustomRingClient,
  feePayer: TransactionPartialSigner,
  instructions: readonly Instruction[],
  signers: readonly TransactionPartialSigner[],
  computeUnitLimit = CU_LIMIT,
) {
  const transaction = compileUnsignedTransaction({
    feePayer: feePayer.address,
    lifetime: await client.getLatestBlockhash(),
    computeUnitLimit,
    instructions,
  });
  const signed = await signTransactionWithSigners([feePayer, ...signers], transaction);
  const wire = getBase64EncodedWireTransaction(signed);
  const wireBytes = Buffer.from(wire, "base64").length;
  expect(wireBytes).toBeLessThanOrEqual(TRANSACTION_SIZE_LIMIT);
  const signature = await client.solanaRpc
    .sendTransaction(wire, {
      encoding: "base64",
      skipPreflight: true,
      preflightCommitment: "finalized",
    })
    .send();
  return { ...(await finalized(client, signature)), signature, wireBytes };
}

async function account(client: CustomRingClient, key: Address) {
  return (
    await client.solanaRpc
      .getAccountInfo(key, {
        encoding: "base64",
        commitment: "finalized",
      })
      .send()
  ).value;
}

async function balance(client: CustomRingClient, key: Address, asset: Asset) {
  if (asset.tokenProgram === undefined) return client.getBalance(key);
  const info = await client.solanaRpc
    .getTokenAccountBalance(key, { commitment: "finalized" })
    .send();
  return BigInt(info.value.amount);
}

function hold(actor: Actor, program: Address, asset: Asset): bigint {
  return actor.wallet
    .utxos()
    .filter(
      ({ spent, utxo }) => !spent && utxo.ringProgramId === program && utxo.asset === asset.mint,
    )
    .reduce((total, entry) => total + entry.utxo.amount, 0n);
}

function freshWallet(client: CustomRingClient, actor: Pick<Actor, "signer" | "keypair">): Actor {
  return {
    signer: actor.signer,
    keypair: actor.keypair,
    wallet: new Wallet({ identity: actor.keypair.shieldedAddress() }),
    keys: LocalKeys.fromKeypair(actor.keypair, client.proofService),
  };
}

async function fixtureActor(client: CustomRingClient, keypairFile: string): Promise<Actor> {
  const bytes = Uint8Array.from(await readJson<number[]>(keypairFile));
  const seed = bytes.slice(0, 32) as Bytes32;
  try {
    const signer = await createKeyPairSignerFromBytes(bytes);
    const keypair = ShieldedKeypair.fromKeypair(SigningKey.fromEd25519Bytes(seed));
    return freshWallet(client, { signer, keypair });
  } finally {
    bytes.fill(0);
    seed.fill(0);
  }
}

const recipientHistory = new WeakMap<ShieldedKeypair, ViewingHistory>();

async function measuredRecipient(actor: Actor, ringProgramId: Address, zeroKey = false) {
  const keys = ringKeys(actor);
  const holder = keys.address();
  const history =
    recipientHistory.get(actor.keypair) ?? ViewingHistory.create(holder.viewingPublicKey, 0n);
  const request = await history.requestTag(keys);
  recipientHistory.set(actor.keypair, request.history);
  return {
    kind: "anonymousPayment" as const,
    to: new RingPaymentRequest({
      address: new RingAddress({
        recipient: zeroKey
          ? ShieldedAddress.fromPublicKeys(
              holder.signingPublicKey,
              ZERO_NULLIFIER_PK as Bytes32,
              holder.viewingPublicKey,
            )
          : holder,
        ringProgramId,
        listSalt: zeroKey ? (ZERO_HASH as Bytes32) : await keys.listSalt(ringProgramId),
      }),
      tag: request.tag,
    }),
  };
}

async function scan(client: CustomRingClient, actor: Actor, doc: AnonymousWallet) {
  await syncRingWallet({
    client,
    wallet: doc,
    keys: ringKeys(actor),
    config: { requireSlot: await client.getSlot() },
  });
}

function ledger(actor: Actor, ring: Address) {
  const history = ViewingHistory.create(
    actor.keypair.shieldedAddress().viewingPublicKey,
    0n,
  ).withRing(ring);
  return AnonymousWallet.create(actor.wallet, history);
}

interface NativeIssuanceEvidence {
  readonly genesisHash: string;
  readonly ringProgram: string;
  readonly holder: string;
  readonly deposits: readonly {
    readonly asset: string;
    readonly mint: string;
    readonly amount: string;
    readonly settlementSignature: Signature;
    readonly slot: string;
    readonly measuredCommitment: string;
    readonly spendNullifier: string;
  }[];
}

interface HolderDeposit {
  readonly asset: Asset;
  readonly amount: bigint;
  readonly zeroKey: boolean;
  readonly signature: Signature;
  readonly slot: bigint;
}

async function seedHolderDeposit(
  client: CustomRingClient,
  ringProgramId: Address,
  payer: TransactionPartialSigner,
  recipient: Awaited<ReturnType<typeof measuredRecipient>>,
  deposit: Omit<HolderDeposit, "signature" | "slot">,
): Promise<HolderDeposit> {
  const { asset, amount } = deposit;
  const depositor = await generateKeyPairSigner();
  const tokenProgram = asset.tokenProgram;
  const keepLamports = 1_000_000n;
  const spl =
    tokenProgram === undefined
      ? undefined
      : {
          tokenProgram,
          source: await associatedTokenAddress(payer.address, asset.mint, tokenProgram),
          execution: await associatedTokenAddress(depositor.address, asset.mint, tokenProgram),
        };
  if (spl !== undefined) {
    const setup = await createAssociatedTokenAccountInstruction({
      payer,
      owner: depositor.address,
      mint: asset.mint,
      tokenProgram: spl.tokenProgram,
    });
    expect((await land(client, payer, [setup], [], 200_000)).meta.err).toBeNull();
  }
  const funding =
    spl === undefined
      ? getTransferSolInstruction({
          source: payer,
          destination: depositor.address,
          amount: amount + keepLamports,
        })
      : getTransferCheckedInstruction(
          {
            source: spl.source,
            mint: asset.mint,
            destination: spl.execution,
            authority: payer,
            amount,
            decimals: 0,
          },
          { programAddress: spl.tokenProgram },
        );
  const descriptor = await prepareActualOutputDescriptor({
    client,
    ringProgramId,
    feePayer: payer.address,
    depositor,
    recipient,
    asset: asset.mint,
    minimumOutput: amount,
    keepLamports: spl === undefined ? keepLamports : 0n,
    expiryUnixTs: 0xffff_ffff,
    ...(spl === undefined
      ? {}
      : { splTokenAccount: spl.execution, splTokenProgram: spl.tokenProgram }),
  });
  const instruction = await buildSettleActualOutputInstruction({
    descriptor,
    authority: depositor.address,
    reservationPayer: payer.address,
    minimumOutput: amount,
    expiryUnixTs: descriptor.expiryUnixTs,
    ...(spl === undefined
      ? { keepLamports }
      : { keepLamports: 0n, sourceTokenAccount: spl.execution, tokenProgram: spl.tokenProgram }),
  });
  const vault = spl === undefined ? SOL_INTERFACE : (await splInterfaceWithBump(asset.mint))[0];
  const beforeVault = await balance(client, vault, asset);
  const result = await land(client, payer, [funding, instruction], [depositor]);
  expect(result.meta.err).toBeNull();
  expect((await balance(client, vault, asset)) - beforeVault).toBe(amount);
  expect(await balance(client, spl?.execution ?? depositor.address, asset)).toBe(
    spl === undefined ? keepLamports : 0n,
  );
  metric("cross-client fixture settlement", {
    asset: asset.name,
    zeroKey: deposit.zeroKey,
    amount: String(amount),
    signature: result.signature,
    slot: String(result.slot),
  });
  return { ...deposit, signature: result.signature, slot: result.slot };
}

async function checkMeasuredHistory(
  client: CustomRingClient,
  holder: Actor,
  ringProgramId: Address,
  deposits: readonly HolderDeposit[],
) {
  const recovered = freshWallet(client, holder);
  const document = ledger(recovered, ringProgramId);
  await scan(client, recovered, document);
  return deposits.map((deposit) => {
    const { asset, amount, zeroKey } = deposit;
    const note = document
      .notes()
      .find((entry) => entry.utxo.asset === asset.mint && entry.utxo.amount === amount);
    if (note === undefined) throw new Error(`missing measured ${asset.name} note`);
    const owner = recovered.keypair.shieldedAddress();
    const nullifierPk = zeroKey ? (ZERO_NULLIFIER_PK as Bytes32) : owner.nullifierPublicKey;
    expect(note.spent).toBe(false);
    expect(note.ringDataHash).toEqual(MEASURED_HASH);
    expect(
      note.utxo.hash(nullifierPk, note.outputContext.treeId, undefined, note.ringDataHash),
    ).toEqual(note.outputContext.hash);
    const hash = note.outputContext.hash;
    const nullifier = zeroKey
      ? zeroKeyNullifier(hash, note.utxo.blinding)
      : note.utxo.nullifier(hash, recovered.keypair.nullifierKey());
    expect(nullifier).toEqual(note.nullifier);
    const holding = document.balances().get(asset.mint);
    expect(holding?.spendable).toBe(
      deposits
        .filter((entry) => entry.asset.mint === asset.mint && !entry.zeroKey)
        .reduce((sum, entry) => sum + entry.amount, 0n),
    );
    expect(holding?.exposedIfSpent).toBe(
      deposits
        .filter((entry) => entry.asset.mint === asset.mint && entry.zeroKey)
        .reduce((sum, entry) => sum + entry.amount, 0n),
    );
    return { ...deposit, commitment: hash, nullifierPk, nullifier };
  });
}

async function checkRustIssuance(
  fixture: Fixture,
  client: CustomRingClient,
  ringProgramId: Address,
  assets: readonly Asset[],
) {
  const { nativeToTsOwnerFile, nativeIssuanceEvidenceFile } = fixture;
  if (nativeToTsOwnerFile === undefined && nativeIssuanceEvidenceFile === undefined) return;
  if (nativeToTsOwnerFile === undefined || nativeIssuanceEvidenceFile === undefined)
    throw new Error("Rust issuance requires both the original holder and public evidence files");

  const holder = await fixtureActor(client, nativeToTsOwnerFile);
  const evidence = await readJson<NativeIssuanceEvidence>(nativeIssuanceEvidenceFile);
  expect(evidence.genesisHash).toBe(fixture.genesisHash);
  expect(evidence.ringProgram).toBe(ringProgramId);
  expect(evidence.holder).toBe(holder.signer.address);
  expect(evidence.deposits.map(({ asset }) => asset)).toEqual(assets.map(({ name }) => name));

  const deposits: HolderDeposit[] = evidence.deposits.map((receipt, index) => {
    const asset = assets[index];
    if (asset === undefined) throw new Error("unexpected native fixture asset");
    expect(receipt.mint).toBe(asset.mint);
    return {
      asset,
      amount: BigInt(receipt.amount),
      zeroKey: false,
      signature: receipt.settlementSignature,
      slot: BigInt(receipt.slot),
    };
  });
  const history = await checkMeasuredHistory(client, holder, ringProgramId, deposits);
  for (const [index, note] of history.entries()) {
    const receipt = evidence.deposits[index];
    expect(Buffer.from(note.commitment).toString("hex")).toBe(receipt?.measuredCommitment);
    expect(Buffer.from(note.nullifier).toString("hex")).toBe(receipt?.spendNullifier);
  }
  return { holder, deposits, history };
}

async function exitRustIssuance(
  client: CustomRingClient,
  ringProgramId: Address,
  feePayer: TransactionPartialSigner,
  recipient: Address,
  original: NonNullable<Awaited<ReturnType<typeof checkRustIssuance>>>,
) {
  const { holder, deposits, history } = original;
  expect(await checkMeasuredHistory(client, holder, ringProgramId, deposits)).toEqual(history);
  const recovered = freshWallet(client, holder);
  const document = ledger(recovered, ringProgramId);
  await scan(client, recovered, document);
  for (const { asset, amount } of deposits) {
    const tokenProgram = asset.tokenProgram;
    const [vault, destination] =
      tokenProgram === undefined
        ? [SOL_INTERFACE, recipient]
        : await Promise.all([
            splInterfaceWithBump(asset.mint).then(([address]) => address),
            associatedTokenAddress(recipient, asset.mint, tokenProgram),
          ]);
    const vaultBefore = await balance(client, vault, asset);
    const destinationBefore =
      (await account(client, destination)) === null
        ? 0n
        : await balance(client, destination, asset);
    const withdrawal = await createRingWithdrawalSubmission({
      client,
      ringProgramId,
      wallet: recovered.wallet,
      keys: ringKeys(recovered),
      feePayer: feePayer.address,
      recipient,
      amount,
      asset: asset.mint,
      ...(tokenProgram === undefined ? {} : { splTokenProgram: tokenProgram }),
      anonymous: {
        signer: messageSignerSpendSigner(recovered.signer),
        reply: null,
        ...(tokenProgram === undefined ? {} : { exitTokenOwner: recipient }),
      },
    });
    const { signature } = await settle(withdrawal, client, [feePayer]);
    const chain = await finalized(client, signature);
    expect(chain.meta.err).toBeNull();
    expect(chain.transaction.message.accountKeys).not.toContain(holder.signer.address);
    expect(vaultBefore - (await balance(client, vault, asset))).toBe(amount);
    expect((await balance(client, destination, asset)) - destinationBefore).toBe(amount);
    const cold = freshWallet(client, holder);
    await scan(client, cold, ledger(cold, ringProgramId));
    expect(hold(cold, ringProgramId, asset)).toBe(0n);
    await scan(client, recovered, document);
    metric("Rust issuance TypeScript independent exit", {
      asset: asset.name,
      signature,
      slot: String(chain.slot),
      amount: String(amount),
    });
  }
}

async function checkRingRpcHistory(
  fixture: Fixture,
  ringRpc: RingRpc,
  holder: Actor,
  ringProgramId: Address,
  deposits: Awaited<ReturnType<typeof checkMeasuredHistory>>,
) {
  const target = {
    cluster: getBase58Encoder().encode(fixture.genesisHash) as Bytes32,
    service: (await ringRpc.health()).servicePublicKey,
    ringProgramId,
  };
  const auditor = await generateKeyPairSigner();
  const wallet = holder.signer.address;
  const query = { target, wallet, signer: messageSignerReader(holder.signer) };
  await expect(
    ringRpc.getWalletStatus({
      ...query,
      signer: messageSignerReader(auditor),
    }),
  ).rejects.toMatchObject({ code: "RING_RPC" });
  await ringRpc.setReaderGrant(
    await RingReaderGrantRequest.forGrant(target, {
      reader: auditor.address,
      action: "grant",
    }).sign(authoritySigner()),
  );

  for (const deposit of deposits) {
    const row = await waitForAudited(ringRpc, target, auditor, deposit.signature);
    expect(row.slot).toBe(deposit.slot);
    expect(row.realInputs).toBe(0);
    expect(row.nullifiers).toHaveLength(0);
    expect(row.withdrawals).toHaveLength(0);
    expect(row.spenders).toHaveLength(0);
    expect(row.signers).not.toContain(wallet);
    expect(row.payloadErrors).toHaveLength(0);
    expect(row.outputs).toHaveLength(1);
    const output = row.outputs[0];
    expect(output?.outputContext.hash).toEqual(deposit.commitment);
    expect(output?.opening).toMatchObject({
      kind: "ring",
      utxo: { mint: deposit.asset.mint, amount: deposit.amount, ringDataHash: MEASURED_HASH },
    });
  }
  const auditedQuery = {
    target,
    signer: messageSignerReader(auditor),
    utxoHashes: deposits.map(({ commitment }) => commitment),
  };
  // Signed history reads do not populate the service's periodic UTXO backfill.
  await expect
    .poll(
      async () => {
        const page = await ringRpc.getAuditedUtxos(auditedQuery);
        return page.utxos.filter((utxo) => utxo !== undefined).length;
      },
      { timeout: 120_000, interval: 1_000 },
    )
    .toBe(deposits.length);
  const utxos = await ringRpc.getAuditedUtxos(auditedQuery);
  const firstActivityPage = await ringRpc.getWalletActivity({ ...query, limit: 100n });
  const activityItems = [...firstActivityPage.items];
  let activityCursor = firstActivityPage.cursor;
  for (let page = 0; activityCursor !== undefined; page++) {
    if (page >= 100) throw new Error("wallet activity exceeded 100 pages");
    const next = await ringRpc.getWalletActivity({
      ...query,
      cursor: activityCursor,
      limit: 100n,
    });
    activityItems.push(...next.items);
    if (next.cursor !== undefined && Buffer.from(next.cursor).equals(Buffer.from(activityCursor)))
      throw new Error("wallet activity repeated its pagination cursor");
    activityCursor = next.cursor;
  }
  const status = await ringRpc.getWalletStatus(query);
  expect(status.enrollment).toBe("applied");
  for (const [index, deposit] of deposits.entries()) {
    const { amount, asset, commitment, signature, zeroKey } = deposit;
    expect(utxos.utxos[index]).toMatchObject({
      signature,
      utxoHash: commitment,
      utxo: { amount, mint: asset.mint, ringDataHash: MEASURED_HASH },
    });
    const item = activityItems.find((entry) => entry.signature === signature);
    expect(item?.view).toMatchObject({ role: "recipient", withdrawals: [] });
    expect(item?.view.outputs).toHaveLength(1);
    expect(item?.view.outputs[0]?.outputContext.hash).toEqual(commitment);
    expect(status.notes.find((note) => note.signature === signature)).toMatchObject({
      amount,
      mint: asset.mint,
      ringDataHash: MEASURED_HASH,
      nullifierPk: deposit.nullifierPk,
      status: zeroKey ? "exposedIfSpent" : "unspent",
      utxoHash: commitment,
    });
    expect(status.historyThrough).toBeGreaterThanOrEqual(deposit.slot);
  }
  expect(new Map(status.balances.map(({ mint, amount }) => [mint, amount]))).toEqual(
    new Map(
      deposits.filter(({ zeroKey }) => !zeroKey).map(({ asset, amount }) => [asset.mint, amount]),
    ),
  );
  metric("signed Ring RPC history", {
    wallet: wallet,
    transactions: deposits.length,
    historyThrough: String(status.historyThrough),
    balances: status.balances.map(({ mint, amount }) => ({ mint, amount: String(amount) })),
  });
}

async function auditKey(fixture: Fixture): Promise<X25519Keypair> {
  const custody = await readJson<{ auditor: { key_arn: string; ciphertext: string } }>(
    fixture.custodyFile,
  );
  const { auditor: wrapped } = custody;
  const reply = await fetch(loopback(fixture.kmsUrl), {
    method: "POST",
    redirect: "error",
    headers: {
      "content-type": "application/x-amz-json-1.1",
      "x-amz-target": "TrentService.Decrypt",
    },
    body: JSON.stringify({
      KeyId: wrapped.key_arn,
      CiphertextBlob: wrapped.ciphertext,
      EncryptionContext: {
        application: "zolana-custom-rings-v1",
        deployment: "localnet",
        genesis: fixture.genesisHash,
        ring: fixture.ringProgram,
        purpose: "auditor",
      },
    }),
  });
  expect(reply.ok).toBe(true);
  const decrypted = (await reply.json()) as { KeyId: string; Plaintext: string };
  expect(decrypted.KeyId === wrapped.key_arn).toBe(true);
  const bytes = Buffer.from(decrypted.Plaintext, "base64");
  try {
    return X25519Keypair.fromBytes(bytes);
  } finally {
    bytes.fill(0);
  }
}

describe.skipIf(process.env.RING_MEASURED_CONTEXT === undefined)("measured ring deposit", () => {
  it("settles genuine proofs, proves atomic rollback, and exits from independent history", async () => {
    const fixture = await readJson<Fixture>(requiredEnv("RING_MEASURED_CONTEXT"));
    const { rpcUrl, indexerUrl, proverUrl } = fixture;
    const client = await measuredClient(fixture, { rpcUrl, indexerUrl, proverUrl });
    const tree = address(fixture.tree);
    const ringProgramId = address(fixture.ringProgram);
    const { classic, metadata, fee, zeroFee } = await readJson<
      Record<"classic" | "metadata" | "fee" | "zeroFee", string>
    >(fixture.assetFile);
    const payer = await createKeyPairSignerFromBytes(
      Uint8Array.from(await readJson<number[]>(fixture.payerFile)),
    );
    const owner = await freshActor(client);
    const rustOwner = await fixtureActor(client, fixture.rustOwnerFile);
    const exitPayer = await generateKeyPairSigner();
    const exitRecipient = await generateKeyPairSigner();
    await airdrop(client, exitPayer.address);

    const solAmount = 2_000_000n;
    const depositRecipient = await measuredRecipient(owner, ringProgramId);
    const ordinary = await PreparedRingDeposit.prepare({
      client,
      ringProgramId,
      feePayer: payer.address,
      recipient: depositRecipient,
      amount: solAmount,
    });
    const proven = await ordinary.prove(client);
    const ordinaryOwnerHash = ownerUtxoHash(
      owner.keypair.shieldedAddress().ownerHash(),
      proven.utxo.blinding,
    );
    const ordinaryReservation = await actualOutputReservationAddresses(
      ringProgramId,
      ordinaryOwnerHash,
    );
    expect(await account(client, ordinaryReservation.nullifierPda)).toBeNull();
    const ordinaryDeposit = await land(client, payer, [proven.instruction], []);
    expect(ordinaryDeposit.meta.err).toBeNull();
    expect(await account(client, ordinaryReservation.nullifierPda)).toBeNull();
    metric("conventional SOL deposit", {
      signature: ordinaryDeposit.signature,
      amount: String(solAmount),
    });

    const sol = { name: "SOL", mint: SOL_MINT };
    const tokens: readonly Asset[] = [
      { name: "classic SPL", mint: address(classic), tokenProgram: SPL_TOKEN_PROGRAM_ID },
      {
        name: "Token-2022 metadata",
        mint: address(metadata),
        tokenProgram: SPL_TOKEN_2022_PROGRAM_ID,
      },
      {
        name: "Token-2022 zero transfer fee",
        mint: address(zeroFee),
        tokenProgram: SPL_TOKEN_2022_PROGRAM_ID,
      },
      {
        name: "Token-2022 transfer fee",
        mint: address(fee),
        tokenProgram: SPL_TOKEN_2022_PROGRAM_ID,
      },
    ];
    const actuals = new Map<Address, bigint>();
    const successes = new Map<
      Signature,
      Readonly<{ asset: Asset; actual: bigint; certificate: Uint8Array }>
    >();
    let firstSettlementSlot: bigint | undefined;
    const prepareRing = vi.spyOn(client, "proveRing");
    const prepareRingSpp = vi.spyOn(client, "proveRingTransact");
    const prepareReservation = vi.spyOn(client, "proveTransact");
    for (const asset of [sol, ...tokens]) {
      const authority = await generateKeyPairSigner();
      const tokenProgram = "tokenProgram" in asset ? asset.tokenProgram : undefined;
      const tokenAccounts =
        tokenProgram === undefined
          ? undefined
          : {
              tokenProgram,
              inventoried: await associatedTokenAddress(payer.address, asset.mint, tokenProgram),
              execution: await associatedTokenAddress(authority.address, asset.mint, tokenProgram),
            };
      const vault =
        tokenAccounts === undefined ? SOL_INTERFACE : (await splInterfaceWithBump(asset.mint))[0];
      if (tokenAccounts !== undefined) {
        const setup = [];
        if ((await account(client, vault)) === null)
          setup.push(
            await createSplInterfaceInstruction({
              authority: payer,
              mint: asset.mint,
              tokenProgram: tokenAccounts.tokenProgram,
            }),
          );
        setup.push(
          await createAssociatedTokenAccountInstruction({
            payer,
            owner: authority.address,
            mint: asset.mint,
            tokenProgram: tokenAccounts.tokenProgram,
          }),
        );
        const created = await land(client, payer, setup, [], 200_000);
        expect(created.meta.err).toBeNull();
        expect(await account(client, vault)).not.toBeNull();
      }

      prepareRing.mockClear();
      prepareRingSpp.mockClear();
      prepareReservation.mockClear();
      const actual = tokenAccounts === undefined ? solAmount : 2_000n;
      const keepLamports = tokenAccounts === undefined ? 1_000_000n : 0n;
      const minimum =
        tokenAccounts === undefined || asset.mint === classic ? actual : FIXTURE_MINIMUM;
      const prepareStart = performance.now();
      const recipient = await measuredRecipient(owner, ringProgramId);
      const prepare = () =>
        prepareActualOutputDescriptor({
          client,
          ringProgramId,
          feePayer: payer.address,
          depositor: authority,
          recipient,
          asset: asset.mint,
          minimumOutput: minimum,
          keepLamports,
          expiryUnixTs: 0xffff_ffff,
          ...(tokenAccounts === undefined
            ? {}
            : {
                splTokenAccount: tokenAccounts.execution,
                splTokenProgram: tokenAccounts.tokenProgram,
              }),
        });
      if (asset.mint === fee) {
        await expect(prepare()).rejects.toMatchObject({
          code: "RING_MEASURED_TRANSFER_FEE_UNSUPPORTED",
        });
        expect(prepareRing).not.toHaveBeenCalled();
        expect(prepareRingSpp).not.toHaveBeenCalled();
        expect(prepareReservation).not.toHaveBeenCalled();
        metric("positive transfer fee refused before proof", { asset: asset.name });
        continue;
      }
      const descriptor = await prepare();
      const preparationMs = Math.round(performance.now() - prepareStart);
      expect(prepareRing).toHaveBeenCalledTimes(1);
      expect(prepareRingSpp).not.toHaveBeenCalled();
      expect(prepareReservation).toHaveBeenCalledTimes(1);
      const reservationFor = (ownerUtxoHash: typeof descriptor.ownerUtxoHash) =>
        actualOutputReservationAddresses(ringProgramId, ownerUtxoHash);
      const reservation = await reservationFor(descriptor.ownerUtxoHash);
      if (asset.mint === SOL_MINT) expect(descriptor.ownerUtxoHash).not.toEqual(ordinaryOwnerHash);
      const addressTree = await account(client, reservation.addressTree);
      if (addressTree === null) throw new Error("the canonical SPP address tree is missing");
      const { feePerTree: reservationFee } = decodeTreeFees(
        Buffer.from(addressTree.data[0], "base64"),
      ).fees;
      const funded = actual + keepLamports;
      const funding =
        tokenAccounts === undefined
          ? getTransferSolInstruction({
              source: payer,
              destination: authority.address,
              amount: funded,
            })
          : getTransferCheckedInstruction(
              {
                source: tokenAccounts.inventoried,
                mint: asset.mint,
                destination: tokenAccounts.execution,
                authority: payer,
                amount: actual,
                decimals: 0,
              },
              { programAddress: tokenAccounts.tokenProgram },
            );
      const settlement = (minimumOutput: bigint, input = descriptor, signer = authority.address) =>
        buildSettleActualOutputInstruction({
          descriptor: input,
          authority: signer,
          reservationPayer: payer.address,
          minimumOutput,
          keepLamports,
          expiryUnixTs: descriptor.expiryUnixTs,
          ...(tokenAccounts === undefined
            ? {}
            : {
                sourceTokenAccount: tokenAccounts.execution,
                tokenProgram: tokenAccounts.tokenProgram,
              }),
        });
      const source = tokenAccounts?.execution ?? authority.address;
      const state = async () => ({
        vault: await balance(client, vault, asset),
        source: await balance(client, source, asset),
        inventory:
          tokenAccounts === undefined
            ? undefined
            : await balance(client, tokenAccounts.inventoried, asset),
        tree: createHash("sha256")
          .update((await account(client, tree))?.data[0] ?? "")
          .digest("hex"),
        addressTree: createHash("sha256")
          .update((await account(client, reservation.addressTree))?.data[0] ?? "")
          .digest("hex"),
        reservation: await account(client, reservation.nullifierPda),
      });

      const initial = await state();
      expect(initial.source).toBe(0n);
      expect(initial.reservation).toBeNull();
      const rejection = async (
        label: string,
        instruction: Instruction,
        signer: TransactionPartialSigner,
        expected?: unknown,
        beforeSettlement: readonly Instruction[] = [],
        fundingInstruction: Instruction = funding,
      ) => {
        const rejected = await land(
          client,
          payer,
          [fundingInstruction, ...beforeSettlement, instruction],
          [signer],
        );
        expect(rejected.meta.err).not.toBeNull();
        if (expected !== undefined) expect(rejected.meta.err).toEqual(expected);
        expect(await state()).toEqual(initial);
        metric("rejection", { label, asset: asset.name, signature: rejected.signature });
        return rejected;
      };

      if (tokenAccounts === undefined) {
        await expect(settlement(actual + 1n)).rejects.toMatchObject({
          code: "RING_BUILD_DEPOSIT",
        });
        const underfunded = getTransferSolInstruction({
          source: payer,
          destination: authority.address,
          amount: minimum - 1n + keepLamports,
        });
        await rejection(
          "below minimum",
          await settlement(minimum),
          authority,
          RING_SETTLEMENT_ERROR,
          [],
          underfunded,
        );
        const wrongTree = (await generateKeyPairSigner()).address;
        await expect(
          settlement(minimum, { ...descriptor, outputTree: wrongTree }),
        ).rejects.toMatchObject({ code: "RING_BUILD_DEPOSIT" });
        const correctTreeInstruction = await settlement(minimum);
        const badTree: Instruction = {
          ...correctTreeInstruction,
          accounts:
            correctTreeInstruction.accounts?.map((meta) =>
              meta.address === descriptor.outputTree ? { ...meta, address: wrongTree } : meta,
            ) ?? [],
        };
        await rejection("wrong tree", badTree, authority, RING_SETTLEMENT_ERROR);

        const invalid = descriptor.certificate.slice();
        invalid[0] = 0;
        await expect(
          settlement(minimum, { ...descriptor, certificate: invalid }),
        ).rejects.toMatchObject({ code: "RING_TRANSACT_DATA_INVALID" });

        const mismatched = { ...descriptor, ownerUtxoHash: descriptor.zeroChangeOwnerUtxoHash };
        const invalidReservation = await reservationFor(mismatched.ownerUtxoHash);
        await rejection(
          "wrong owner commitment",
          await settlement(minimum, mismatched),
          authority,
          RING_SETTLEMENT_ERROR,
        );
        expect(await account(client, invalidReservation.nullifierPda)).toBeNull();
      } else if (asset.mint === classic) {
        const outsider = await generateKeyPairSigner();
        await expect(settlement(minimum, descriptor, outsider.address)).rejects.toMatchObject({
          code: "RING_BUILD_DEPOSIT",
        });
        const correct = await settlement(minimum);
        // A source owned at preparation can change owner before settlement.
        const changeOwner = getSetAuthorityInstruction({
          owned: tokenAccounts.execution,
          owner: authority,
          authorityType: AuthorityType.AccountOwner,
          newAuthority: outsider.address,
        });
        const authorityError = await rejection(
          "wrong token source authority",
          correct,
          authority,
          undefined,
          [changeOwner],
        );
        expect(
          authorityError.meta.logMessages?.some((line) =>
            line.startsWith(`Program ${SHIELDED_POOL_PROGRAM_ID} failed:`),
          ),
        ).toBe(true);
        const replaceAccount = (from: Address, to: Address): Instruction => ({
          ...correct,
          accounts:
            correct.accounts?.map((meta) =>
              meta.address === from ? { ...meta, address: to } : meta,
            ) ?? [],
        });
        await rejection(
          "wrong mint",
          replaceAccount(asset.mint, address(metadata)),
          authority,
          RING_SETTLEMENT_ERROR,
        );
        const vaultError = await rejection(
          "wrong settlement vault",
          replaceAccount(vault, outsider.address),
          authority,
        );
        expect(
          vaultError.meta.logMessages?.some((line) =>
            line.startsWith(`Program ${SHIELDED_POOL_PROGRAM_ID} failed:`),
          ),
        ).toBe(true);
      }

      const instruction = await settlement(minimum);
      const payerBefore = await client.getBalance(payer.address);
      const result = await land(client, payer, [funding, instruction], [authority]);
      expect(result.meta.err).toBeNull();
      const after = await state();
      expect(after.vault - initial.vault).toBe(actual);
      expect(after.source).toBe(keepLamports);
      if (after.inventory !== undefined && initial.inventory !== undefined)
        expect(initial.inventory - after.inventory).toBe(actual);
      expect(after.reservation?.owner).toBe(SHIELDED_POOL_PROGRAM_ID);
      expect(after.reservation?.space).toBe(11n);
      expect(after.addressTree).not.toBe(initial.addressTree);
      expect(after.tree).not.toBe(initial.tree);
      expect(payerBefore - (await client.getBalance(payer.address))).toBe(
        result.meta.fee + reservationFee + (tokenAccounts === undefined ? funded : 0n),
      );
      expect(result.meta.computeUnitsConsumed).toBeLessThan(BigInt(CU_LIMIT));
      const replay = await land(client, payer, [funding, instruction], [authority]);
      expect(replay.signature).not.toBe(result.signature);
      expect(replay.meta.err).toEqual(SPP_RESERVATION_EXISTS);
      expect(await state()).toEqual(after);
      successes.set(result.signature, { asset, actual, certificate: descriptor.certificate });
      firstSettlementSlot ??= result.slot;
      actuals.set(asset.mint, actual);
      metric("settlement", {
        asset: asset.name,
        signature: result.signature,
        minimum: String(minimum),
        actual: String(actual),
        wireBytes: result.wireBytes,
        accountKeys: result.transaction.message.accountKeys.length,
        preparationMs,
        reservationRentLamports: String(after.reservation?.lamports),
        computeUnits: String(result.meta.computeUnitsConsumed),
        feeLamports: String(result.meta.fee),
        reservationFeeLamports: String(reservationFee),
        replaySignature: replay.signature,
      });
    }
    prepareRing.mockRestore();
    prepareRingSpp.mockRestore();
    prepareReservation.mockRestore();

    const [classicAsset, metadataAsset, zeroFeeAsset] = tokens;
    if (classicAsset === undefined || metadataAsset === undefined || zeroFeeAsset === undefined)
      throw new Error("missing cross-client fixture assets");
    const native = await checkRustIssuance(fixture, client, ringProgramId, [
      sol,
      classicAsset,
      metadataAsset,
      zeroFeeAsset,
    ]);
    const rustSolAmount = 4_100_000n;
    const rustDeposits = [
      await seedHolderDeposit(
        client,
        ringProgramId,
        payer,
        await measuredRecipient(rustOwner, ringProgramId),
        {
          asset: sol,
          amount: rustSolAmount,
          zeroKey: false,
        },
      ),
      await seedHolderDeposit(
        client,
        ringProgramId,
        payer,
        await measuredRecipient(rustOwner, ringProgramId),
        {
          asset: classicAsset,
          amount: 2_300n,
          zeroKey: false,
        },
      ),
      await seedHolderDeposit(
        client,
        ringProgramId,
        payer,
        await measuredRecipient(rustOwner, ringProgramId),
        {
          asset: metadataAsset,
          amount: 2_600n,
          zeroKey: false,
        },
      ),
      await seedHolderDeposit(
        client,
        ringProgramId,
        payer,
        await measuredRecipient(rustOwner, ringProgramId),
        {
          asset: zeroFeeAsset,
          amount: 2_900n,
          zeroKey: false,
        },
      ),
      await seedHolderDeposit(
        client,
        ringProgramId,
        payer,
        await measuredRecipient(rustOwner, ringProgramId, true),
        {
          asset: sol,
          amount: 2_432_198n,
          zeroKey: true,
        },
      ),
    ];

    const auditor = await auditKey(fixture);
    try {
      const policy = await fetchRingPolicy(client, ringProgramId);
      expect(auditor.publicKey().equals(policy.auditorPublicKey)).toBe(true);
      if (firstSettlementSlot === undefined) throw new Error("no measured settlements");
      const rows = await client.getShieldedTransactionsByTags(
        {
          tags: [],
          ringProgramId,
          limit: 32,
          filters: { slot: { gt: firstSettlementSlot - 1n } },
        },
        {
          ...client.indexerConfig,
          requireSlot: await client.getSlot(),
        },
      );
      const verified = new Set();
      for (const event of rows.data.flatMap((row) => row.events)) {
        const expected = successes.get(event.txSignature);
        if (expected === undefined) continue;
        const opening = await openActualOutputForAuditor({
          transaction: event,
          solanaRpc: client.solanaRpc,
          auditor,
        });
        if (opening === undefined) continue;
        expect(opening.mint).toBe(expected.asset.mint);
        expect(opening.amount).toBe(expected.actual);
        expect(opening.ringDataHash).toEqual(MEASURED_HASH);
        const output = event.outputSlots[0];
        if (output === undefined) throw new Error("missing measured event output");
        const { encrypted } = decodeRingDepositOutput(readOutputFrame(output.payload).body);
        expect(encrypted.ciphertext.subarray(0, RECORD_TAG.length)).toEqual(RECORD_TAG);
        expect(encrypted.ciphertext[RECORD_TAG.length]).toBe(1);
        expect(encrypted.ciphertext.subarray(RECORD_TAG.length + 1)).toEqual(expected.certificate);
        verified.add(event.txSignature);
      }
      expect(verified.size).toBe(successes.size);
      metric("canonical auditor", { openedEvents: verified.size });
    } finally {
      auditor.destroy();
    }

    const ringRpc = new RingRpc(loopback(fixture.ringRpcUrl), { allowInsecureHttp: true });
    await enroll({ owner, ring: { client, ringProgramId, ringRpc } });
    await enroll({ owner: rustOwner, ring: { client, ringProgramId, ringRpc } });
    const rpcDeposits = await checkMeasuredHistory(client, rustOwner, ringProgramId, rustDeposits);
    await checkRingRpcHistory(fixture, ringRpc, rustOwner, ringProgramId, rpcDeposits);
    if (native !== undefined)
      await checkRingRpcHistory(fixture, ringRpc, native.holder, ringProgramId, native.history);
    await promisify(execFile)(fixture.switchCommand);
    for (const service of fixture.closedServices)
      await expect(
        fetch(loopback(service), { signal: AbortSignal.timeout(2_000) }),
      ).rejects.toThrow();

    const independentNetwork = await readJson<Endpoints>(fixture.independentNetworkFile);
    expect(independentNetwork.rpcUrl).toBe(rpcUrl);
    expect(independentNetwork.indexerUrl).not.toBe(indexerUrl);
    expect(independentNetwork.proverUrl).not.toBe(proverUrl);
    const originReads = { count: 0 };
    const independent = await measuredClient(
      fixture,
      {
        rpcUrl: independentNetwork.rpcUrl,
        indexerUrl: independentNetwork.indexerUrl,
        proverUrl: independentNetwork.proverUrl,
      },
      originReads,
    );
    if (native !== undefined)
      await exitRustIssuance(independent, ringProgramId, exitPayer, exitRecipient.address, native);
    const independentDeposits = await checkMeasuredHistory(
      independent,
      rustOwner,
      ringProgramId,
      rustDeposits,
    );
    expect(independentDeposits).toEqual(rpcDeposits);
    const zeroControl = freshWallet(independent, rustOwner);
    await scan(independent, zeroControl, ledger(zeroControl, ringProgramId));
    await expect(
      createRingWithdrawalSubmission({
        client: independent,
        ringProgramId,
        wallet: zeroControl.wallet,
        keys: ringKeys(zeroControl),
        feePayer: exitPayer.address,
        recipient: exitRecipient.address,
        asset: SOL_MINT,
        amount: rustSolAmount + 1n,
        anonymous: { signer: messageSignerSpendSigner(zeroControl.signer), reply: null },
      }),
    ).rejects.toMatchObject({
      code: "RING_BUILD_WITHDRAWAL",
      causeCode: "RING_UNFUNDED_PAST_EXPOSURE",
    });
    metric("independent measured recovery", {
      notes: independentDeposits.length,
      unspent: String(rustSolAmount),
      exposedIfSpent: "2432198",
    });
    const recovered = freshWallet(independent, owner);
    const document = ledger(recovered, ringProgramId);
    await scan(independent, recovered, document);
    for (const asset of tokens)
      expect(hold(recovered, ringProgramId, asset)).toBe(actuals.get(asset.mint) ?? 0n);
    expect(hold(recovered, ringProgramId, sol)).toBe(2n * solAmount);
    const solNotes = recovered.wallet
      .utxos()
      .filter(
        ({ spent, utxo, outputContext }) =>
          !spent &&
          utxo.ringProgramId === ringProgramId &&
          utxo.asset === SOL_MINT &&
          utxo.amount === solAmount &&
          outputContext.tree === tree,
      );
    expect(solNotes).toHaveLength(2);
    expect(
      new Set(solNotes.map(({ outputContext }) => Buffer.from(outputContext.hash).toString("hex")))
        .size,
    ).toBe(2);
    expect(
      new Set(solNotes.map(({ nullifier }) => Buffer.from(nullifier).toString("hex"))).size,
    ).toBe(2);
    expect(originReads.count).toBeGreaterThanOrEqual(successes.size);

    const marked = solNotes.find((entry) => entry.ringDataHash !== undefined);
    expect(marked?.ringDataHash).toEqual(MEASURED_HASH);
    expect(solNotes.filter((entry) => entry.ringDataHash === undefined)).toHaveLength(1);
    if (marked === undefined) throw new Error("missing measured SOL note");
    const ownerAddress = owner.keypair.shieldedAddress();
    const conventionalHash = marked.utxo.hash(
      ownerAddress.nullifierPublicKey,
      marked.outputContext.treeId,
    );
    const effectiveHash = marked.utxo.hash(
      ownerAddress.nullifierPublicKey,
      marked.outputContext.treeId,
      undefined,
      marked.ringDataHash,
    );
    expect(effectiveHash).toEqual(marked.outputContext.hash);
    expect(marked.utxo.nullifier(effectiveHash, owner.keypair.nullifierKey())).toEqual(
      marked.nullifier,
    );
    expect(conventionalHash).not.toEqual(marked.outputContext.hash);
    expect(marked.utxo.nullifier(conventionalHash, owner.keypair.nullifierKey())).not.toEqual(
      marked.nullifier,
    );

    const merge = await createRingMergeSubmission({
      client: independent,
      ringProgramId,
      wallet: recovered.wallet,
      keys: extended(
        recovered.keys,
        nullifierKeyMergeSealer({
          nullifierKey: owner.keypair.nullifierKey(),
          prover: independent,
        }),
      ),
      feePayer: exitPayer.address,
      maxInputs: 2,
    });
    const merged = await settle(merge, independent, [exitPayer]);
    const mergeChain = await finalized(independent, merged.signature);
    expect(mergeChain.meta.err).toBeNull();
    await scan(independent, recovered, document);
    const mergedNotes = recovered.wallet
      .utxos()
      .filter(
        ({ spent, utxo }) =>
          !spent &&
          utxo.ringProgramId === ringProgramId &&
          utxo.asset === SOL_MINT &&
          utxo.amount > 0n,
      );
    expect(mergedNotes).toHaveLength(1);
    expect(mergedNotes[0]?.utxo.amount).toBe(2n * solAmount);
    expect(mergedNotes[0]?.ringDataHash ?? ZERO_HASH).toEqual(ZERO_HASH);
    metric("independent mixed merge", {
      signature: merged.signature,
      slot: String(mergeChain.slot),
    });

    for (const { asset, actual } of successes.values()) {
      const tokenProgram = asset.tokenProgram;
      const recipient = exitRecipient.address;
      const [vault, exitAccount] =
        tokenProgram === undefined
          ? [SOL_INTERFACE, recipient]
          : await Promise.all([
              splInterfaceWithBump(asset.mint).then(([address]) => address),
              associatedTokenAddress(recipient, asset.mint, tokenProgram),
            ]);
      const amounts = asset.mint === metadata ? [750n, actual - 750n] : [actual];
      if (asset.mint === SOL_MINT) amounts.push(solAmount);
      for (const amount of amounts) {
        const left = hold(recovered, ringProgramId, asset);
        const beforeVault = await balance(independent, vault, asset);
        const beforeRecipient =
          (await account(independent, exitAccount)) === null
            ? 0n
            : await balance(independent, exitAccount, asset);
        const withdrawal = await createRingWithdrawalSubmission({
          client: independent,
          ringProgramId,
          wallet: recovered.wallet,
          keys: ringKeys(recovered),
          feePayer: exitPayer.address,
          recipient,
          amount,
          asset: asset.mint,
          ...(tokenProgram === undefined ? {} : { splTokenProgram: tokenProgram }),
          anonymous: {
            signer: messageSignerSpendSigner(recovered.signer),
            reply: null,
            ...(tokenProgram === undefined ? {} : { exitTokenOwner: recipient }),
          },
        });
        const confirmed = await settle(withdrawal, independent, [exitPayer]);
        const chain = await finalized(independent, confirmed.signature);
        expect(chain.meta.err).toBeNull();
        const publicReceived = (await balance(independent, exitAccount, asset)) - beforeRecipient;
        expect(beforeVault - (await balance(independent, vault, asset))).toBe(amount);
        expect(publicReceived).toBe(amount);
        const cold = freshWallet(independent, owner);
        await scan(independent, cold, ledger(cold, ringProgramId));
        expect(hold(cold, ringProgramId, asset)).toBe(left - amount);
        if (asset.mint === metadata && amount === 750n) {
          const change = cold.wallet
            .utxos()
            .filter(
              ({ spent, utxo }) =>
                !spent &&
                utxo.ringProgramId === ringProgramId &&
                utxo.asset === asset.mint &&
                utxo.amount > 0n,
            );
          expect(change).toHaveLength(1);
          expect(change[0]?.ringDataHash ?? ZERO_HASH).toEqual(ZERO_HASH);
        }
        await scan(independent, recovered, document);
        expect(hold(recovered, ringProgramId, asset)).toBe(left - amount);
        metric("independent exit", {
          asset: asset.name,
          signature: confirmed.signature,
          slot: String(chain.slot),
          amount: String(amount),
          publicReceived: String(publicReceived),
          remaining: String(left - amount),
        });
      }
    }
  }, 1_200_000);
});

describe.skipIf(process.env.RING_MEASURED_V5_TS_CONTEXT === undefined)(
  "historical format-5 measured recovery",
  () => {
    it("recovers a finalized format-5 note from independent providers", async () => {
      const fixture = await readJson<
        Fixture & {
          settlementSignature: string;
          mint?: string;
          amount?: string;
          tokenProgram?: string;
        }
      >(requiredEnv("RING_MEASURED_V5_TS_CONTEXT"));
      const client = await measuredClient(fixture, {
        rpcUrl: fixture.rpcUrl,
        indexerUrl: fixture.indexerUrl,
        proverUrl: fixture.proverUrl,
      });
      const signature = fixture.settlementSignature as Signature;
      const transaction = await finalized(client, signature);
      expect(transaction.meta.err).toBeNull();
      const { accountKeys, instructions } = transaction.transaction.message;
      expect(
        instructions.some(
          (instruction) =>
            accountKeys[instruction.programIdIndex] === address(fixture.ringProgram) &&
            getBase58Encoder().encode(instruction.data)[1] === 5,
        ),
      ).toBe(true);
      const mint = fixture.mint === undefined ? SOL_MINT : address(fixture.mint);
      const amount = fixture.amount === undefined ? 2_000_000n : BigInt(fixture.amount);
      if (mint !== SOL_MINT && fixture.tokenProgram === undefined)
        throw new Error("historical token fixture requires tokenProgram");
      const asset: Asset = {
        name: "historical asset",
        mint,
        ...(fixture.tokenProgram === undefined
          ? {}
          : { tokenProgram: address(fixture.tokenProgram) }),
      };
      const holder = await fixtureActor(client, fixture.rustOwnerFile);
      const recovered = await checkMeasuredHistory(client, holder, address(fixture.ringProgram), [
        {
          asset,
          amount,
          zeroKey: false,
          signature,
          slot: transaction.slot,
        },
      ]);
      const note = recovered[0];
      if (note === undefined) throw new Error("historical note was not recovered");
      metric("historical format-5 TypeScript recovery", {
        signature,
        slot: String(transaction.slot),
        amount: String(amount),
        commitment: Buffer.from(note.commitment).toString("hex"),
      });
    });
  },
);
