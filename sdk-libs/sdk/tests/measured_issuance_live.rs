//! Opt-in Rust-only issuance, recovery and two partial exits on a disposable Localnet.
//! The fixture is provisioned with the stock Rust CLI, not a TypeScript issuer.
#![cfg(feature = "solana-rpc")]

use std::{env, error::Error, fs, path::PathBuf, thread, time::{Duration, Instant}};

use custom_ring_interface::actual_output::MEASURED_NOTE_RING_DATA_HASH;
use custom_ring_sdk::{
    build_settle_actual_output_instruction, prepare_actual_output_descriptor,
    ActualOutputDescriptorParams, ActualOutputSettlementParams, CustomRing,
    CustomRingTransfer, CustomRingTransferInput, DepositAsset, DepositSplAccounts, RingClient, RingSubmission,
    SettledSubmission,
};
use serde::Deserialize;
use solana_address::Address;
use solana_commitment_config::CommitmentConfig;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signature::Signature;
use solana_signer::Signer;
use spr_api::BlockingRuntime;
use spr_client::{
    compile_message, fetch_spl_asset_registrations, sign_transaction, AsyncProverClient,
    AsyncSprClient, Blocking, ComputeBudgetConfig, IndexerRpcConfig, Rpc, SolanaRpc, SprIndexer,
};
use spr_interface::{pda, SOL_INTERFACE, SPL_TOKEN_PROGRAM_ID};
use spr_keypair::{ShieldedKeypair, SigningKey};
use spr_program::instruction::{
    CreateAssociatedTokenAccount, TransactInterfaceTransferAccounts, TransactSolTransferAccounts,
    TransactSplWithdrawalAccounts,
};
use spr_transaction::{instructions::transact::ConfidentialTransaction, SOL_MINT};
use zeroize::Zeroizing;
use zolana_ring_client::{AnonymousSync, AnonymousWallet, ViewingHistory};
use zolana_ring_keys::{ListSaltHolder, RingAddress, RotatingRingKeys};
use zolana_ring_policy::Member;
use zolana_ring_transaction::RingAssets;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    genesis_hash: String,
    ring_program: String,
    rpc_url: String,
    indexer_url: String,
    prover_url: String,
    owner_file: PathBuf,
    payer_file: PathBuf,
    evidence_file: PathBuf,
    spl: SplFixture,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SplFixture {
    mint: String,
    payer_token_account: String,
    decimals: u8,
}

fn loopback(url: &str) -> Result<String> {
    let parsed: http::Uri = url.parse()?;
    assert_eq!(parsed.scheme_str(), Some("http"));
    assert_eq!(parsed.host(), Some("127.0.0.1"));
    assert!(parsed.port_u16().is_some());
    assert!(matches!(parsed.path(), "" | "/") && parsed.query().is_none());
    Ok(url.to_owned())
}

fn keypair(path: &PathBuf) -> Result<ShieldedKeypair> {
    let source = Zeroizing::new(fs::read(path)?);
    let bytes = Zeroizing::new(serde_json::from_slice::<Vec<u8>>(&source)?);
    assert_eq!(bytes.len(), 64);
    let seed = Zeroizing::new(<[u8; 32]>::try_from(&bytes[..32])?);
    let keys = ShieldedKeypair::from_keypair(SigningKey::from_ed25519_bytes(&seed))?;
    assert_eq!(keys.pubkey().as_array(), &bytes[32..]);
    Ok(keys)
}

fn finalized(rpc: &SolanaRpc, signature: &Signature) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Some(status) = rpc.client().get_signature_status_with_commitment(
            signature, CommitmentConfig::finalized(),
        )? {
            status?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("transaction {signature} did not finalize").into())
}

#[test]
#[ignore = "requires RING_MEASURED_RUST_CONTEXT and stock Localnet services/proving keys"]
fn native_issuance_recovery_and_partial_withdrawals() -> Result<()> {
    // Run serially: each scenario requires the same test wallet to start and end empty.
    native_lifecycle(false)?;
    native_lifecycle(true)
}

fn native_lifecycle(spl: bool) -> Result<()> {
    let fixture: Fixture = serde_json::from_slice(&fs::read(env::var("RING_MEASURED_RUST_CONTEXT")?)?)?;
    let rpc = SolanaRpc::with_client(RpcClient::new_with_commitment(
        loopback(&fixture.rpc_url)?, CommitmentConfig::finalized(),
    ));
    let genesis = rpc.client().get_genesis_hash()?.to_string();
    assert_eq!(genesis, fixture.genesis_hash);
    assert_ne!(genesis, "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d");
    assert!(!genesis.starts_with("EtWTRAB"));
    assert!(!genesis.starts_with("4uhcVJyU"));
    let ring = CustomRing::new(fixture.ring_program.parse()?);
    let holder = keypair(&fixture.owner_file)?;
    let payer = keypair(&fixture.payer_file)?;
    let execution = ShieldedKeypair::new_ed25519()?;
    assert_ne!(holder.pubkey(), payer.pubkey());
    assert_ne!(holder.pubkey(), execution.pubkey());
    let keys = RotatingRingKeys::new(&holder)?;
    let assets = RingAssets::new(fetch_spl_asset_registrations(&rpc, None)?)?;
    let prover = loopback(&fixture.prover_url)?;
    let chain = AsyncSprClient::new(
        Blocking::new(rpc),
        Blocking::new(SprIndexer::new(&loopback(&fixture.indexer_url)?)),
        AsyncProverClient::new(prover.clone()),
    );
    let client = RingClient::new(chain, AsyncProverClient::new(prover));
    let runtime = BlockingRuntime::new();
    let chain = client.zolana();
    let rpc = chain.rpc().inner();
    let scan = || -> Result<AnonymousWallet> {
        let history = ViewingHistory::new(keys.identity_viewing_pubkey(), 0)
            .with_ring(ring.program_id(), None);
        let mut wallet = AnonymousWallet::new(history);
        runtime.block_on(async {
            let scanned = AnonymousSync::new(&keys, &assets)
                .with_indexer_config(IndexerRpcConfig::at_slot(rpc.get_slot()?))
                .with_measured_origin(chain.rpc())
                .fetch_wallet(chain.indexer(), &wallet).await?;
            wallet.absorb(scanned)?;
            wallet.require_complete()?;
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(wallet)
    };
    // Refuse a fixture with pre-existing spendable funds. This test spends only its own deposit.
    assert!(scan()?.funding_notes().all(|note| note.utxo.amount == 0));
    let recipient = RingAddress {
        recipient: holder.shielded_address()?,
        ring_program_id: ring.program_id(),
        list_salt: holder.list_salt(&ring.program_id())?,
    };
    let amount = if spl { 2_300 } else { 2_000_000 };
    let mint = if spl { fixture.spl.mint.parse()? } else { SOL_MINT };
    let token_program = Address::new_from_array(SPL_TOKEN_PROGRAM_ID);
    let source = CreateAssociatedTokenAccount {
        payer: payer.pubkey(), owner: execution.pubkey(), mint, token_program,
    };
    let asset = if spl {
        DepositAsset::Spl(DepositSplAccounts {
            mint, user_token: source.address(), token_program,
        })
    } else { DepositAsset::Sol };
    let vault = if spl { pda::spl_interface(&mint) } else { Address::new_from_array(SOL_INTERFACE) };
    let source_address = if spl { source.address() } else { execution.pubkey() };
    let balance = |account: Address| -> Result<u64> {
        if spl { Ok(rpc.client().get_token_account_balance(&account)?.amount.parse()?) }
        else { Ok(rpc.get_balance(account)?) }
    };
    let tree = pda::tree(0);
    // Fund the isolated source; descriptor preparation must never move this balance.
    let (blockhash, _) = rpc.client().get_latest_blockhash_with_commitment(CommitmentConfig::finalized())?;
    let funding = if spl {
        vec![source.instruction(), spl_token_2022_interface::instruction::transfer_checked(
            &token_program, &fixture.spl.payer_token_account.parse()?, &mint, &source.address(),
            &payer.pubkey(), &[], amount, fixture.spl.decimals,
        )?]
    } else {
        vec![solana_system_interface::instruction::transfer(&payer.pubkey(), &execution.pubkey(), amount)]
    };
    let message = compile_message(&payer.pubkey(), &funding, blockhash, ComputeBudgetConfig::new(300_000))?;
    let funding_signature = rpc.process_transaction(sign_transaction(message, &[&payer])?)?;
    finalized(rpc, &funding_signature)?;
    let before = balance(source_address)?;
    let descriptor = runtime.block_on(prepare_actual_output_descriptor(
        &client,
        ActualOutputDescriptorParams {
            ring, recipient: &recipient, output_tree: tree, asset,
            authority: execution.pubkey(), reservation_payer: payer.pubkey(),
        },
    ))?;
    assert_eq!(balance(source_address)?, before);
    let instruction = build_settle_actual_output_instruction(ActualOutputSettlementParams {
        descriptor: &descriptor, authority: execution.pubkey(), reservation_payer: payer.pubkey(),
        asset, minimum_output: amount, keep_lamports: 0,
    })?;
    assert!(instruction.accounts.iter().all(|meta| meta.pubkey != holder.pubkey()));
    let before_vault = balance(vault)?;
    let (blockhash, _) = rpc.client().get_latest_blockhash_with_commitment(CommitmentConfig::finalized())?;
    let message = compile_message(&payer.pubkey(), &[instruction], blockhash, ComputeBudgetConfig::new(1_400_000))?;
    let settlement = rpc.process_transaction(sign_transaction(message, &[&payer, &execution])?)?;
    finalized(rpc, &settlement)?;
    assert_eq!(balance(source_address)?, 0);
    assert_eq!(balance(vault)? - before_vault, amount);
    let cold = scan()?;
    let note = cold.funding_notes().find(|note| note.utxo.amount == amount && note.utxo.asset.asset == mint)
        .ok_or("native measured deposit was not recovered")?;
    assert_eq!(note.ring_data_hash, Some(MEASURED_NOTE_RING_DATA_HASH));
    assert_eq!(note.utxo.hash(&note.nullifier_pubkey, &[0; 32], &MEASURED_NOTE_RING_DATA_HASH, note.tree_id)?, note.utxo_hash);
    assert_eq!(note.utxo.nullifier(&note.utxo_hash, &holder.nullifier_key)?, note.nullifier);
    let mut evidence = serde_json::json!({
        "kind": "native-rust-measured-live", "genesisHash": genesis,
        "fundingSignature": funding_signature.to_string(), "settlementSignature": settlement.to_string(),
        "measuredCommitment": hex::encode(note.utxo_hash), "spendNullifier": hex::encode(note.nullifier),
        "amount": amount.to_string(), "mint": mint.to_string(), "withdrawals": [], "typescriptIssuerUsed": false,
    });
    for expected in [amount, amount / 2] {
        let wallet = scan()?;
        let note = wallet.funding_notes().find(|note| note.utxo.amount == expected && note.utxo.asset.asset == mint)
            .ok_or("expected input or conventional change missing")?;
        if expected != amount {
            assert!(note.ring_data_hash.is_none_or(|hash| hash == [0; 32]));
        }
        let destination = ShieldedKeypair::new_ed25519()?.pubkey();
        let credit = amount / 2;
        let mut transaction = ConfidentialTransaction::new_with_ring(
            vec![note.clone()], payer.pubkey(), ring.program_id(),
        )?.with_output_tree_id(note.tree_id)?;
        let (destination_account, settlement) = if spl {
            let ata = CreateAssociatedTokenAccount { payer: payer.pubkey(), owner: destination, mint, token_program };
            let (blockhash, _) = rpc.client().get_latest_blockhash_with_commitment(CommitmentConfig::finalized())?;
            let message = compile_message(&payer.pubkey(), &[ata.instruction()], blockhash, ComputeBudgetConfig::new(200_000))?;
            let setup = rpc.process_transaction(sign_transaction(message, &[&payer])?)?;
            finalized(rpc, &setup)?;
            transaction.withdraw(mint, credit, ata.address())?;
            (ata.address(), TransactInterfaceTransferAccounts::SplWithdrawal(TransactSplWithdrawalAccounts {
                mint, spl_interface: vault, user_token_account: ata.address(), token_program,
            }))
        } else {
            transaction.withdraw_sol(credit, destination)?;
            (destination, TransactInterfaceTransferAccounts::Sol(TransactSolTransferAccounts { recipient: destination }))
        };
        let transfer = CustomRingTransfer::new(CustomRingTransferInput {
            ring, sender: &keys, nullifier_key: Some(&holder.nullifier_key), transaction,
        })
        .with_list_salt(Member::from_bytes(holder.signing_pubkey().owner_proof_input_hash()?)?, holder.list_salt(&ring.program_id())?)
        .with_interface_transfer_accounts(vec![settlement])
        .with_anonymous_signer(&holder.signing_key);
        let transfer = if spl { transfer.with_exit_token_owner(destination) } else { transfer };
        let before_vault = balance(vault)?;
        let before_destination = balance(destination_account)?;
        let mut submission = RingSubmission::new(transfer);
        let result = runtime.block_on(async {
            submission.prove(&client, &payer, &[]).await?;
            submission.send_until_settled(&client, &payer, &[]).await
        })?;
        let SettledSubmission::Confirmed { signature, slot } = result else {
            return Err(format!("native withdrawal failed: {result:?}").into());
        };
        finalized(rpc, &signature)?;
        assert_eq!(before_vault - balance(vault)?, credit);
        assert_eq!(balance(destination_account)? - before_destination, credit);
        evidence["withdrawals"].as_array_mut().ok_or("evidence shape")?.push(serde_json::json!({
            "signature": signature.to_string(), "slot": slot, "amount": credit.to_string(),
        }));
    }
    assert_eq!(scan()?.balances().get(&mint).map_or(0, |balance| balance.spendable), 0);
    fs::write(fixture.evidence_file.with_extension(if spl { "spl.json" } else { "sol.json" }), serde_json::to_vec_pretty(&evidence)?)?;
    println!("{}", serde_json::to_string(&evidence)?);
    Ok(())
}
