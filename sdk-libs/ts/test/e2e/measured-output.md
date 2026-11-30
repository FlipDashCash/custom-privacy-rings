# Measured Ring Deposit on Localnet

Run this opt-in test against a disposable ledger with transaction history and
Solana transaction v1 enabled. Each issued certificate uses the recipient’s next payment-request tag. The test funds execution accounts in the same
transaction as settlement. It checks finalized vault credit, the tree, and the
one-use SPP address reservation. It then opens the SPP events with the test auditor
key, verifies signed Ring RPC reads, merges ordinary and measured SOL notes,
and withdraws SOL, classic SPL and both fixture Token-2022 assets from a fresh
wallet using independently replayed providers. The TypeScript issuer leaves
SOL, classic SPL, metadata Token-2022 and zero-effective-fee Token-2022 notes
for a separate Rust holder to exit. With the native fixture enabled, the Rust
issuer leaves the same four asset profiles with a separate TypeScript holder,
and the test qualifies both signed Ring RPC reads and independent exits for
those deposits. Both clients recover the zero-key note as exposed if spent.
The positive-transfer-fee fixture mint is rejected by the measured SDK before
proof generation; stock SPP cannot credit its requested amount exactly.

## Build and start the fixture

1. Initialize the Git submodules, install npm dependencies, and build the
   `@heliuslabs/spr` workspace. Use the build and setup commands in the
   `_test-ts-live` recipe in the root `justfile` for the version-matched
   Custom Ring, stock SPP, registry, storage, Photon, Ring Indexer, CLIs, and
   prover. Serve the pinned SPP `transfer_confidential_1_2.key` for native address
   reservations.
2. Start a fresh Localnet with the generated protocol account snapshots and
   those program binaries, including canonical SPP tree 0 with address-slot
   capacity. Use Agave with transaction history enabled for
   testing v1 RPC submission and finalized reads. Use loopback endpoints for
   the validator, primary Photon, Ring Indexer, prover, Ring RPC and the
   test-only KMS in `tools/localnet-kms-start.sh`.
3. Use the recipe's CLI initialization with `mode = "anonymous-measured"` in
   `ring.toml` and an empty policy. On this ledger the Ring must be active,
   its records registry pristine, and its enrollment writer funded. Enable
   enrollments for the fixture Ring. Use single-Ring custody and start Ring
   RPC with `--reader-grants database` so signed grants leave the on-chain
   records registry pristine. Provision the manifest with the `relay`
   profile of `tools/localnet-custody.sh` to generate `grant_rows`, and set
   `fee_payer` to `null` before starting the service. The clients pay
   network fees with validator-funded keys.
4. Create a new validator-funded payer, a separate disposable Rust holder
   keypair, and the test mints below. Use a
   dedicated Solana config file with the same RPC URL and the new payer
   keypair before running the commands.

```sh
# SOLANA_CONFIG is the path to the dedicated Localnet Solana config file.
classic=TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA
token22=TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb
legacy_token() { spl-token --config "$SOLANA_CONFIG" --program-id "$classic" "$@"; }
token_2022() { spl-token --config "$SOLANA_CONFIG" --program-id "$token22" "$@"; }

# Copy the returned addresses into the variables used by the later commands.
legacy_token create-token --decimals 0
token_2022 create-token --decimals 0 --enable-metadata
token_2022 create-token --decimals 0 --transfer-fee-basis-points 250 --transfer-fee-maximum-fee 100
token_2022 create-token --decimals 0 --transfer-fee-basis-points 0 --transfer-fee-maximum-fee 100
token_2022 initialize-metadata "$METADATA_MINT" "Measured fixture" MEASURED https://example.invalid/metadata
legacy_token create-account "$CLASSIC_MINT"
legacy_token mint "$CLASSIC_MINT" 100000
for mint in "$METADATA_MINT" "$FEE_MINT" "$ZERO_FEE_MINT"; do
  token_2022 create-account "$mint"
  token_2022 mint "$mint" 100000
done

jq -n --arg classic "$CLASSIC_MINT" --arg metadata "$METADATA_MINT" \
  --arg fee "$FEE_MINT" --arg zeroFee "$ZERO_FEE_MINT" \
  '{classic:$classic,metadata:$metadata,fee:$fee,zeroFee:$zeroFee}' > assets.json
```

## Configure and run the test

Set `RING_MEASURED_CONTEXT` to the absolute path of a local JSON fixture.
Keep the fixture and all local key files outside the source tree.

| JSON field                                                  | Value                                                                                                                 |
| ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `rpcUrl`, `indexerUrl`, `proverUrl`, `ringRpcUrl`, `kmsUrl` | Primary HTTP loopback origins                                                                                         |
| `genesisHash`, `tree`, `ringProgram`                        | The fresh validator's genesis hash, snapshot tree and active Ring program                                             |
| `payerFile`, `assetFile`, `custodyFile`                     | Absolute paths to the validator-funded payer JSON keypair, `assets.json`, and the local KMS Ring RPC custody manifest |
| `rustOwnerFile`                                             | Absolute path to a fresh, disposable Solana JSON keypair for the independent Rust holder                              |
| `exitPayerFile`                                             | Optional separate test payer keypair used by the Rust recovery test                                                   |
| `nativeToTsOwnerFile`, `nativeIssuanceEvidenceFile`         | Optional paired inputs for Rust-to-TypeScript coverage, pointing to the enrolled holder and native issue receipt      |
| `closedServices`                                            | Primary Photon, Ring Indexer, prover, Ring RPC and test KMS origins that the switch will stop                         |
| `switchCommand`                                             | Absolute path to an executable that switches to independent providers                                                 |
| `independentNetworkFile`                                    | Absolute path where the switch writes the independent RPC, indexer and prover origins                                 |

Have the switch command stop the fixture's primary services by their process
IDs and leave the validator running with its ledger. Start stock Photon and
Ring Indexer on different ports, with fresh databases and `--start-slot`
set to the first available block on the fixture ledger. Point the indexer
at the new Photon endpoint. Start a fresh prover pointed at the new indexer,
with the same public proving keys. Wait for the services to be ready and
Photon to catch up to the finalized slot at the switch. Write a JSON
object with `rpcUrl`, `indexerUrl` and `proverUrl` and return. The project
recipes provide the primary launch arguments. Use `/readiness`,
`/ready` and `/health` for Photon, the indexer and the prover respectively.

To enable the native matrix, create two original-holder test keypairs. Enroll
each with `zolana-ring --config "$RING_CONFIG" key register` from a separate
CLI directory containing its `keys/sender-keypair.json`. Keep the CLI
configuration and private fixture files outside the source tree.

Create one JSON file per holder using the
[`Fixture` and `Network` types in the Rust live test](../../../client/tests/measured_issuance_live.rs#L68).
The JSON fields include the three primary endpoints, genesis hash, Ring program,
tree, closed service origins, asset and keypair file paths, independent network
file, and two public evidence output file paths. Set `mixedSol` to `false`
for the owner whose funds TypeScript will exit, and to `true` for the owner
whose funds Rust will consolidate and exit.

Run issuance once per owner with its own fixture path. Set the TypeScript
`nativeToTsOwnerFile` and `nativeIssuanceEvidenceFile` to the first fixture's
`ownerFile` and `issueEvidenceFile`.

```sh
RING_MEASURED_RUST_CONTEXT=/absolute/path/to/native-owner-context.json \
  cargo +1.98.1 test --locked -p zolana-ring-client --all-features \
  --test measured_issuance_live native_issue -- --ignored --exact --nocapture
```

Enroll the separate native-only holder through the Ring's configured enrollment
writer before switching providers; issuance alone does not enroll a spend key.
The TypeScript harness enrolls its Rust recipient before its blackout switch.

Run the TypeScript test from the repository root with the Localnet KMS endpoint
and the operator manifest's policy signer reference. The reference contains the
public address and local KMS key identifier. Wait for the provider switch and
the TypeScript exits to finish before running the Rust exits against the
same vaults.

```sh
export RING_MEASURED_CONTEXT=/absolute/path/to/context.json
export RING_RPC_LOCALNET_KMS=127.0.0.1:PORT
export RING_AUTHORITY_SIGNER="$(jq -cer .policy /absolute/path/to/operator.json)"
(cd sdk-libs/ts && npx vitest run test/e2e/ring-measured-output.live.test.ts)

cargo +1.98.1 test --locked -p zolana-ring-client --all-features \
  --test measured_issuance_live recover_typescript_issuance -- --ignored --exact --nocapture

RING_MEASURED_RUST_CONTEXT=/absolute/path/to/native-only-context.json \
  cargo +1.98.1 test --locked -p zolana-ring-client --all-features \
  --test measured_issuance_live native_recover_and_exit -- --ignored --exact --nocapture
```

For the CLI check, use the same Rust holder as `keys/sender-keypair.json` in a
fresh CLI directory. Configure `ring.toml` with the independent endpoints and
run `zolana-ring --config "$RING_CONFIG" balance` for SOL and
`zolana-ring --config "$RING_CONFIG" balance --mint "$CLASSIC_MINT"` for SPL.
Do this before the Rust SDK test and repeat from an empty CLI directory afterward.
The spendable balances start at 4,100,000 lamports, 2,300 classic SPL units,
2,600 metadata Token-2022 units and 2,900 zero-effective-fee Token-2022 units.
All end at zero. The exposed SOL balance is 2,432,198 lamports.

The test reports finalized settlement and withdrawal signatures, exact amounts
in atomic units, signed sizes, compute units and fees. Stop the fixture's
remaining processes after the run.

## Historical format-5 recovery

The four qualified historical profiles are SOL, classic SPL, Token-2022 metadata
and Token-2022 with zero effective transfer fee. Reproduce them with a pinned
pre-format-6 issuer, a disposable ledger and the current Rust and TypeScript
readers. Do not change an event's format byte or issue a new format-5 note from
the current SDK.

1. From the current SDK checkout, make an isolated historical worktree at
   `1b11629b15c1a5fb088cfb0f6779ebb0dbacba5c`. Apply the tracked,
   generic [issuer fixture patch](historical-v5-issuer.patch) to that worktree.
   It selects the four supported profiles, directs their notes to the
   independent Rust holder and confirms the holder's enrollment before
   issuance. No private source overlay or application code is needed.

   ```sh
   CURRENT=$(pwd)
   V5_CHECKOUT=/absolute/path/outside/the/source/tree/v5-issuer
   git worktree add --detach "$V5_CHECKOUT" 1b11629b15c1a5fb088cfb0f6779ebb0dbacba5c
   git -C "$V5_CHECKOUT" submodule update --init --recursive
   git -C "$V5_CHECKOUT" apply "$CURRENT/sdk-libs/ts/test/e2e/historical-v5-issuer.patch"
   ```

2. Build the historical Ring program from that worktree with the pinned SBF
   tools and locked dependencies. Its qualified SHA-256 was
   `8ad186058a3235450c731022f2aa6a2addba842b528b2096e153138589258003`;
   investigate any different binary before comparing results. Use this old
   binary, stock SPP and the version-matched services on a fresh Localnet.
   Follow the setup above, including the four test mints, canonical transaction
   history, enrollment writer and funded disposable keys. Keep keys and runtime
   context files outside both source trees. Read the fresh runtime's actual
   genesis hash, Ring program ID and tree into the issuer context after startup;
   a newly deployed test Ring need not reuse a previous lane's program ID.

   ```sh
   CARGO_TARGET_DIR=/absolute/path/to/v5-build cargo-build-sbf \
     --manifest-path "$V5_CHECKOUT/programs/custom-ring/Cargo.toml" \
     --tools-version v1.54 --sbf-out-dir /absolute/path/to/v5-artifacts \
     -- --locked --features bpf-entrypoint
   sha256sum /absolute/path/to/v5-artifacts/custom_ring.so
   ```

3. Set the historical checkout's `RING_MEASURED_CONTEXT` to the ordinary
   issuer JSON described above. Run its single opt-in test with
   `RING_V5_CAPTURE_PROFILE=all`. Record the four `settlement` metrics with
   their finalized signatures, mint addresses and amounts. The expected amount
   is 2,000,000 lamports for SOL and 2,000 atomic units for each token.

   ```sh
   (cd "$V5_CHECKOUT/sdk-libs/ts" && npm ci --ignore-scripts && \
     RING_RPC_LOCALNET_KMS=127.0.0.1:PORT \
     RING_AUTHORITY_SIGNER="$(jq -cer .policy /absolute/path/to/operator.json)" \
     RING_V5_CAPTURE_PROFILE=all \
     RING_MEASURED_CONTEXT=/absolute/path/to/issuer-context.json \
     npx vitest run test/e2e/ring-measured-output.live.test.ts \
       -t 'settles genuine proofs')
   ```

4. Stop the original Photon, indexer, prover and Ring RPC providers. Leave the
   validator and its finalized ledger running. Start fresh compatible Photon,
   indexer and prover instances with new databases and replay the canonical
   history as described above. Check the four issuance signatures with
   finalized `getTransaction` reads. Set `maxSupportedTransactionVersion` to
   `1`; the historical Ring instruction must contain format byte `5`.

5. For each asset, create a TypeScript reader context with the ordinary
   `Fixture` fields and add `settlementSignature`, `mint`, `amount` and
   `tokenProgram`. Omit `mint` and `tokenProgram` for SOL; the default amount is
   2,000,000. Use the actual classic or Token-2022 program ID for tokens. Point
   `rpcUrl`, `indexerUrl` and `proverUrl` to the independent providers and
   `rustOwnerFile` to the originally enrolled holder. Run the current
   TypeScript test for all four contexts **before** spending any note. The test
   verifies the finalized format byte and recovered commitment.

   ```sh
   (cd "$CURRENT/sdk-libs/ts" && \
     RING_MEASURED_V5_TS_CONTEXT=/absolute/path/to/asset-ts-context.json \
     npx vitest run test/e2e/ring-measured-output.live.test.ts \
       -t 'historical format-5 measured recovery')
   ```

6. For each asset, create a Rust reader context with `genesisHash`,
   `ringProgram`, `tree`, `rpcUrl`, `indexerUrl`, `proverUrl`, `ownerFile`,
   `payerFile`, `settlementSignature`, `evidenceFile`, `mint`, `amount` and
   `tokenProgram`. Use the same original holder and independent providers.
   Omit the last three asset fields for the 2,000,000-lamport SOL default.
   The Rust test verifies the finalized format byte, recovers the note and
   fully withdraws it. Use one context per asset and retain each public
   receipt. This is an opt-in Localnet test; ordinary suite runs skip it.

   ```sh
   RING_MEASURED_V5_CONTEXT=/absolute/path/to/asset-rust-context.json \
     cargo +1.98.1 test --locked -p zolana-ring-client --all-features \
       --test measured_issuance_live historical_v5_live_recover_and_exit \
       -- --ignored --exact --nocapture
   ```
