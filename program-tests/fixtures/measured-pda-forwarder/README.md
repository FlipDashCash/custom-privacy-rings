# Generic measured PDA forwarder

This small test program proves only that a program-derived authority can sign a format-6 `SettleActualOutput` CPI while a distinct sponsor signs and pays for the reservation. It has no venue calls, custody policy, order authorization or production interface. Its caller must fund the ephemeral source in the same transaction. The opt-in Rust tests `measured_pda_cpi_issue_sol` and `measured_pda_cpi_issue_tokens` exercise it on isolated Localnet with genuine proofs.

Build from a fresh checkout with `cargo build-sbf --manifest-path program-tests/fixtures/measured-pda-forwarder/Cargo.toml`. The program has no generated source file or application-specific dependency. Configure `RING_MEASURED_PDA_CONTEXT` for the opt-in tests with `appProgram` set to the deployed forwarder; see the fixture shape in `sdk-libs/client/tests/measured_issuance_live.rs`.
