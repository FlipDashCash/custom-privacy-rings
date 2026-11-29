# Native Rust measured deposits

## Qualification status

This is an **uncompiled implementation candidate**, not a qualified release.
The authoring environment did not contain Cargo, rustc, a Solana validator,
proving keys, or a connection to llmtest. No Rust test, proof generation,
Localnet settlement, or live cross-language recovery was executed for this
candidate. Earlier recovery/TypeScript results do not validate these additions.

The protocol is unchanged at `45e6aa24857ea50e81faa451ef1451e762e83115`.
This candidate extends SDK head `35ccba7e6283f2d655844f866397dadaf34f59e4`.
Do not submit it upstream as complete until the qualification below passes.

## API and responsibilities

`prepare_actual_output_descriptor(&RingClient, ActualOutputDescriptorParams)`
uses the existing native anonymous public-owner transfer machinery to seal a
synthetic amount-one deposit. Its private, dummy-only entry point generates
only the Ring proof. It never uses this certificate as a normal transfer and
never exports a funded spend's private transaction blinding.

It then prepares a stock confidential SPP proof for one native address input
and two compact dummy output witnesses. No output is published by that
reservation. The fixed Ring PDA, owner commitment and canonical address tree
select the same reservation as the TypeScript SDK and on-chain handler.

`build_settle_actual_output_instruction(ActualOutputSettlementParams)` returns
an unsigned `Instruction`. It uses `ActualOutputIxData` and its existing
wincode schema rather than creating another protocol format. The certificate
is canonical stock framing in the descriptor; only the required zero proof
slot is omitted in transport. The protocol parser must reconstruct exactly
the supplied stock certificate.

The source authority and reservation payer remain separate. Preparation moves
no funds. The application must approve the entire transaction, isolate the
execution source, enforce its sponsorship limits, simulate and submit it.
The native preparation APIs do not invoke TypeScript or a Node subprocess.

Recovery uses the already implemented Rust or TypeScript finalized-origin
reader. The marker, effective amount, note commitment and spend nullifier
are not changed by this preparation code. A Ring must be active, unpaused,
measured-enabled, audit-only and compatible with the existing records and
co-signer restrictions.

## Hermetic tests and cross-language transport

From the repository root with the pinned submodule and toolchains installed:

```sh
cargo fmt --all -- --check
cargo check --locked -p custom-ring-sdk --all-targets --features solana-rpc
cargo clippy --locked -p custom-ring-sdk --all-targets --features solana-rpc -- -D warnings
cargo test --locked -p custom-ring-sdk --lib actual_output::tests -- --nocapture
```

The two Rust vector exchange tests are explicitly ignored in ordinary runs
and require output/input paths when invoked with `--ignored`. The TypeScript counterpart reports a skip
when no Rust vector is supplied. Run them explicitly for qualification:

```sh
mkdir -p /tmp/measured-rust-qualification
export RING_MEASURED_RUST_WIRE_VECTOR=/tmp/measured-rust-qualification/rust-wire.json
export RING_MEASURED_TS_WIRE_VECTOR=/tmp/measured-rust-qualification/ts-wire.json
cargo test --locked -p custom-ring-sdk --lib export_transport_vector_when_requested -- --ignored --nocapture
(cd sdk-libs/ts && npm exec -- vitest run test/operations/payments/measured-rust-wire.test.ts)
cargo test --locked -p custom-ring-sdk --lib import_typescript_transport_vector_when_requested -- --ignored --nocapture
```

These vectors deliberately contain non-executable proofs. Passing them proves
transport agreement, not proof correctness, security or live interoperability.

## Rust-only Localnet scenario

`tests/measured_issuance_live.rs` is an opt-in native SOL and classic SPL
scenario. It uses genuine proving requests and sends transactions only to an
explicitly pinned loopback ledger. It checks source balances are unchanged by
preparation, exact settlement credit, cold recovery, commitments/nullifiers,
partial withdrawal with conventional change, and final zero spendable balance.

Provision a disposable Agave fixture with the existing Rust operator tooling:
stock SPP, canonical tree 0 with capacity/funding, stock indexer/provers and
pinned keys, a new measured-enabled Ring, a fresh enrolled owner, and a
separate funded sponsor. Register a classic SPL interface and fund the
sponsor's token account. No TypeScript issuer is required by this test.

Pass a JSON file via `RING_MEASURED_RUST_CONTEXT`:

```json
{
  "genesisHash": "EXACT_DISPOSABLE_LOCALNET_GENESIS",
  "ringProgram": "DEPLOYED_MEASURED_ENABLED_RING",
  "rpcUrl": "http://127.0.0.1:8899",
  "indexerUrl": "http://127.0.0.1:8784",
  "proverUrl": "http://127.0.0.1:3001",
  "ownerFile": "/secure/localnet/enrolled-owner.json",
  "payerFile": "/secure/localnet/sponsor.json",
  "evidenceFile": "/tmp/measured-rust-qualification/native.json",
  "spl": {
    "mint": "REGISTERED_CLASSIC_SPL_MINT",
    "payerTokenAccount": "FUNDED_SPONSOR_TOKEN_ACCOUNT",
    "decimals": 6
  }
}
```

```sh
cargo test --locked -p custom-ring-sdk --features solana-rpc \
  --test measured_issuance_live -- --ignored --nocapture
```

The test writes `native.sol.json` and `native.spl.json` only after the relevant
native lifecycle finishes successfully. It does not emit a successful receipt
on a failed run. Do not publish fixture key files.

## Required acceptance evidence still outstanding

Run the full affected suites, not just the new tests. Preserve final commit
hashes, source/binary hashes, finalized signatures, genesis and exact errors.
Run live Rust issuance followed by TypeScript recovery and withdrawal, and
TypeScript issuance followed by Rust recovery and withdrawal, with fresh
wallets and genuine proofs. The transport test alone is insufficient.

The new Rust-only lifecycle test does not stop primary services. Complete the
blackout variant using independent providers and the original keys, retaining
issued notes until the other client has recovered them. Reuse the established
blackout harness rather than adding a production dependency. Qualify replay,
minimum rollback and supported Token-2022 issuance as well.

No new performance or successful live execution result is claimed here.
