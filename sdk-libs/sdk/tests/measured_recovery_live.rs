//! Independent measured-note recovery and SDK withdrawals against the TypeScript live fixture.

#![cfg(feature = "solana-rpc")]

use std::{
    env,
    error::Error,
    fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use custom_ring_interface::actual_output::MEASURED_NOTE_RING_DATA_HASH;
use custom_ring_sdk::{
    CustomRing, CustomRingTransfer, CustomRingTransferInput, RingClient, RingSubmission,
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
use spr_interface::{pda, SOL_INTERFACE, SPL_TOKEN_2022_PROGRAM_ID, ZERO_NULLIFIER_PUBKEY};
use spr_keypair::{NullifierKey, ShieldedKeypair, SigningKey};
use spr_program::instruction::{
    CreateAssociatedTokenAccount, TransactInterfaceTransferAccounts, TransactSolTransferAccounts,
    TransactSplWithdrawalAccounts,
};
use spr_transaction::{instructions::transact::ConfidentialTransaction, WalletUtxo, SOL_MINT};
use zeroize::Zeroizing;
use zolana_ring_client::{AnonymousSync, AnonymousWallet, ViewingHistory};
use zolana_ring_keys::{ListSaltHolder, RotatingRingKeys};
use zolana_ring_policy::Member;
use zolana_ring_transaction::RingAssets;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    genesis_hash: String,
    ring_program: String,
    indexer_url: String,
    prover_url: String,
    rpc_url: String,
    asset_file: PathBuf,
    rust_owner_file: PathBuf,
    payer_file: PathBuf,
    exit_payer_file: Option<PathBuf>,
    independent_network_file: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    rpc_url: String,
    indexer_url: String,
    prover_url: String,
}

fn loopback(url: &str) -> Result<String> {
    let address: http::Uri = url.parse()?;
    assert_eq!(address.scheme_str(), Some("http"));
    assert_eq!(address.host(), Some("127.0.0.1"));
    assert!(address.port_u16().is_some());
    assert!(matches!(address.path(), "" | "/") && address.query().is_none());
    Ok(url.to_owned())
}

fn keypair(path: PathBuf) -> Result<ShieldedKeypair> {
    let json = Zeroizing::new(fs::read(path)?);
    let bytes = Zeroizing::new(serde_json::from_slice::<Vec<u8>>(&json)?);
    assert_eq!(bytes.len(), 64);
    let seed = Zeroizing::new(<[u8; 32]>::try_from(&bytes[..32])?);
    let key = ShieldedKeypair::from_keypair(SigningKey::from_ed25519_bytes(&seed))?;
    assert_eq!(key.pubkey().as_array(), &bytes[32..]);
    Ok(key)
}

fn check_note(note: &WalletUtxo, nullifier_key: &NullifierKey) -> Result<()> {
    let marker = &MEASURED_NOTE_RING_DATA_HASH;
    assert_eq!(note.ring_data_hash.as_ref(), Some(marker));
    assert_eq!(
        note.utxo
            .hash(&note.nullifier_pubkey, &[0; 32], marker, note.tree_id)?,
        note.utxo_hash,
    );
    assert_eq!(
        note.utxo.nullifier(&note.utxo_hash, nullifier_key)?,
        note.nullifier
    );
    Ok(())
}

fn wait_for_finality(rpc: &SolanaRpc, signature: &Signature) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(75);
    while Instant::now() < deadline {
        if let Some(status) = rpc
            .client()
            .get_signature_status_with_commitment(signature, CommitmentConfig::finalized())?
        {
            status?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("transaction {signature} did not finalize").into())
}

#[test]
#[ignore = "requires the fresh measured TS fixture and independently replayed Localnet providers"]
fn sol_recovery_and_withdrawal() -> Result<()> {
    recover_and_withdraw(FixtureAsset::Sol)
}

#[test]
#[ignore = "requires the fresh measured TS fixture and independently replayed Localnet providers"]
fn spl_recovery_and_withdrawal() -> Result<()> {
    recover_and_withdraw(FixtureAsset::ClassicSpl)
}

#[test]
#[ignore = "requires the fresh measured TS fixture and independently replayed Localnet providers"]
fn token_2022_metadata_recovery_and_withdrawal() -> Result<()> {
    recover_and_withdraw(FixtureAsset::Token2022Metadata)
}

#[test]
#[ignore = "requires the fresh measured TS fixture and independently replayed Localnet providers"]
fn token_2022_zero_fee_recovery_and_withdrawal() -> Result<()> {
    recover_and_withdraw(FixtureAsset::Token2022ZeroFee)
}

enum FixtureAsset {
    Sol,
    ClassicSpl,
    Token2022Metadata,
    Token2022ZeroFee,
}

fn recover_and_withdraw(fixture_asset: FixtureAsset) -> Result<()> {
    let fixture: Fixture = serde_json::from_slice(&fs::read(env::var("RING_MEASURED_CONTEXT")?)?)?;
    let network: Network = serde_json::from_slice(&fs::read(&fixture.independent_network_file)?)?;
    assert_eq!(network.rpc_url, fixture.rpc_url);
    assert_ne!(network.indexer_url, fixture.indexer_url);
    assert_ne!(network.prover_url, fixture.prover_url);
    let rpc = SolanaRpc::with_client(RpcClient::new_with_commitment(
        loopback(&network.rpc_url)?,
        CommitmentConfig::finalized(),
    ));
    assert_eq!(
        rpc.client().get_genesis_hash()?.to_string(),
        fixture.genesis_hash
    );
    let mints = serde_json::from_slice::<serde_json::Value>(&fs::read(fixture.asset_file)?)?;
    let token_2022 = Address::new_from_array(SPL_TOKEN_2022_PROGRAM_ID);
    let mint = |name: &str| -> Result<Address> {
        Ok(mints[name]
            .as_str()
            .ok_or("missing fixture mint")?
            .parse()?)
    };
    let (asset, amount, token_program) = match fixture_asset {
        FixtureAsset::Sol => (SOL_MINT, 4_100_000, None),
        FixtureAsset::ClassicSpl => (mint("classic")?, 2_300, Some(pda::spl_token_program_id())),
        FixtureAsset::Token2022Metadata => (mint("metadata")?, 2_600, Some(token_2022)),
        FixtureAsset::Token2022ZeroFee => (mint("zeroFee")?, 2_900, Some(token_2022)),
    };
    let ring = CustomRing::new(fixture.ring_program.parse()?);
    let holder = keypair(fixture.rust_owner_file)?;
    let payer = keypair(fixture.exit_payer_file.unwrap_or(fixture.payer_file))?;
    let recipient = ShieldedKeypair::new_ed25519()?.pubkey();
    assert_ne!(holder.pubkey(), payer.pubkey());
    assert_ne!(holder.pubkey(), recipient);
    let keys = RotatingRingKeys::new(&holder)?;
    let assets = RingAssets::new(fetch_spl_asset_registrations(&rpc, None)?)?;
    let prover_url = loopback(&network.prover_url)?;
    let chain = AsyncSprClient::new(
        Blocking::new(rpc),
        Blocking::new(SprIndexer::new(&loopback(&network.indexer_url)?)),
        AsyncProverClient::new(prover_url.clone()),
    );
    let client = RingClient::new(chain, AsyncProverClient::new(prover_url));
    let runtime = BlockingRuntime::new();
    let chain = client.zolana();
    let rpc = chain.rpc().inner();
    let scan = || -> Result<AnonymousWallet> {
        let history = ViewingHistory::new(keys.identity_viewing_pubkey(), 0)
            .with_ring(ring.program_id(), None);
        let mut wallet = AnonymousWallet::new(history);
        let required_slot = rpc.get_slot()?;
        runtime.block_on(async {
            let scan = AnonymousSync::new(&keys, &assets)
                .with_indexer_config(IndexerRpcConfig::at_slot(required_slot))
                .with_measured_origin(chain.rpc())
                .fetch_wallet(chain.indexer(), &wallet)
                .await?;
            wallet.absorb(scan)?;
            wallet.require_complete()?;
            Ok::<_, Box<dyn Error>>(())
        })?;
        Ok(wallet)
    };
    let wallet = scan()?;
    let mut exposed = wallet.exposed_notes().filter(|note| note.utxo.amount > 0);
    let zero = exposed.next().ok_or("missing measured zero-key note")?;
    assert!(exposed.next().is_none());
    assert_eq!(zero.nullifier_pubkey, ZERO_NULLIFIER_PUBKEY);
    assert_eq!(zero.utxo.amount, 2_432_198);
    check_note(zero, &NullifierKey::from_secret([0; 31]))?;
    assert_eq!(wallet.balances()[&SOL_MINT].exposed_if_spent, 2_432_198);
    let member = Member::from_bytes(holder.signing_pubkey().owner_proof_input_hash()?)?;
    let salt = holder.list_salt(&ring.program_id())?;
    let note = wallet
        .funding_notes()
        .find(|note| {
            note.utxo.asset.asset == asset
                && note.utxo.amount > 0
                && note.utxo.ring_program_id == Some(ring.program_id())
        })
        .ok_or("missing measured funding note")?;
    assert_eq!(note.utxo.amount, amount);
    check_note(note, &holder.nullifier_key)?;
    let mut transaction = ConfidentialTransaction::new_with_ring(
        vec![note.clone()],
        payer.pubkey(),
        ring.program_id(),
    )?
    .with_output_tree_id(note.tree_id)?;
    let (vault, destination, settlement) = if let Some(token_program) = token_program {
        let ata = CreateAssociatedTokenAccount {
            payer: payer.pubkey(),
            owner: recipient,
            mint: asset,
            token_program,
        };
        let (blockhash, _) = rpc
            .client()
            .get_latest_blockhash_with_commitment(CommitmentConfig::finalized())?;
        let message = compile_message(
            &payer.pubkey(),
            &[ata.instruction()],
            blockhash,
            ComputeBudgetConfig::new(200_000),
        )?;
        let setup = rpc.process_transaction(sign_transaction(message, &[&payer])?)?;
        wait_for_finality(rpc, &setup)?;
        let vault = pda::spl_interface(&asset);
        transaction.withdraw(asset, amount, ata.address())?;
        (
            vault,
            ata.address(),
            TransactInterfaceTransferAccounts::SplWithdrawal(TransactSplWithdrawalAccounts {
                mint: asset,
                spl_interface: vault,
                user_token_account: ata.address(),
                token_program,
            }),
        )
    } else {
        transaction.withdraw_sol(amount, recipient)?;
        (
            Address::new_from_array(SOL_INTERFACE),
            recipient,
            TransactInterfaceTransferAccounts::Sol(TransactSolTransferAccounts { recipient }),
        )
    };
    let balance = |account: &Address| -> Result<u64> {
        if asset == SOL_MINT {
            return Ok(rpc.get_balance(*account)?);
        }
        Ok(rpc
            .client()
            .get_token_account_balance(account)?
            .amount
            .parse()?)
    };
    let before_vault = balance(&vault)?;
    let before_recipient = balance(&destination)?;
    let transfer = CustomRingTransfer::new(CustomRingTransferInput {
        ring,
        sender: &keys,
        nullifier_key: Some(&holder.nullifier_key),
        transaction,
    })
    .with_list_salt(member, salt)
    .with_interface_transfer_accounts(vec![settlement])
    .with_anonymous_signer(&holder.signing_key);
    let transfer = if asset == SOL_MINT {
        transfer
    } else {
        transfer.with_exit_token_owner(recipient)
    };
    let mut submission = RingSubmission::new(transfer);
    let settled = runtime.block_on(async {
        submission.prove(&client, &payer, &[]).await?;
        submission.send_until_settled(&client, &payer, &[]).await
    })?;
    let SettledSubmission::Confirmed { signature, slot } = settled else {
        return Err(format!("withdrawal refused: {settled:?}").into());
    };
    wait_for_finality(rpc, &signature)?;
    assert_eq!(before_vault - balance(&vault)?, amount);
    assert_eq!(balance(&destination)? - before_recipient, amount);
    let cold = scan()?;
    assert!(!cold
        .funding_notes()
        .any(|other| other.utxo_hash == note.utxo_hash));
    let remaining = cold
        .balances()
        .get(&asset)
        .map_or(0, |balance| balance.spendable);
    assert_eq!(remaining, 0);
    assert_eq!(cold.balances()[&SOL_MINT].exposed_if_spent, 2_432_198);
    println!(
        "{}",
        serde_json::json!({
            "measured": "independent Rust SDK exit",
            "signature": signature.to_string(),
            "slot": slot,
            "mint": asset.to_string(),
            "publicReceived": amount,
            "remaining": remaining,
        })
    );
    Ok(())
}
