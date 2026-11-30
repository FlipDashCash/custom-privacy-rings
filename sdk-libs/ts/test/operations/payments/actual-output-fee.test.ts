import { getMintEncoder, extension } from "@solana-program/token-2022";
import { describe, expect, it } from "vitest";
import type { Address } from "@solana/kit";
import { SPL_TOKEN_2022_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID } from "@heliuslabs/spr/interface";
import { assertMeasuredMintSupported } from "../../../src/operations/payments/actual-output.js";
import { randomAddress } from "../../helpers/ring-pipeline.js";

const mint = randomAddress();
const authority = randomAddress();

function encodedMint(olderBasisPoints: number, newerBasisPoints = olderBasisPoints): Uint8Array {
  return Uint8Array.from(
    getMintEncoder().encode({
      mintAuthority: null,
      supply: 10_000n,
      decimals: 0,
      isInitialized: true,
      freezeAuthority: null,
      extensions: [
        extension("TransferFeeConfig", {
          transferFeeConfigAuthority: authority,
          withdrawWithheldAuthority: authority,
          withheldAmount: 0n,
          olderTransferFee: {
            epoch: 0n,
            maximumFee: 100n,
            transferFeeBasisPoints: olderBasisPoints,
          },
          newerTransferFee: {
            epoch: 2n,
            maximumFee: 100n,
            transferFeeBasisPoints: newerBasisPoints,
          },
        }),
      ],
    }),
  );
}

function client(owner: Address, data: Uint8Array) {
  return { getAccount: async () => ({ owner, data, lamports: 1n }) };
}

describe("measured Token-2022 mint preflight", () => {
  it("accepts a fee extension whose older and newer schedules are zero", async () => {
    await expect(
      assertMeasuredMintSupported(client(SPL_TOKEN_2022_PROGRAM_ID, encodedMint(0)), mint),
    ).resolves.toBeUndefined();
  });

  it.each([
    [250, 250],
    [0, 250],
  ])("rejects positive fee schedules before proving (%i, %i)", async (older, newer) => {
    await expect(
      assertMeasuredMintSupported(
        client(SPL_TOKEN_2022_PROGRAM_ID, encodedMint(older, newer)),
        mint,
      ),
    ).rejects.toMatchObject({
      code: "RING_MEASURED_TRANSFER_FEE_UNSUPPORTED",
      details: {
        reason: "positive Token-2022 transfer fees cannot settle into the stock SPP vault",
      },
    });
  });

  it("accepts a Token-2022 metadata mint without a fee extension", async () => {
    const data = Uint8Array.from(
      getMintEncoder().encode({
        mintAuthority: null,
        supply: 10_000n,
        decimals: 0,
        isInitialized: true,
        freezeAuthority: null,
        extensions: [
          extension("MetadataPointer", { authority, metadataAddress: mint }),
          extension("TokenMetadata", {
            updateAuthority: authority,
            mint,
            name: "Measured fixture",
            symbol: "MEASURED",
            uri: "https://example.invalid/metadata",
            additionalMetadata: new Map(),
          }),
        ],
      }),
    );
    await expect(
      assertMeasuredMintSupported(client(SPL_TOKEN_2022_PROGRAM_ID, data), mint),
    ).resolves.toBeUndefined();
  });

  it("fails closed on invalid Token-2022 mint data", async () => {
    await expect(
      assertMeasuredMintSupported(client(SPL_TOKEN_2022_PROGRAM_ID, new Uint8Array([1, 2])), mint),
    ).rejects.toMatchObject({ code: "RING_BUILD_DEPOSIT" });
  });

  it("keeps classic SPL mint handling on the existing path", async () => {
    await expect(
      assertMeasuredMintSupported(client(SPL_TOKEN_PROGRAM_ID, new Uint8Array([1, 2])), mint),
    ).resolves.toBeUndefined();
  });
});
