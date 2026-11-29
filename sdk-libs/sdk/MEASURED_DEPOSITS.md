# Native Rust measured deposits

`prepare_actual_output_descriptor(&RingClient, ActualOutputDescriptorParams)`
prepares an amount-one certificate using the anonymous public-owner deposit
pipeline. Its internal entry point checks that all inputs are dummies before
asking for the Ring proof or including the synthetic blinding.

The SPP client prepares a separate proof for one native address input and two
compact dummy output witnesses. The fixed Ring PDA, recipient owner
commitment and canonical address tree identify the reservation. The SDK
builds the deposit with the same reservation statement as TypeScript.

`build_settle_actual_output_instruction(ActualOutputSettlementParams)` builds
an unsigned instruction with the existing `ActualOutputIxData` codec. The Ring
reconstructs the canonical certificate by restoring the omitted zero SPP
proof slot.

Preparation binds the funding source, its authority and the reservation
payer. The application approves and submits the whole transaction. Use a
dedicated funding source and a positive minimum to measure an earlier
instruction's proceeds in the same transaction.

An active measured-enabled Ring admits the settlement under its audit-only
records and co-signer restrictions. Rust and TypeScript both read the
settled amount and note marker from the finalized SPP deposit. In Rust,
`AnonymousSync::with_measured_origin` and `RingWalletSync::with_measured_origin`
select the finalized origin reader for independent recovery.

## Hermetic tests and cross-language transport

From the repository root with the pinned submodule and toolchains installed:

```sh
cargo fmt --all -- --check
cargo check --locked -p custom-ring-sdk --all-targets --features solana-rpc
cargo clippy --locked -p custom-ring-sdk --all-targets --features solana-rpc -- -D warnings
cargo test --locked -p custom-ring-sdk --lib actual_output::tests -- --nocapture
```

The two Rust vector exchange tests are explicitly ignored in ordinary runs
and require output/input paths when invoked with `--ignored`. The TypeScript
case runs when a Rust vector is supplied.

```sh
wire_dir="$(mktemp -d)"
export RING_MEASURED_RUST_WIRE_VECTOR="$wire_dir/rust-wire.json"
export RING_MEASURED_TS_WIRE_VECTOR="$wire_dir/ts-wire.json"
cargo test --locked -p custom-ring-sdk --lib export_transport_vector_when_requested -- --ignored --nocapture
(cd sdk-libs/ts && npm exec -- vitest run test/operations/payments/measured-rust-wire.test.ts)
cargo test --locked -p custom-ring-sdk --lib import_typescript_transport_vector_when_requested -- --ignored --nocapture
```

The vectors compare serialized data and account privileges in both directions.
The Localnet fixture exercises interoperability with genuine proofs.

## Rust-only Localnet scenario

Use the Agave fixture and mint setup in the [Localnet guide](../ts/test/e2e/measured-output.md).
The stock CLIs can provision the entire Rust lane. Enroll a disposable original
holder, fund a separate reservation payer, and provide a distinct exit payer.
Use new wallet state and an isolated validator with finalized transaction history.

Set `RING_MEASURED_RUST_CONTEXT` to the absolute path of a local JSON file.
It uses `genesisHash`, `ringProgram`, `tree`, `rpcUrl`, `indexerUrl`,
`proverUrl`, `payerFile`, `assetFile`, `closedServices` and
`independentNetworkFile` from the Localnet guide. Add `ownerFile`,
`exitPayerFile`, `issueEvidenceFile` and `exitEvidenceFile` as absolute
paths. Set `mixedSol: true` for a Rust-only lifecycle with conventional
change and mixed-domain consolidation. Set `mixedSol: false` for the
separate holder whose measured notes TypeScript will recover.

```sh
cargo test --locked -p custom-ring-sdk --features solana-rpc \
  --test measured_issuance_live native_issue -- --ignored --exact --nocapture

# Stop the primary fixture services and run its independent provider switch.

cargo test --locked -p custom-ring-sdk --features solana-rpc \
  --test measured_issuance_live native_recover_and_exit -- --ignored --exact --nocapture
```

The issuer covers SOL, classic SPL, Token-2022 with metadata, and Token-2022
with zero effective transfer fees. It records finalized settlements and
checks that below-minimum and replay attempts leave the associated state
unchanged. The exit test opens the same commitments from independent
history and checks the vault debit, public credit, and remaining protected
balance after each finalized spend. Run the TypeScript and cross-language
paths in the [Localnet guide](../ts/test/e2e/measured-output.md) with separate
holders. Keep test keypairs and operator manifests outside the source tree.
